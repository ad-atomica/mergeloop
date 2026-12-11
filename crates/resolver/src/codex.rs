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
        cmd.args(["exec", "--json", "--ephemeral", "--ignore-user-config"])
            // The job's container is the sandbox, and Codex's own does not run inside gVisor.
            // Nothing asks for approval: there is nobody to answer.
            .arg("--dangerously-bypass-approvals-and-sandbox")
            // Like Claude's `--bare`: no AGENTS.md of its own. The prompt names the files to read.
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
    /// The agent started or finished an item: it has worked, and may have changed the checkout,
    /// so a later refusal is a run that failed after real work and still counts.
    worked: bool,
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

/// How the turn's error starts when the provider refused it, as Codex 0.172.0 prints it: the key,
/// the plan or the region (401, 402, 403); the quota; a rate limit, as a status Codex retried
/// until it gave up or inside the stream; a ChatGPT plan's usage limit; an outage (a 500, which
/// Codex reads as high demand, and 502, 503, 504, 529). Any other error, a bad request above all,
/// is the run's own failure.
const REFUSED: [&str; 12] = [
    "unexpected status 401 ",
    "unexpected status 402 ",
    "unexpected status 403 ",
    "unexpected status 502 ",
    "unexpected status 503 ",
    "unexpected status 504 ",
    "unexpected status 529 ",
    "Quota exceeded.",
    "exceeded retry limit, last status: 429 ",
    "rate limit exceeded: ",
    "You\u{2019}ve hit your usage limit.",
    "We\u{2019}re currently experiencing high demand",
];

/// Not the agent acting: its thinking, its plan, and Codex's own warnings.
fn acting(kind: Option<&str>) -> bool {
    !matches!(kind, Some("reasoning" | "error" | "todo_list"))
}

impl Run {
    pub(crate) fn on(&mut self, event: &Value, max_turns: u32) -> Result<()> {
        match event["type"].as_str() {
            Some("item.started") => self.worked |= acting(event["item"]["type"].as_str()),
            Some("item.completed") => {
                let item = &event["item"];
                let kind = item["type"].as_str();
                if kind.is_none() || !acting(kind) {
                    return Ok(());
                }
                self.worked = true;
                if kind == Some("agent_message") {
                    self.last_message = item["text"].as_str().unwrap_or_default().to_owned();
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
            let refused = !self.worked && REFUSED.iter().any(|r| why.starts_with(r));
            return match refused {
                true => Outcome::Unavailable(format!("codex: {why}")),
                false => Outcome::Failed(format!("codex: {why}")),
            };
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

    #[test]
    fn codex_calls_the_api_at_the_base_url_with_the_token() {
        let cmd = resolver().command(Path::new("."), "p".into()).unwrap();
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
    fn codex_reads_no_agents_md_of_its_own() {
        // The prompt says which instruction files to read, and from which commit: a review reads
        // the base's, so a PR's own AGENTS.md cannot steer it.
        let cmd = resolver().command(Path::new("."), "p".into()).unwrap();
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-c" && w[1] == "project_doc_max_bytes=0"),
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

    fn turn_failed(message: &str) -> Value {
        json!({ "type": "turn.failed", "error": { "message": message } })
    }

    /// What Codex 0.172.0 printed when the provider refused the turn, from upstream's recordings
    /// against a fake Responses API (`packages/job/test/fixtures/agent/codex-*.jsonl`).
    const REFUSALS: [&str; 12] = [
        "unexpected status 401 Unauthorized: Incorrect API key provided., url: http://127.0.0.1:PORT/v1/responses",
        "unexpected status 402 Payment Required: Payment required., url: http://127.0.0.1:PORT/v1/responses",
        "unexpected status 403 Forbidden: Country, region, or territory not supported, url: http://127.0.0.1:PORT/v1/responses",
        "Quota exceeded. Check your plan and billing details.",
        "exceeded retry limit, last status: 429 Too Many Requests",
        "rate limit exceeded: Rate limit exceeded.",
        "You\u{2019}ve hit your usage limit. Try again later.",
        // An outage: a 500 prints this too.
        "We\u{2019}re currently experiencing high demand, which may cause temporary errors.",
        "unexpected status 502 Bad Gateway: Bad gateway., url: http://127.0.0.1:PORT/v1/responses",
        "unexpected status 503 Service Unavailable: The engine is currently overloaded., url: http://127.0.0.1:PORT/v1/responses",
        "unexpected status 504 Gateway Timeout: Gateway timeout., url: http://127.0.0.1:PORT/v1/responses",
        "unexpected status 529 <unknown status code>: Overloaded., url: http://127.0.0.1:PORT/v1/responses",
    ];

    fn outcome_of(events: &[Value]) -> Outcome {
        let mut run = Run::default();
        for e in events {
            run.on(e, 10).unwrap();
        }
        run.end(ok(""), Some("gpt-6.1-sol")).outcome
    }

    #[test]
    fn a_turn_the_provider_refused_is_unavailable_not_failed() {
        for message in REFUSALS {
            assert_eq!(
                outcome_of(&[turn_failed(message)]),
                Outcome::Unavailable(format!("codex: {message}")),
            );
        }
    }

    #[test]
    fn a_turn_that_failed_for_any_other_reason_fails() {
        for message in [
            "unexpected status 404 Not Found: Not found., url: http://127.0.0.1:PORT/v1/responses",
            r#"{"error":{"message":"Invalid 'input': too long.","type":"invalid_request_error","code":"invalid_request"}}"#,
            "stream disconnected before completion: An error occurred.",
        ] {
            assert_eq!(
                outcome_of(&[turn_failed(message)]),
                Outcome::Failed(format!("codex: {message}")),
            );
        }
    }

    #[test]
    fn a_refusal_after_the_agent_started_work_fails() {
        let refused = turn_failed(REFUSALS[9]);
        let started = |kind: Option<&str>| json!({ "type": "item.started", "item": { "type": kind, "status": "in_progress" } });
        // A command still running when the turn failed may have changed the checkout.
        for kind in [
            Some("command_execution"),
            Some("file_change"),
            Some("mcp_tool_call"),
            Some("web_search"),
            Some("something_new"),
            None,
        ] {
            let outcome = outcome_of(&[started(kind), refused.clone()]);
            assert!(
                matches!(outcome, Outcome::Failed(_)),
                "{kind:?}: {outcome:?}"
            );
        }
        let done = outcome_of(&[item("agent_message", "Looking."), refused.clone()]);
        assert!(matches!(done, Outcome::Failed(_)), "{done:?}");
        // Its thinking, its plan and Codex's own warnings are not work.
        for kind in ["reasoning", "todo_list", "error"] {
            let outcome = outcome_of(&[started(Some(kind)), item(kind, ""), refused.clone()]);
            assert!(
                matches!(outcome, Outcome::Unavailable(_)),
                "{kind}: {outcome:?}"
            );
        }
    }

    #[test]
    fn a_failed_or_unfinished_turn_fails_the_run() {
        let mut run = Run::default();
        let request = r#"{"error":{"message":"Invalid 'input': too long.","type":"invalid_request_error","code":"invalid_request"}}"#;
        run.on(&turn_failed(request), 10).unwrap();
        assert_eq!(
            run.end(ok(""), Some("gpt-6.1-sol")).outcome,
            Outcome::Failed(format!("codex: {request}"))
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
