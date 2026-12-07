use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mergepatrol_core::Usage;
use serde::Deserialize;
use serde_json::Value;

use crate::cli::{self, Ended};
use crate::vote::verify_prompt;
use crate::{
    FixRequest, Outcome, QuestionRequest, Resolution, ResolveRequest, Resolver, ReviewRequest,
    VerifyRequest, fix_prompt, gave_up, prompt, question_prompt, review_prompt,
};

/// What the agent may use: to edit and run the repo's tools, or only to read.
#[derive(Clone, Copy, PartialEq)]
enum Access {
    Edit,
    Read,
}

/// Runs Claude Code headless (`claude -p`) in the job's worktree.
pub struct ClaudeResolver {
    /// An Anthropic API key, or a job's token for the proxy at `base_url`.
    pub api_key: Option<String>,
    /// The Anthropic API's URL. `None` is the CLI's default.
    pub base_url: Option<String>,
    pub model: String,
    pub effort: String,
    pub timeout: Duration,
    /// The CLI has no turn limit, so we count assistant messages in the stream.
    pub max_turns: u32,
}

impl ClaudeResolver {
    fn allowed_tools(access: Access) -> &'static str {
        match access {
            // The job's container is the sandbox, as it is for Codex. A conflict in a generated
            // file takes the repo's own tools to resolve, and no list can name those.
            Access::Edit => "Read,Glob,Grep,Edit,Write,Bash",
            Access::Read => {
                "Read,Glob,Grep,Bash(git status:*),Bash(git diff:*),Bash(git log:*),Bash(git show:*)"
            }
        }
    }

    fn command(
        &self,
        workdir: &Path,
        prompt: String,
        access: Access,
    ) -> Result<tokio::process::Command> {
        let key = self
            .api_key
            .clone()
            .context("no Anthropic API key: add one in the dashboard settings")?;
        let mut cmd = tokio::process::Command::new("claude");
        cmd.current_dir(workdir);
        // `--bare` reads only ANTHROPIC_API_KEY, never a login on the machine.
        cmd.env("ANTHROPIC_API_KEY", key);
        if let Some(url) = &self.base_url {
            cmd.env("ANTHROPIC_BASE_URL", url);
            cli::bypass_proxy(&mut cmd, url);
        }
        cmd.arg("-p")
            .arg(prompt)
            .args([
                "--bare",
                "--output-format",
                "stream-json",
                "--verbose",
                "--no-session-persistence",
            ])
            .args(["--model", &self.model, "--effort", &self.effort])
            // Anything not in the allowlist is denied, never prompted.
            .args(["--permission-mode", "dontAsk"])
            .arg("--allowedTools")
            .arg(Self::allowed_tools(access));
        Ok(cmd)
    }

    async fn run(
        &self,
        workdir: &Path,
        prompt: String,
        access: Access,
        transcript_path: &Path,
    ) -> Result<Resolution> {
        self.run_within(workdir, prompt, access, transcript_path, self.timeout)
            .await
    }

    async fn run_within(
        &self,
        workdir: &Path,
        prompt: String,
        access: Access,
        transcript_path: &Path,
        timeout: Duration,
    ) -> Result<Resolution> {
        let cmd = self.command(workdir, prompt, access)?;
        let mut run = Run::default();
        let ended = cli::stream(
            cmd,
            "claude",
            timeout,
            transcript_path,
            |event| run.on(event, self.max_turns),
            |_| {},
        )
        .await?;
        Ok(run.end(ended))
    }
}

/// What a `claude -p --output-format stream-json` run has said so far.
#[derive(Default)]
pub(crate) struct Run {
    turns: u32,
    /// The `result` event, the run's last.
    result: Option<Value>,
    /// The last assistant message carried an error the provider raised: the run ended without
    /// reaching the model, for no reason of the work's. One the CLI got past does not count.
    refused: bool,
    /// An assistant turn without an error has run: the model has worked, so a later provider
    /// error is a run that failed after real work and still counts.
    worked: bool,
}

/// The errors an assistant message names, as the Agent SDK types `SDKAssistantMessageError`,
/// that are the provider's: the key, its account or credit, the provider's limit or an outage.
/// Any other, such as `invalid_request` or `max_output_tokens`, does not parse, and the run
/// fails as any other.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Refused {
    AuthenticationFailed,
    OauthOrgNotAllowed,
    AccountOnHold,
    BillingError,
    RateLimit,
    Overloaded,
    ServerError,
    CloudCredentialError,
}

impl Run {
    pub(crate) fn on(&mut self, event: &Value, max_turns: u32) -> Result<()> {
        match event["type"].as_str() {
            Some("assistant") => {
                self.turns += 1;
                let provider_error = Refused::deserialize(&event["error"]).is_ok();
                self.worked |= event["error"].is_null();
                self.refused = provider_error && !self.worked;
                if self.turns > max_turns {
                    bail!(crate::went_over("Claude", max_turns));
                }
            }
            Some("result") => self.result = Some(event.clone()),
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn end(self, ended: Ended) -> Resolution {
        let result = self.result.as_ref();
        Resolution {
            turns: self.turns,
            cost_usd: result.and_then(cost_usd),
            text: mergepatrol_core::keepable(
                result
                    .and_then(|r| r["result"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
            ),
            outcome: outcome(ended, result, self.refused),
        }
    }
}

/// What the run cost, from the tokens the `result` event counts per model. `None` when it names a
/// model we have no price for, or lacks a count we bill. The CLI's own
/// `total_cost_usd` is not used, so a run costs the same by our prices whichever CLI ran it.
fn cost_usd(result: &Value) -> Option<f64> {
    let models = result["modelUsage"].as_object().filter(|m| !m.is_empty())?;
    models.iter().try_fold(0.0, |sum, (name, m)| {
        let n = |k: &str| m[k].as_u64();
        let usage = Usage {
            input: n("inputTokens")?,
            cache_read: n("cacheReadInputTokens")?,
            cache_write: n("cacheCreationEphemeral5mInputTokens")?,
            cache_write_long: n("cacheCreationEphemeral1hInputTokens")?,
            output: n("outputTokens")?,
        };
        if usage.cache_write + usage.cache_write_long != n("cacheCreationInputTokens")? {
            return None;
        }
        let model = m["canonicalModel"].as_str().unwrap_or(name);
        Some(sum + usage.cost_usd(model)?)
    })
}

/// How the run ended, from the CLI's `result` event, and whether the provider `refused` it.
fn outcome(ended: Ended, result: Option<&Value>, refused: bool) -> Outcome {
    let (status, stderr) = match ended {
        Ended::OverTurns(why) => return Outcome::OverTurns(why),
        Ended::TimedOut(why) => return Outcome::TimedOut(why),
        Ended::Exited(status, stderr) => (status, stderr),
    };
    let failed = match refused {
        true => Outcome::Unavailable,
        false => Outcome::Failed,
    };
    let Some(result) = result else {
        return failed(format!(
            "claude exited ({status}) with no result: {}",
            stderr.trim()
        ));
    };
    if result["is_error"].as_bool() == Some(true) {
        return failed(format!(
            "claude: {}",
            result["result"]
                .as_str()
                .or(result["subtype"].as_str())
                .unwrap_or("error")
        ));
    }
    match gave_up(result["result"].as_str().unwrap_or_default()) {
        Some(reason) => Outcome::GaveUp(reason),
        None => Outcome::Resolved,
    }
}

#[async_trait]
impl Resolver for ClaudeResolver {
    fn name(&self) -> String {
        format!("claude ({})", self.model)
    }

    async fn resolve(&self, req: ResolveRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, prompt(&req), Access::Edit, req.transcript)
            .await
    }

    async fn fix(&self, req: FixRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, fix_prompt(&req), Access::Edit, req.transcript)
            .await
    }

    async fn review(&self, req: ReviewRequest<'_>) -> Result<Resolution> {
        let prompt = review_prompt(&req);
        // It runs the repo and writes tests, to show what it finds: the job keeps none of it but
        // what a finding's evidence names, and returns no code.
        self.run(req.workdir, prompt, Access::Edit, req.transcript)
            .await
    }

    async fn question(&self, req: QuestionRequest<'_>) -> Result<Resolution> {
        let prompt = question_prompt(&req);
        self.run(req.workdir, prompt, Access::Read, req.transcript)
            .await
    }

    async fn verify(&self, req: VerifyRequest<'_>) -> Result<Resolution> {
        let prompt = verify_prompt(&req);
        let timeout = req.within.min(self.timeout);
        self.run_within(req.workdir, prompt, Access::Read, req.transcript, timeout)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(cmd: &tokio::process::Command, name: &str) -> Option<String> {
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == name)
            .and_then(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    fn exited() -> Ended {
        use std::os::unix::process::ExitStatusExt;
        Ended::Exited(std::process::ExitStatus::from_raw(0), String::new())
    }

    #[test]
    fn every_ending_is_an_outcome() {
        let result = |text: &str, is_error: bool| serde_json::json!({ "type": "result", "result": text, "is_error": is_error });
        assert_eq!(
            outcome(exited(), Some(&result("Done.", false)), false),
            Outcome::Resolved
        );
        assert_eq!(
            outcome(
                exited(),
                Some(&result("MERGEPATROL_GIVE_UP: a flaky test", false)),
                false
            ),
            Outcome::GaveUp("a flaky test".into())
        );
        assert_eq!(
            outcome(exited(), Some(&result("overloaded", true)), false),
            Outcome::Failed("claude: overloaded".into())
        );
        assert!(matches!(outcome(exited(), None, false), Outcome::Failed(_)));
        assert_eq!(
            outcome(
                Ended::OverTurns("Claude went over 3 turns".into()),
                None,
                false
            ),
            Outcome::OverTurns("Claude went over 3 turns".into())
        );
        assert_eq!(
            outcome(
                Ended::TimedOut("claude did not finish in 900s".into()),
                None,
                false
            ),
            Outcome::TimedOut("claude did not finish in 900s".into())
        );
    }

    #[test]
    fn a_run_the_provider_refused_is_unavailable_not_failed() {
        let mut run = Run::default();
        let refused =
            serde_json::json!({ "type": "assistant", "error": "billing_error", "message": {} });
        run.on(&refused, 3).unwrap();
        let result = serde_json::json!({ "type": "result", "result": "Credit balance is too low", "is_error": true });
        run.on(&result, 3).unwrap();
        assert_eq!(
            run.end(exited()).outcome,
            Outcome::Unavailable("claude: Credit balance is too low".into())
        );

        // An error that is the request's, not the provider's, fails the run.
        let mut run = Run::default();
        let invalid =
            serde_json::json!({ "type": "assistant", "error": "invalid_request", "message": {} });
        run.on(&invalid, 3).unwrap();
        run.on(&result, 3).unwrap();
        assert!(matches!(run.end(exited()).outcome, Outcome::Failed(_)));

        // A provider error after the model has worked leaves the run counted.
        let mut run = Run::default();
        let answered = serde_json::json!({ "type": "assistant", "message": {} });
        run.on(&answered, 3).unwrap();
        run.on(&refused, 3).unwrap();
        run.on(&result, 3).unwrap();
        assert!(matches!(run.end(exited()).outcome, Outcome::Failed(_)));

        // A refusal the CLI got past says nothing of how the run ended.
        let mut run = Run::default();
        run.on(&refused, 3).unwrap();
        let answered = serde_json::json!({ "type": "assistant", "message": {} });
        run.on(&answered, 3).unwrap();
        run.on(&result, 3).unwrap();
        assert!(matches!(run.end(exited()).outcome, Outcome::Failed(_)));
    }

    /// A `result` event's `modelUsage` entry, as Claude Code 2 writes it.
    fn model_usage(input: u64, read: u64, write_5m: u64, write_1h: u64, output: u64) -> Value {
        serde_json::json!({
            "inputTokens": input, "outputTokens": output, "cacheReadInputTokens": read,
            "cacheCreationInputTokens": write_5m + write_1h,
            "cacheCreationEphemeral5mInputTokens": write_5m,
            "cacheCreationEphemeral1hInputTokens": write_1h,
            "costUSD": 99.0,
        })
    }

    #[test]
    fn a_run_is_priced_from_its_tokens_per_model() {
        let result = serde_json::json!({ "type": "result", "total_cost_usd": 99.0, "modelUsage": {
            // A real run, which the CLI priced at $0.00360255.
            "claude-haiku-5-5": model_usage(1184, 62225, 0, 14067, 97),
            // 1M input at $4, 1M 5-minute writes at $5.
            "claude-opus-5-5": model_usage(1_000_000, 0, 1_000_000, 0, 0),
        }});
        let cost = cost_usd(&result).unwrap();
        assert!((cost - 9.00360255).abs() < 1e-9, "{cost}");
    }

    #[test]
    fn a_run_we_cannot_price_has_no_cost() {
        let with = |models: Value| {
            cost_usd(&serde_json::json!({ "total_cost_usd": 1.0, "modelUsage": models }))
        };
        assert_eq!(with(serde_json::json!({})), None);
        assert_eq!(
            cost_usd(&serde_json::json!({ "total_cost_usd": 1.0 })),
            None
        );
        let opus = model_usage(1, 0, 0, 0, 1);
        let other = model_usage(1, 0, 0, 0, 1);
        assert_eq!(
            with(serde_json::json!({ "claude-opus-5-5": opus, "claude-unknown-9": other })),
            None
        );
        let mut unsplit = model_usage(1, 0, 0, 5, 1);
        unsplit["cacheCreationEphemeral1hInputTokens"] = serde_json::json!(null);
        assert_eq!(
            with(serde_json::json!({ "claude-opus-5-5": unsplit })),
            None
        );
    }

    #[test]
    fn the_cli_calls_the_api_at_the_base_url_with_the_token() {
        let resolver = ClaudeResolver {
            api_key: Some("job-token".into()),
            base_url: Some("http://orchestrator/anthropic".into()),
            model: "m".into(),
            effort: "medium".into(),
            timeout: Duration::from_secs(1),
            max_turns: 1,
        };
        let cmd = resolver
            .command(Path::new("."), "p".into(), Access::Edit)
            .unwrap();
        assert_eq!(env(&cmd, "ANTHROPIC_API_KEY").as_deref(), Some("job-token"));
        assert_eq!(
            env(&cmd, "ANTHROPIC_BASE_URL").as_deref(),
            Some("http://orchestrator/anthropic")
        );
        assert_eq!(env(&cmd, "NO_PROXY").as_deref(), Some("orchestrator"));
        assert_eq!(env(&cmd, "no_proxy").as_deref(), Some("orchestrator"));
    }

    #[test]
    fn a_question_may_read_but_not_edit_or_run_anything() {
        let tools =
            |access| -> Vec<&str> { ClaudeResolver::allowed_tools(access).split(',').collect() };
        let read = tools(Access::Read);
        assert!(read.contains(&"Read") && read.contains(&"Bash(git diff:*)"));
        assert!(!read.contains(&"Edit") && !read.contains(&"Write") && !read.contains(&"Bash"));
        let edit = tools(Access::Edit);
        assert!(edit.contains(&"Edit") && edit.contains(&"Bash"));
    }
}
