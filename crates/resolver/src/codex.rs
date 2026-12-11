use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mergepatrol_core::{Provider, Usage};
use serde_json::Value;

use crate::cli::{self, Ended};
use crate::vote::verify_prompt;
use crate::{
    FixRequest, Outcome, QuestionRequest, Resolution, ResolveRequest, Resolver, ReviewRequest,
    VerifyRequest, fix_prompt, gave_up, prompt, question_prompt, review_prompt,
};

/// The environment variable Codex reads the API key from.
const KEY_VAR: &str = "MERGEPATROL_API_KEY";
/// Set to `1` where the job's `~/.codex/config.toml` is the operator's, as the Kelos job image
/// writes it from the Task's agent definition: Codex then reads it. Elsewhere Codex ignores it.
const USER_CONFIG_VAR: &str = "MERGEPATROL_CODEX_USER_CONFIG";

/// Runs Codex headless (`codex exec`) in the job's worktree, for models behind the Responses API.
pub struct CodexResolver {
    /// Whose key it needs, for the error when there is none.
    pub provider: Provider,
    /// An API key, or a job's token for the proxy at `base_url`.
    pub api_key: Option<String>,
    /// The Responses API's base URL, up to and including `/v1`.
    pub base_url: String,
    pub model: String,
    pub effort: String,
    pub timeout: Duration,
    /// Codex has no turn limit, so we count the agent's messages, commands and edits.
    pub max_turns: u32,
    /// On a ChatGPT plan, which bills no tokens: its runs have no cost.
    pub on_plan: bool,
}

impl CodexResolver {
    fn command(&self, workdir: &Path, prompt: String) -> Result<tokio::process::Command> {
        let user_config = std::env::var_os(USER_CONFIG_VAR).is_some_and(|v| v == "1");
        self.command_with(workdir, prompt, user_config)
    }

    /// `user_config`: Codex reads `~/.codex/config.toml`. The flags below still win over it.
    fn command_with(
        &self,
        workdir: &Path,
        prompt: String,
        user_config: bool,
    ) -> Result<tokio::process::Command> {
        let key = self.api_key.clone().with_context(|| {
            format!(
                "no {} API key: add one in the dashboard settings",
                self.provider.name()
            )
        })?;
        let toml = |v: &str| format!("\"{}\"", v.replace('\\', "\\\\").replace('"', "\\\""));
        let mut cmd = tokio::process::Command::new("codex");
        cmd.current_dir(workdir).env(KEY_VAR, key);
        cli::bypass_proxy(&mut cmd, &self.base_url);
        cmd.args(["exec", "--json", "--ephemeral"]);
        if !user_config {
            cmd.arg("--ignore-user-config");
        }
        // The job's container is the sandbox, and Codex's own does not run inside gVisor.
        // Nothing asks for approval: there is nobody to answer.
        cmd.arg("--dangerously-bypass-approvals-and-sandbox")
            // Like Claude's `--bare`: not the repo's AGENTS.md. The prompt names the files to read.
            .args(["-c", "project_doc_max_bytes=0"])
            .args(["--model", &self.model])
            .args([
                "-c",
                &format!("model_reasoning_effort={}", toml(&self.effort)),
            ])
            .args(["-c", "model_provider=\"mergeloop\""])
            .args(["-c", "model_providers.mergeloop.name=\"MergeLoop\""])
            .args([
                "-c",
                &format!(
                    "model_providers.mergeloop.base_url={}",
                    toml(&self.base_url)
                ),
            ])
            .args([
                "-c",
                &format!("model_providers.mergeloop.env_key=\"{KEY_VAR}\""),
            ])
            .args(["-c", "model_providers.mergeloop.wire_api=\"responses\""])
            .arg(prompt);
        Ok(cmd)
    }

    async fn run(&self, workdir: &Path, prompt: String, transcript: &Path) -> Result<Resolution> {
        self.run_within(workdir, prompt, transcript, self.timeout)
            .await
    }

    async fn run_within(
        &self,
        workdir: &Path,
        prompt: String,
        transcript: &Path,
        timeout: Duration,
    ) -> Result<Resolution> {
        let cmd = self.command(workdir, prompt)?;
        let mut run = Run::default();
        let ended = cli::stream(
            cmd,
            "codex",
            timeout,
            transcript,
            |event| run.on(event, self.max_turns),
            |_| {},
        )
        .await?;
        let priced = (!self.on_plan).then_some(self.model.as_str());
        Ok(run.end(ended, priced))
    }
}

/// What a `codex exec --json` run has said so far.
#[derive(Default)]
pub(crate) struct Run {
    turns: u32,
    /// The agent's last message: its answer, once the run is over.
    last_message: String,
    completed: bool,
    failed: Option<String>,
    /// From the turn's end, so `None` for a run that broke before it.
    usage: Option<Usage>,
}

/// The tokens a `turn.completed` event counts, or `None` if it lacks one we bill.
/// `input_tokens` counts the cache's reads and writes too, and `output_tokens` the reasoning.
/// Codex sets no cache TTL, so its writes are OpenAI's default 30-minute ones. Codex itself
/// defaults `cache_write_input_tokens` to 0, as its older versions leave it out.
fn usage(u: &Value) -> Option<Usage> {
    let n = |k: &str| u[k].as_u64();
    let write = match u.get("cache_write_input_tokens") {
        None => 0,
        Some(w) => w.as_u64()?,
    };
    let read = n("cached_input_tokens")?;
    Some(Usage {
        input: n("input_tokens")?.checked_sub(read + write)?,
        cache_read: read,
        cache_write: write,
        cache_write_long: 0,
        output: n("output_tokens")?,
    })
}

impl Run {
    pub(crate) fn on(&mut self, event: &Value, max_turns: u32) -> Result<()> {
        match event["type"].as_str() {
            Some("item.completed") => {
                let item = &event["item"];
                match item["type"].as_str() {
                    // Not the agent acting: its thinking, and Codex's own warnings.
                    Some("reasoning" | "error" | "todo_list") | None => return Ok(()),
                    Some("agent_message") => {
                        self.last_message = item["text"].as_str().unwrap_or_default().to_owned();
                    }
                    Some(_) => {}
                }
                self.turns += 1;
                if self.turns > max_turns {
                    bail!(crate::went_over("Codex", max_turns));
                }
            }
            Some("turn.completed") => {
                self.completed = true;
                // `codex exec` runs one turn.
                self.usage = usage(&event["usage"]);
            }
            Some("turn.failed") => {
                self.failed = Some(
                    event["error"]["message"]
                        .as_str()
                        .unwrap_or("the turn failed")
                        .to_owned(),
                );
            }
            _ => {}
        }
        Ok(())
    }

    /// `priced` is the model to price the run's tokens on, `None` when they bill nothing.
    pub(crate) fn end(self, ended: Ended, priced: Option<&str>) -> Resolution {
        Resolution {
            turns: self.turns,
            // Codex reports tokens, not what they cost.
            cost_usd: self.usage.zip(priced).and_then(|(u, m)| u.cost_usd(m)),
            outcome: self.outcome(ended),
            text: mergepatrol_core::keepable(self.last_message),
        }
    }

    fn outcome(&self, ended: Ended) -> Outcome {
        let (status, stderr) = match ended {
            Ended::OverTurns(why) => return Outcome::OverTurns(why),
            Ended::TimedOut(why) => return Outcome::TimedOut(why),
            Ended::Exited(status, stderr) => (status, stderr),
        };
        if let Some(why) = &self.failed {
            return Outcome::Failed(format!("codex: {why}"));
        }
        if !self.completed {
            return Outcome::Failed(format!(
                "codex exited ({status}) with no result: {}",
                stderr.trim()
            ));
        }
        match gave_up(&self.last_message) {
            Some(reason) => Outcome::GaveUp(reason),
            None => Outcome::Resolved,
        }
    }
}

#[async_trait]
impl Resolver for CodexResolver {
    fn name(&self) -> String {
        format!("codex ({})", self.model)
    }

    async fn resolve(&self, req: ResolveRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, prompt(&req), req.transcript).await
    }

    async fn fix(&self, req: FixRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, fix_prompt(&req), req.transcript)
            .await
    }

    async fn review(&self, req: ReviewRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, review_prompt(&req), req.transcript)
            .await
    }

    async fn question(&self, req: QuestionRequest<'_>) -> Result<Resolution> {
        self.run(req.workdir, question_prompt(&req), req.transcript)
            .await
    }

    async fn verify(&self, req: VerifyRequest<'_>) -> Result<Resolution> {
        let timeout = req.within.min(self.timeout);
        self.run_within(req.workdir, verify_prompt(&req), req.transcript, timeout)
            .await
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;

    use super::*;
    use serde_json::json;

    fn resolver() -> CodexResolver {
        CodexResolver {
            provider: Provider::OpenAi,
            api_key: Some("job-token".into()),
            base_url: "http://orchestrator/openai/v1".into(),
            model: "gpt-6.1-sol".into(),
            effort: "high".into(),
            timeout: Duration::from_secs(1),
            max_turns: 3,
            on_plan: false,
        }
    }

    fn args(user_config: bool) -> Vec<String> {
        let cmd = resolver()
            .command_with(Path::new("."), "p".into(), user_config)
            .unwrap();
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn codex_calls_the_api_at_the_base_url_with_the_token() {
        let cmd = resolver()
            .command_with(Path::new("."), "p".into(), false)
            .unwrap();
        let cmd = cmd.as_std();
        let env = cmd
            .get_envs()
            .find(|(k, _)| *k == KEY_VAR)
            .and_then(|(_, v)| v);
        assert_eq!(env, Some("job-token".as_ref()));
        let no_proxy = cmd
            .get_envs()
            .find(|(k, _)| *k == "NO_PROXY")
            .and_then(|(_, v)| v);
        assert_eq!(no_proxy, Some("orchestrator".as_ref()));
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        for arg in [
            "model_providers.mergeloop.base_url=\"http://orchestrator/openai/v1\"",
            "model_providers.mergeloop.env_key=\"MERGEPATROL_API_KEY\"",
            "model_reasoning_effort=\"high\"",
            "gpt-6.1-sol",
        ] {
            assert!(args.iter().any(|a| a == arg), "{arg} in {args:?}");
        }
        assert_eq!(args.last().map(String::as_str), Some("p"));
    }

    #[test]
    fn codex_reads_no_agents_md_from_the_repo() {
        // The prompt says which instruction files to read, and from which commit: a review reads
        // the base's, so a PR's own AGENTS.md cannot steer it.
        for user_config in [false, true] {
            let args = args(user_config);
            assert!(
                args.windows(2)
                    .any(|w| w[0] == "-c" && w[1] == "project_doc_max_bytes=0"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn codex_reads_the_users_config_only_when_told_to() {
        assert!(args(false).iter().any(|a| a == "--ignore-user-config"));
        // In the Kelos job image, where the config holds the Task's MCP servers. MergeLoop's own
        // settings stay flags, which win over the config file.
        let args = args(true);
        assert!(
            !args.iter().any(|a| a == "--ignore-user-config"),
            "{args:?}"
        );
        for setting in [
            "model_provider=\"mergeloop\"",
            "model_providers.mergeloop.base_url=\"http://orchestrator/openai/v1\"",
            "model_providers.mergeloop.env_key=\"MERGEPATROL_API_KEY\"",
            "model_reasoning_effort=\"high\"",
        ] {
            assert!(
                args.windows(2).any(|w| w[0] == "-c" && w[1] == setting),
                "{setting} in {args:?}"
            );
        }
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--model" && w[1] == "gpt-6.1-sol"),
            "{args:?}"
        );
    }

    #[test]
    fn no_key_says_whose() {
        let mut r = resolver();
        r.api_key = None;
        let err = r.command(Path::new("."), "p".into()).unwrap_err();
        assert!(err.to_string().contains("no OpenAI API key"), "{err}");
    }

    fn item(kind: &str, text: &str) -> Value {
        json!({ "type": "item.completed", "item": { "type": kind, "text": text } })
    }

    fn ok(stderr: &str) -> Ended {
        Ended::Exited(std::process::ExitStatus::from_raw(0), stderr.into())
    }

    #[test]
    fn a_completed_run_counts_what_the_agent_did() {
        let mut run = Run::default();
        for e in [
            item("error", "Model metadata not found"),
            item("reasoning", ""),
            item("command_execution", ""),
            item("file_change", ""),
            item("agent_message", "Done."),
            json!({ "type": "turn.completed", "usage": {
                "input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0,
            }}),
        ] {
            run.on(&e, 10).unwrap();
        }
        let r = run.end(ok(""), Some("gpt-6.1-sol"));
        assert_eq!(
            (r.turns, r.cost_usd, r.outcome),
            (3, Some(0.0), Outcome::Resolved)
        );
    }

    #[test]
    fn a_run_is_priced_from_its_tokens() {
        // A real review's usage: `input_tokens` counts the cached and the written ones.
        let usage = json!({ "type": "turn.completed", "usage": {
            "input_tokens": 620813, "cached_input_tokens": 560591,
            "cache_write_input_tokens": 60177, "output_tokens": 4391,
            "reasoning_output_tokens": 930,
        }});
        let mut run = Run::default();
        run.on(&usage, 10).unwrap();
        // 45 input at $2, 560,591 read at $0.10, 60,177 written at $2.50, 4,391 out at $10.
        let cost = run.end(ok(""), Some("gpt-6.1-sol")).cost_usd.unwrap();
        assert!((cost - 0.2505016).abs() < 1e-9, "{cost}");

        let mut run = Run::default();
        run.on(&usage, 10).unwrap();
        assert_eq!(
            run.end(ok(""), Some("some/openrouter-model")).cost_usd,
            None
        );

        // A counter left out, as a change to Codex's events could.
        for missing in ["input_tokens", "cached_input_tokens", "output_tokens"] {
            let mut partial = usage.clone();
            partial["usage"].as_object_mut().unwrap().remove(missing);
            let mut run = Run::default();
            run.on(&partial, 10).unwrap();
            let cost = run.end(ok(""), Some("gpt-6.1-sol")).cost_usd;
            assert_eq!(cost, None, "without {missing}");
        }

        // Left out, the cache writes are none; there but not a count, unknown.
        let mut no_writes = usage.clone();
        no_writes["usage"]
            .as_object_mut()
            .unwrap()
            .remove("cache_write_input_tokens");
        let mut run = Run::default();
        run.on(&no_writes, 10).unwrap();
        assert!(run.end(ok(""), Some("gpt-6.1-sol")).cost_usd.is_some());
        for bad in [json!(null), json!("100"), json!(-1)] {
            let mut partial = usage.clone();
            partial["usage"]["cache_write_input_tokens"] = bad.clone();
            let mut run = Run::default();
            run.on(&partial, 10).unwrap();
            let cost = run.end(ok(""), Some("gpt-6.1-sol")).cost_usd;
            assert_eq!(cost, None, "with {bad}");
        }

        // On a ChatGPT plan.
        let mut run = Run::default();
        run.on(&usage, 10).unwrap();
        assert_eq!(run.end(ok(""), None).cost_usd, None);
    }

    #[test]
    fn the_last_message_can_give_up() {
        let mut run = Run::default();
        run.on(&item("agent_message", "Looking."), 10).unwrap();
        run.on(
            &item("agent_message", "MERGEPATROL_GIVE_UP: both sides rename it"),
            10,
        )
        .unwrap();
        run.on(&json!({ "type": "turn.completed" }), 10).unwrap();
        assert_eq!(
            run.end(ok(""), Some("gpt-6.1-sol")).outcome,
            Outcome::GaveUp("both sides rename it".into())
        );
    }

    #[test]
    fn too_many_turns_stop_the_run_and_keep_its_turns() {
        let mut run = Run::default();
        for _ in 0..3 {
            run.on(&item("command_execution", ""), 3).unwrap();
        }
        let why = run.on(&item("command_execution", ""), 3).unwrap_err();
        let r = run.end(Ended::OverTurns(format!("{why:#}")), Some("gpt-6.1-sol"));
        assert_eq!(r.turns, 4);
        assert_eq!(
            r.outcome,
            Outcome::OverTurns("Codex went over 3 turns".into())
        );
    }

    #[test]
    fn a_failed_or_unfinished_turn_fails_the_run() {
        let mut run = Run::default();
        run.on(
            &json!({ "type": "turn.failed", "error": { "message": "401 Unauthorized" } }),
            10,
        )
        .unwrap();
        assert_eq!(
            run.end(ok(""), Some("gpt-6.1-sol")).outcome,
            Outcome::Failed("codex: 401 Unauthorized".into())
        );

        let unfinished = Run::default().end(ok("boom"), Some("gpt-6.1-sol"));
        assert_eq!(
            unfinished.cost_usd, None,
            "what it spent is unknown, not $0"
        );
        let Outcome::Failed(why) = unfinished.outcome else {
            panic!("an unfinished run failed");
        };
        assert!(why.contains("no result: boom"), "{why}");
    }
}
