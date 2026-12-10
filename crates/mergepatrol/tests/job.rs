//! Runs the real `mergepatrol job` binary through `LocalExecutor`, against local git repos.

#![cfg(test)]

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use mergepatrol_core::{CheckFailure, Provider};
use mergepatrol_executor::protocol::{
    ANSWER_FILE, ApiAccess, BUNDLE_FILE, JobOutcome, JobSpec, REVIEW_FILE, ResolverSpec,
    ReviewOutput, Task, Update,
};
use mergepatrol_executor::{Executor, LocalExecutor};

/// Where the spec says the workspace adds a key.
const SETTINGS: &str = "https://mergeloop.test/acme/settings";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn commit(dir: &Path, file: &str, content: &str) -> String {
    std::fs::write(dir.join(file), content).unwrap();
    git(dir, &["add", file]);
    git(dir, &["commit", "-q", "-m", &format!("change {file}")]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A remote with `main` and a `pr` branch. The PR changes `pr_file`, the trunk changes `trunk_file`.
fn remote(dir: &Path, pr_file: &str, trunk_file: &str) -> (String, String) {
    git(dir, &["init", "-q", "-b", "main"]);
    commit(dir, "shared.txt", "base\n");
    git(dir, &["checkout", "-q", "-b", "pr"]);
    let head = commit(dir, pr_file, "from the pr\n");
    git(dir, &["checkout", "-q", "main"]);
    let trunk = commit(dir, trunk_file, "from main\n");
    (head, trunk)
}

fn spec(url: &Path, head: &str, trunk: &str) -> JobSpec {
    JobSpec {
        repo: "o/r".into(),
        clone_url: url.to_str().unwrap().into(),
        token: String::new(),
        head_ref: "refs/heads/pr".into(),
        head_sha: head.into(),
        trunk: "main".into(),
        trunk_sha: trunk.into(),
        base_ref: None,
        upstream: None,
        pr_title: "t".into(),
        pr_body: String::new(),
        verify: Vec::new(),
        leave_conflicts: false,
        resolver: ResolverSpec {
            provider: Default::default(),
            model: "claude-opus-5-5".into(),
            effort: "medium".into(),
            timeout_secs: 60,
            max_turns: 5,
            api: None,
            settings_url: Some(SETTINGS.into()),
        },
        task: Default::default(),
        update: Default::default(),
    }
}

fn executor() -> LocalExecutor {
    LocalExecutor {
        program: env!("CARGO_BIN_EXE_mergepatrol").into(),
        args: Vec::new(),
        timeout: Duration::from_secs(60),
    }
}

#[tokio::test]
async fn clean_rebase_comes_back_as_a_bundle() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let out = tmp.path().join("out");
    let result = executor()
        .run("t1", &spec(&origin, &head, &trunk), &out)
        .await
        .unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");

    // The bundle holds one commit on top of the trunk, with both changes.
    let check = tmp.path().join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(&check, &["fetch", "-q", origin.to_str().unwrap(), "main"]);
    git(
        &check,
        &[
            "fetch",
            "-q",
            out.join(BUNDLE_FILE).to_str().unwrap(),
            "refs/heads/result:refs/heads/result",
        ],
    );
    assert_eq!(git(&check, &["rev-parse", "result~1"]), trunk);
    assert_eq!(git(&check, &["show", "result:feature.txt"]), "from the pr");
}

#[tokio::test]
async fn a_stack_layer_replays_only_its_own_commits_onto_the_layer_below() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit(&origin, "shared.txt", "base\n");
    git(&origin, &["checkout", "-q", "-b", "l1"]);
    let l1 = commit(&origin, "l1.txt", "layer 1\n");
    git(&origin, &["checkout", "-q", "-b", "l2"]);
    let l2 = commit(&origin, "l2.txt", "layer 2\n");
    // The layer below, rebased onto a trunk that moved: other commits than `l1`.
    git(&origin, &["checkout", "-q", "main"]);
    commit(&origin, "other.txt", "from main\n");
    git(&origin, &["checkout", "-q", "-b", "l1-rebased"]);
    let l1_rebased = commit(&origin, "l1.txt", "layer 1\n");

    let spec = JobSpec {
        head_ref: "refs/heads/l2".into(),
        base_ref: Some("l1-rebased".into()),
        upstream: Some(l1),
        ..spec(&origin, &l2, &l1_rebased)
    };
    let out = tmp.path().join("out");
    let result = executor().run("t-stack", &spec, &out).await.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");

    let check = tmp.path().join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(
        &check,
        &["fetch", "-q", origin.to_str().unwrap(), "l1-rebased"],
    );
    git(
        &check,
        &[
            "fetch",
            "-q",
            out.join(BUNDLE_FILE).to_str().unwrap(),
            "refs/heads/result:refs/heads/result",
        ],
    );
    // One commit, layer 2's, on the rebased layer 1.
    assert_eq!(git(&check, &["rev-parse", "result~1"]), l1_rebased);
    assert_eq!(git(&check, &["show", "result:l2.txt"]), "layer 2");
}

#[tokio::test]
async fn a_rebase_that_leaves_nothing_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (_, trunk) = remote(&origin, "feature.txt", "other.txt");

    let out = tmp.path().join("out");
    let result = executor()
        .run("t5", &spec(&origin, &trunk, &trunk), &out)
        .await
        .unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    assert!(
        reason.contains("its changes are already on main"),
        "{reason}"
    );
}

#[tokio::test]
async fn a_conflict_left_for_off_the_lane_stops_with_no_agent() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "shared.txt", "shared.txt");

    let mut spec = spec(&origin, &head, &trunk);
    spec.leave_conflicts = true;
    let result = executor()
        .run("t8", &spec, &tmp.path().join("out"))
        .await
        .unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.starts_with("it conflicts in shared.txt"), "{reason}");
}

#[tokio::test]
async fn conflict_without_a_key_fails_with_the_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "shared.txt", "shared.txt");

    let out = tmp.path().join("out");
    let result = executor()
        .run("t2", &spec(&origin, &head, &trunk), &out)
        .await
        .unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    // Whose key it needs, and where to add it.
    assert!(reason.contains("no Anthropic API key"), "{reason}");
    assert!(reason.contains(SETTINGS), "{reason}");
    assert_eq!(result.events[0].kind, "conflict");
    assert!(!out.join(BUNDLE_FILE).exists());
}

#[tokio::test]
async fn fix_without_a_key_fails_with_the_reason() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let mut spec = spec(&origin, &head, &trunk);
    spec.task = Task::FixChecks {
        failures: vec![CheckFailure {
            name: "ci".into(),
            details: "it broke".into(),
        }],
    };
    let out = tmp.path().join("out");
    let result = executor().run("t3", &spec, &out).await.unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.contains("no Anthropic API key"), "{reason}");
    assert!(!out.join(BUNDLE_FILE).exists());
}

#[tokio::test]
async fn an_openai_fix_runs_codex_and_needs_its_key() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.provider = Provider::OpenAi;
    spec.resolver.model = "gpt-6.1-sol".into();
    spec.task = Task::FixChecks {
        failures: vec![CheckFailure {
            name: "ci".into(),
            details: "it broke".into(),
        }],
    };
    let out = tmp.path().join("out");
    let result = executor().run("t4", &spec, &out).await.unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    // Codex says whose key is missing; the Claude CLI would ask for Anthropic's.
    assert!(reason.contains("no OpenAI API key"), "{reason}");
    assert!(!out.join(BUNDLE_FILE).exists());
}

/// An executor whose job finds, on its `PATH`, a `claude` that takes one turn, says `answer`
/// and that the run cost $0.12, and changes nothing.
fn with_fake_claude(dir: &Path, answer: &str) -> LocalExecutor {
    with_fake_claude_running(dir, "", answer)
}

/// `with_fake_claude`, with a `claude` that first runs `shell` in the worktree.
fn with_fake_claude_running(dir: &Path, shell: &str, answer: &str) -> LocalExecutor {
    let bin = dir.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let events = [
        serde_json::json!({ "type": "assistant" }),
        // 10,000 input at $4 and 4,000 output at $20 per million on Claude Opus 5.5: $0.12.
        serde_json::json!({ "type": "result", "result": answer, "modelUsage": {
            "claude-opus-5-5": {
                "inputTokens": 10_000, "outputTokens": 4_000, "cacheReadInputTokens": 0,
                "cacheCreationInputTokens": 0, "cacheCreationEphemeral5mInputTokens": 0,
                "cacheCreationEphemeral1hInputTokens": 0,
            },
        }}),
    ];
    let lines: String = events.iter().map(|e| format!("echo '{e}'\n")).collect();
    let lines = format!("{shell}\n{lines}");
    // A script this test writes, which a process then executes, can be "Text file busy"
    // (ETXTBSY): another test of this binary that forks while the file is written holds its
    // descriptor open until its own `exec`. So neither file is written here and executed: `sh`
    // reads the fake job's script, and that script writes the fake `claude` that the job runs.
    std::fs::write(dir.join("claude"), format!("#!/bin/sh\n{lines}")).unwrap();
    let job = dir.join("job.sh");
    std::fs::write(
        &job,
        format!(
            "cp {dir}/claude {bin}/claude\nchmod +x {bin}/claude\n\
             PATH={bin}:$PATH exec {job_bin} \"$@\"\n",
            dir = dir.display(),
            bin = bin.display(),
            job_bin = env!("CARGO_BIN_EXE_mergepatrol"),
        ),
    )
    .unwrap();
    LocalExecutor {
        program: "sh".into(),
        args: vec![job.display().to_string()],
        timeout: Duration::from_secs(60),
    }
}

#[tokio::test]
async fn a_fix_that_fails_still_tells_what_it_spent() {
    for (answer, why) in [
        (
            "MERGEPATROL_GIVE_UP: a flaky test",
            "the agent gave up: a flaky test",
        ),
        ("Fixed.", "the agent changed nothing"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

        let mut spec = spec(&origin, &head, &trunk);
        spec.resolver.api = Some(ApiAccess {
            base_url: "http://127.0.0.1:9".into(),
            token: "job-token".into(),
            on_plan: false,
        });
        spec.task = Task::FixChecks {
            failures: vec![CheckFailure {
                name: "ci".into(),
                details: "it broke".into(),
            }],
        };
        let out = tmp.path().join("out");
        let result = with_fake_claude(tmp.path(), answer)
            .run("t5", &spec, &out)
            .await
            .unwrap();
        let JobOutcome::Failed { reason } = &result.outcome else {
            panic!("{result:?}")
        };
        assert!(reason.contains(why), "{reason}");
        let spent = result.events.last().unwrap();
        assert_eq!(spent.kind, "unfixed", "{result:?}");
        assert_eq!(
            spent.message,
            "1 turns, $0.12, by claude-opus-5-5 at medium effort"
        );
    }
}

#[tokio::test]
async fn a_fix_that_proposes_a_title_says_it_for_the_orchestrator_to_set() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let seen = tmp.path().join("prompt");
    let shell = format!("printf '%s' \"$*\" > {}", seen.display());
    let answer = "MERGEPATROL_RETITLE: fix: stop the leak";
    let executor = with_fake_claude_running(tmp.path(), &shell, answer);
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::FixChecks {
        failures: vec![CheckFailure {
            name: "pr-title".into(),
            details: "no type in the title".into(),
        }],
    };
    let out = tmp.path().join("out");
    let result = executor.run("t8", &spec, &out).await.unwrap();
    let JobOutcome::Failed { reason } = &result.outcome else {
        panic!("{result:?}")
    };
    assert_eq!(reason, "the agent proposes the title: fix: stop the leak");
    assert_eq!(result.events.last().unwrap().kind, "fix", "{result:?}");
    assert!(!out.join(BUNDLE_FILE).exists());
    let prompt = std::fs::read_to_string(&seen).unwrap();
    assert!(
        prompt.contains("MERGEPATROL_RETITLE: <the new title>"),
        "{prompt}"
    );
}

#[tokio::test]
async fn a_rebase_agent_with_a_shell_may_regenerate_but_not_move_head() {
    let run = |shell: &'static str| async move {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir(&origin).unwrap();
        let (head, trunk) = remote(&origin, "shared.txt", "shared.txt");
        let mut spec = spec(&origin, &head, &trunk);
        spec.resolver.api = Some(ApiAccess {
            base_url: "http://127.0.0.1:9".into(),
            token: "job-token".into(),
            on_plan: false,
        });
        let out = tmp.path().join("out");
        let result = with_fake_claude_running(tmp.path(), shell, "Resolved.")
            .run("t9", &spec, &out)
            .await
            .unwrap();
        let resolved = result.events.iter().any(|e| e.kind == "resolved");
        (result.outcome, out.join(BUNDLE_FILE).exists(), resolved)
    };

    let (outcome, bundled, resolved) = run("echo generated > shared.txt").await;
    assert!(matches!(outcome, JobOutcome::Done), "{outcome:?}");
    assert!(bundled);
    assert!(
        resolved,
        "the orchestrator reads this to withhold the approval"
    );

    let committed = "echo generated > shared.txt && git add -A && \
        git -c user.name=a -c user.email=a@example.com commit -qm moved";
    let (outcome, bundled, _) = run(committed).await;
    let JobOutcome::Failed { reason } = outcome else {
        panic!("{outcome:?}")
    };
    assert!(reason.contains("the agent moved HEAD"), "{reason}");
    assert!(!bundled);
}

/// Runs a fix of `feature.txt` whose agent runs `shell` and answers `answer`, then MergeLoop runs
/// `verify`: the fix commit's message, and the files it changed.
async fn fixed_with(shell: &str, answer: &str, verify: &[&str]) -> (String, String) {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let executor = with_fake_claude_running(tmp.path(), shell, answer);
    let mut spec = spec(&origin, &head, &trunk);
    spec.verify = verify.iter().map(|c| c.to_string()).collect();
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::FixChecks {
        failures: vec![CheckFailure {
            name: "Desktop Knip".into(),
            details: "feature.txt is wrong".into(),
        }],
    };
    let out = tmp.path().join("out");
    let result = executor.run("t-fix", &spec, &out).await.unwrap();
    assert!(matches!(result.outcome, JobOutcome::Done), "{result:?}");

    let check = tmp.path().join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(&check, &["fetch", "-q", origin.to_str().unwrap(), "pr"]);
    git(
        &check,
        &[
            "fetch",
            "-q",
            out.join(BUNDLE_FILE).to_str().unwrap(),
            "refs/heads/result:refs/heads/result",
        ],
    );
    (
        git(&check, &["log", "-1", "--format=%B", "result"]),
        git(&check, &["diff", "--name-only", "result~1", "result"]),
    )
}

#[tokio::test]
async fn a_fix_is_committed_with_the_subject_the_agent_writes() {
    let answer = "MERGELOOP_COMMIT: fix(auth): stop exporting Session";
    let (message, _) = fixed_with("echo fixed > feature.txt", answer, &[]).await;
    assert!(
        message.starts_with("fix(auth): stop exporting Session\n\nFixed-by: mergeloop"),
        "{message}"
    );
}

#[tokio::test]
async fn a_fix_without_a_subject_names_the_check() {
    let (message, _) = fixed_with("echo fixed > feature.txt", "done", &[]).await;
    assert!(message.starts_with("Fix Desktop Knip\n\n"), "{message}");
}

#[tokio::test]
async fn a_fix_keeps_the_agents_new_files_but_not_what_the_checks_leave() {
    let shell = "echo fixed > feature.txt && echo new > added.txt";
    let (_, files) = fixed_with(shell, "done", &["echo junk > coverage.out"]).await;
    assert_eq!(files, "added.txt\nfeature.txt");
}

#[tokio::test]
async fn a_fix_on_a_stack_layer_goes_on_top_of_that_layer() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit(&origin, "shared.txt", "base\n");
    git(&origin, &["checkout", "-q", "-b", "l1"]);
    let l1 = commit(&origin, "l1.txt", "layer 1\n");
    git(&origin, &["checkout", "-q", "-b", "l2"]);
    let l2 = commit(&origin, "l2.txt", "layer 2\n");

    let executor = with_fake_claude_running(tmp.path(), "echo fixed > l2.txt", "done");
    let mut spec = JobSpec {
        head_ref: "refs/heads/l2".into(),
        base_ref: Some("l1".into()),
        upstream: Some(l1.clone()),
        ..spec(&origin, &l2, &l1)
    };
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::FixChecks {
        failures: vec![CheckFailure {
            name: "ci".into(),
            details: "l2.txt is wrong".into(),
        }],
    };
    let out = tmp.path().join("out");
    let result = executor.run("t-layer", &spec, &out).await.unwrap();
    assert!(matches!(result.outcome, JobOutcome::Done), "{result:?}");

    let check = tmp.path().join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(&check, &["fetch", "-q", origin.to_str().unwrap(), "l2"]);
    git(
        &check,
        &[
            "fetch",
            "-q",
            out.join(BUNDLE_FILE).to_str().unwrap(),
            "refs/heads/result:refs/heads/result",
        ],
    );
    assert_eq!(git(&check, &["rev-parse", "result~1"]), l2);
    assert_eq!(git(&check, &["show", "result:l2.txt"]), "fixed");
}

#[tokio::test]
async fn a_review_since_an_approval_names_only_the_queues_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    let trunk = commit(&origin, "app.rs", "one\n");
    git(&origin, &["checkout", "-q", "-b", "pr"]);
    let approved = commit(&origin, "app.rs", "two\n");
    std::fs::write(origin.join("app.rs"), "three\n").unwrap();
    git(&origin, &["add", "-A"]);
    git(
        &origin,
        &["commit", "-qm", "Fix ci\n\nFixed-by: mergeloop, a"],
    );
    let head = git(&origin, &["rev-parse", "HEAD"]);

    let seen = tmp.path().join("prompt");
    let keep = format!("printf '%s' \"$*\" > {}", seen.display());
    let answer = r#"{"summary":"s","findings":[]}"#;
    let executor = with_fake_claude_running(tmp.path(), &keep, answer);
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(mergepatrol_executor::protocol::ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "t".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: Some(approved),
        reviewed: None,
        depth: mergepatrol_core::Depth::Standard,
        max_turns: None,
    };
    let result = executor
        .run("t6", &spec, &tmp.path().join("out"))
        .await
        .unwrap();
    assert!(matches!(result.outcome, JobOutcome::Done), "{result:?}");
    let prompt = std::fs::read_to_string(&seen).unwrap();
    assert!(prompt.contains("Review only these commits"), "{prompt}");
    assert!(prompt.contains("Fix ci"), "{prompt}");
}

/// The prompt a review job gives its agent, of `head` in `origin`, after a review of `reviewed`.
async fn review_prompt_after(
    tmp: &Path,
    origin: &Path,
    trunk: &str,
    head: &str,
    reviewed: &str,
) -> String {
    let seen = tmp.join("prompt");
    let keep = format!("printf '%s' \"$*\" > {}", seen.display());
    let answer = r#"{"summary":"s","findings":[]}"#;
    let executor = with_fake_claude_running(tmp, &keep, answer);
    let mut spec = spec(origin, head, trunk);
    spec.resolver.api = Some(mergepatrol_executor::protocol::ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "t".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: None,
        reviewed: Some(reviewed.into()),
        depth: mergepatrol_core::Depth::Standard,
        max_turns: None,
    };
    let result = executor.run("t7", &spec, &tmp.join("out")).await.unwrap();
    assert!(matches!(result.outcome, JobOutcome::Done), "{result:?}");
    std::fs::read_to_string(&seen).unwrap()
}

/// A remote whose `pr` branch was reviewed at its one commit: the trunk's head and that commit.
fn reviewed_pr(origin: &Path) -> (String, String) {
    std::fs::create_dir(origin).unwrap();
    git(origin, &["init", "-q", "-b", "main"]);
    let trunk = commit(origin, "app.rs", "one\n");
    git(origin, &["checkout", "-q", "-b", "pr"]);
    (trunk, commit(origin, "app.rs", "two\n"))
}

#[tokio::test]
async fn a_review_after_findings_went_back_reads_only_what_changed_since() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let (trunk, reviewed) = reviewed_pr(&origin);
    let head = commit(&origin, "app.rs", "three\n");

    let prompt = review_prompt_after(tmp.path(), &origin, &trunk, &head, &reviewed).await;
    assert!(
        prompt.contains(&format!("Review only `git diff {reviewed}..HEAD`")),
        "{prompt}"
    );
}

#[tokio::test]
async fn a_review_after_a_rebase_reads_the_whole_pr_again() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let (_, reviewed) = reviewed_pr(&origin);
    git(&origin, &["checkout", "-q", "main"]);
    let trunk = commit(&origin, "other.rs", "moved on\n");
    git(&origin, &["checkout", "-q", "pr"]);
    git(&origin, &["rebase", "-q", "main"]);
    let head = commit(&origin, "app.rs", "three\n");

    let prompt = review_prompt_after(tmp.path(), &origin, &trunk, &head, &reviewed).await;
    assert!(!prompt.contains("Review only"), "{prompt}");
}

#[tokio::test]
async fn a_review_after_the_trunk_was_merged_in_reads_the_whole_pr_again() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    let (_, reviewed) = reviewed_pr(&origin);
    git(&origin, &["checkout", "-q", "main"]);
    let trunk = commit(&origin, "other.rs", "moved on\n");
    git(&origin, &["checkout", "-q", "pr"]);
    // As GitHub's "Update branch" does: the head still descends from the reviewed one.
    git(&origin, &["merge", "-q", "--no-edit", "main"]);
    let head = commit(&origin, "app.rs", "three\n");

    let prompt = review_prompt_after(tmp.path(), &origin, &trunk, &head, &reviewed).await;
    assert!(!prompt.contains("Review only"), "{prompt}");
}

#[tokio::test]
async fn a_review_writes_what_the_agent_found_with_the_code_it_is_about() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    let trunk = commit(&origin, "app.rs", &lines);
    git(&origin, &["checkout", "-q", "-b", "pr"]);
    let changed = lines
        .replace("line 10\n", "line 10 changed\n")
        .replace("line 19\n", "line 19 changed\n");
    let head = commit(&origin, "app.rs", &changed);

    let answer = serde_json::json!({
        "summary": "It changes a line.",
        "findings": [{
            "kind": "security", "title": "Line 10 changed", "file": "app.rs", "line": 10,
            "confidence": 64, "lean": "fine", "finding": "f", "unsure": "u",
            "checked": ["c"], "would_clear": "w", "suggestion": "s",
            "related": [{ "file": "app.rs", "line": 2, "why": "context" }],
            "also_at": [{ "file": "app.rs", "line": 19 }]
        }]
    })
    .to_string();
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: None,
        reviewed: None,
        depth: mergepatrol_core::Depth::Standard,
        max_turns: None,
    };
    let out = tmp.path().join("out");
    // The fake CLI echoes its answer, so one line: `echo` would break a `\n`.
    let result = with_fake_claude(tmp.path(), &format!("Here it is: {answer}"))
        .run("t6", &spec, &out)
        .await
        .unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    assert!(!out.join(BUNDLE_FILE).exists(), "a review returns no code");
    let spent = result.events.last().unwrap();
    assert_eq!(spent.kind, "reviewed", "{result:?}");

    let review: ReviewOutput =
        serde_json::from_slice(&std::fs::read(out.join(REVIEW_FILE)).unwrap()).unwrap();
    let f = &review.findings[0];
    assert_eq!(f.id, "f1");
    let hot: Vec<&str> = f
        .code
        .iter()
        .filter(|c| c.hot)
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(hot, ["line 10 changed"]);
    assert!(
        f.code.iter().any(|c| c.text == "line 10"),
        "the removed line shows"
    );
    let related: Vec<&str> = f.related[0].code.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(related, ["line 1", "line 2", "line 3", "line 4", "line 5"]);
    // Each other place the bug is shows the PR's change there.
    let also: Vec<&str> = f.also_at[0]
        .code
        .iter()
        .filter(|c| c.hot)
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(also, ["line 19 changed"]);

    // A question about it, answered in plain text.
    spec.task = Task::Question {
        finding: Box::new(f.clone()),
        question: "Why?".into(),
        sent_back: false,
    };
    let tmp2 = tempfile::tempdir().unwrap();
    let out = tmp2.path().join("out");
    let result = with_fake_claude(tmp2.path(), "Because it is.")
        .run("t7", &spec, &out)
        .await
        .unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    assert_eq!(
        std::fs::read_to_string(out.join(ANSWER_FILE)).unwrap(),
        "Because it is."
    );
}

/// The review's word that a command fails counts for nothing: the job runs each change's command
/// on the head with only the files it names.
#[tokio::test]
async fn evidence_counts_only_once_the_job_saw_it_fail() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "app.txt", "other.txt");
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: None,
        reviewed: None,
        depth: mergepatrol_core::Depth::Standard,
        max_turns: None,
    };
    let change = |title: &str, evidence: serde_json::Value| {
        serde_json::json!({
            "kind": "other", "title": title, "file": "app.txt", "line": 1, "confidence": 90,
            "lean": "change", "finding": "f", "suggestion": "s", "evidence": evidence
        })
    };
    let answer = serde_json::json!({
        "summary": "s",
        "findings": [
            change("App is not fixed", serde_json::json!({
                "command": "sh check.sh", "files": ["check.sh"]
            })),
            change("Says it failed", serde_json::json!({
                "command": "true", "files": [], "output": "FAILED", "failed": true
            })),
            change("Writes a workflow", serde_json::json!({
                "command": "sh .github/check.sh", "files": [".github/check.sh"]
            })),
            change("Needs a tool the checkout lacks", serde_json::json!({
                "command": "no-such-tool test", "files": []
            })),
            change("Leaves something behind", serde_json::json!({
                "command": "touch from-a-command; exit 1", "files": []
            })),
            change("Sees what others left", serde_json::json!({
                "command": "test ! -e leftover && test ! -e from-a-command", "files": []
            })),
        ]
    })
    .to_string();
    // The agent writes its test, something it does not name, and an ignored file, as a build or
    // an install would.
    let shell = "printf 'grep -q fixed app.txt\\n' > check.sh && echo noise > noise.txt \
        && printf 'leftover\\nfrom-a-command\\n' >> \"$(git rev-parse --git-path info/exclude)\" \
        && touch leftover";
    let out = tmp.path().join("out");
    let result = with_fake_claude_running(tmp.path(), shell, &answer)
        .run("t8", &spec, &out)
        .await
        .unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    let review: ReviewOutput =
        serde_json::from_slice(&std::fs::read(out.join(REVIEW_FILE)).unwrap()).unwrap();
    let evidence = |i: usize| review.findings[i].evidence.clone().unwrap();
    let shown = evidence(0);
    assert!(shown.failed, "{shown:?}");
    assert!(shown.patch.contains("+grep -q fixed app.txt"), "{shown:?}");
    assert!(!shown.patch.contains("noise"), "{shown:?}");
    assert!(
        !evidence(1).failed,
        "the agent's word is not MergeLoop's run"
    );
    assert_eq!(evidence(1).output, "");
    assert!(!evidence(2).failed);
    assert!(evidence(2).output.contains(".github/check.sh"));
    // A command the shell cannot find shows the checkout, not the PR.
    assert!(!evidence(3).failed, "{:?}", evidence(3));
    // Each command runs on a fresh tree: no ignored file the agent or an earlier command left.
    assert!(evidence(4).failed);
    assert!(!evidence(5).failed, "{:?}", evidence(5));
}

#[tokio::test]
async fn a_review_the_agent_cannot_give_fails_and_says_why() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: None,
        reviewed: None,
        depth: mergepatrol_core::Depth::Standard,
        max_turns: None,
    };
    let out = tmp.path().join("out");
    let result = with_fake_claude(tmp.path(), "Looks good to me!")
        .run("t8", &spec, &out)
        .await
        .unwrap();
    let JobOutcome::Failed { reason } = &result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.contains("not JSON"), "{reason}");
    assert_eq!(result.events.last().unwrap().kind, "unreviewed");
}

#[tokio::test]
async fn a_review_enforces_the_turn_limit_from_the_orchestrator() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");
    let mut spec = spec(&origin, &head, &trunk);
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    spec.task = Task::Review {
        answered: Vec::new(),
        sent_back: Vec::new(),
        since: None,
        reviewed: None,
        depth: mergepatrol_core::Depth::Standard,
        max_turns: Some(0),
    };

    let result = with_fake_claude(tmp.path(), r#"{"summary":"s","findings":[]}"#)
        .run("review-limit", &spec, &tmp.path().join("out"))
        .await
        .unwrap();
    let JobOutcome::OverTurns { reason } = result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.contains("Claude went over 0 turns"), "{reason}");
}

/// The same clean rebase, in a container from the job image, through `DockerExecutor`.
/// Needs Docker, `docker build --target job -t mergepatrol-job:latest .`, and `git daemon`.
/// `cargo test -p mergepatrol --test job -- --ignored`
#[tokio::test]
#[ignore]
async fn docker_executor_runs_a_job_in_a_container() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");

    let (mut daemon, port) = git_daemon(tmp.path());

    let mut spec = spec(&origin, &head, &trunk);
    spec.clone_url = format!("git://host.docker.internal:{port}/origin");
    let docker = mergepatrol_executor::DockerExecutor {
        image: "mergepatrol-job:latest".into(),
        runtime: None,
        network: None,
        resolv_conf: None,
        memory: "1g".into(),
        cpus: "1".into(),
        timeout: Duration::from_secs(120),
    };
    let out = tmp.path().join("out");
    let result = docker.run("test", &spec, &out).await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();

    let result = result.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    assert!(out.join(BUNDLE_FILE).exists());
}

/// A job that is cut off (its queue stopped) leaves no container or volume behind.
/// Needs Docker and the job image. `cargo test -p mergepatrol --test job -- --ignored`
#[tokio::test]
#[ignore]
async fn a_cut_off_docker_job_leaves_no_container() {
    let tmp = tempfile::tempdir().unwrap();
    let mut spec = spec(tmp.path(), "0", "0");
    // An address that never answers: the job hangs in its first fetch.
    spec.clone_url = "git://10.255.255.1/never".into();
    let docker = mergepatrol_executor::DockerExecutor {
        image: "mergepatrol-job:latest".into(),
        runtime: None,
        network: None,
        resolv_conf: None,
        memory: "1g".into(),
        cpus: "1".into(),
        timeout: Duration::from_secs(120),
    };
    let out = tmp.path().join("out");
    let name = "name=^mergepatrol-job-cut-off$";
    // From an earlier failed run of this test.
    Command::new("docker")
        .args(["rm", "-f", "-v", "mergepatrol-job-cut-off"])
        .output()
        .unwrap();
    let job = tokio::spawn(async move { docker.run("cut-off", &spec, &out).await });
    let containers = || {
        let out = Command::new("docker")
            .args(["ps", "-aq", "--filter", name])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let running = || {
        let out = Command::new("docker")
            .args(["ps", "-q", "--filter", name, "--filter", "status=running"])
            .output()
            .unwrap();
        !out.stdout.is_empty()
    };
    for _ in 0..50 {
        if running() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(running(), "the job never started");

    job.abort();
    let _ = job.await;
    for _ in 0..50 {
        if containers().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    panic!("the container is still there: {}", containers());
}

/// The whole OpenAI path: the job hits a conflict, and Codex resolves it through the
/// orchestrator's proxy, which holds the key. Needs `codex` on PATH and OPENAI_API_KEY. For
/// another Responses API as the upstream, set JOB_LIVE_OPENAI_UPSTREAM (without `/v1`),
/// JOB_LIVE_OPENAI_KEY and JOB_LIVE_OPENAI_MODEL.
/// `cargo test -p mergepatrol --test job -- --ignored an_openai_conflict`
#[tokio::test]
#[ignore = "needs codex and an API key"]
async fn an_openai_conflict_is_resolved_through_the_proxy() {
    use std::sync::Arc;

    use mergepatrol_executor::protocol::ApiAccess;
    use mergepatrol_executor::proxy::{Api, ApiProxy, Credential, Upstreams};

    let env = |name: &str| std::env::var(name).ok();
    let proxy = Arc::new(ApiProxy::new(Upstreams {
        openai: env("JOB_LIVE_OPENAI_UPSTREAM").unwrap_or_else(|| "https://api.openai.com".into()),
        ..Upstreams::default()
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(axum::serve(listener, proxy.clone().router()).into_future());
    let key = env("JOB_LIVE_OPENAI_KEY")
        .or_else(|| env("OPENAI_API_KEY"))
        .expect("an API key");
    let granted = proxy.grant(Provider::OpenAi, Credential::ApiKey(key.into()), 100);

    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit(
        &origin,
        "greet.py",
        "def greet(name):\n    return 'Hello ' + name\n",
    );
    git(&origin, &["checkout", "-q", "-b", "pr"]);
    let head = commit(
        &origin,
        "greet.py",
        "def greet(name):\n    return 'Hello, ' + name + '!'\n",
    );
    git(&origin, &["checkout", "-q", "main"]);
    let trunk = commit(
        &origin,
        "greet.py",
        "def greet(person):\n    return 'Hello ' + person\n",
    );

    let mut spec = spec(&origin, &head, &trunk);
    spec.pr_title = "Friendlier greeting".into();
    spec.resolver.provider = Provider::OpenAi;
    spec.resolver.model = env("JOB_LIVE_OPENAI_MODEL").unwrap_or_else(|| "gpt-6.1-sol".into());
    spec.resolver.timeout_secs = 300;
    spec.resolver.max_turns = 30;
    spec.resolver.api = Some(ApiAccess {
        base_url: Api::of(Provider::OpenAi, &spec.resolver.model).base_url(&proxy_url),
        token: granted.token.clone(),
        on_plan: false,
    });
    let out = tmp.path().join("out");
    let executor = LocalExecutor {
        program: env!("CARGO_BIN_EXE_mergepatrol").into(),
        args: Vec::new(),
        timeout: Duration::from_secs(360),
    };
    let result = executor.run("live", &spec, &out).await.unwrap();
    println!("{:#?}", result.events);
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    assert!(result.events.iter().any(|e| e.kind == "resolved"));

    // The resolution keeps both sides: the trunk's rename, and the PR's punctuation.
    let check = tmp.path().join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(&check, &["fetch", "-q", origin.to_str().unwrap(), "main"]);
    let bundle = out.join(BUNDLE_FILE);
    git(
        &check,
        &["fetch", "-q", bundle.to_str().unwrap(), "refs/heads/result"],
    );
    let resolved = git(&check, &["show", "FETCH_HEAD:greet.py"]);
    println!("{resolved}");
    assert!(
        resolved.contains("person") && resolved.contains('!'),
        "{resolved}"
    );
    let log = git(&check, &["log", "-1", "--format=%B", "FETCH_HEAD"]);
    assert!(log.contains("Resolved-by: mergeloop, codex ("), "{log}");
}

/// A branch kept up to date by merging, as #237's author does: `a.ts` conflicted with the trunk
/// once, and a merge commit on the branch resolved it. The trunk then moved on elsewhere.
/// Returns the remote's PR head and trunk.
fn merged_branch(dir: &Path) -> (String, String) {
    git(dir, &["init", "-q", "-b", "main"]);
    commit(dir, "a.ts", "base\n");
    git(dir, &["checkout", "-q", "-b", "pr"]);
    commit(dir, "a.ts", "pr\n");
    git(dir, &["checkout", "-q", "main"]);
    commit(dir, "a.ts", "main\n");
    git(dir, &["checkout", "-q", "pr"]);
    let out = Command::new("git")
        .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
        .args(["merge", "-q", "main"])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "the merge conflicts");
    git(dir, &["rev-parse", "-q", "--verify", "MERGE_HEAD"]);
    std::fs::write(dir.join("a.ts"), "main\npr\n").unwrap();
    git(dir, &["add", "a.ts"]);
    git(dir, &["commit", "-q", "--no-edit"]);
    let head = git(dir, &["rev-parse", "HEAD"]);
    assert_eq!(
        git(dir, &["rev-list", "--parents", "-n1", &head])
            .split(' ')
            .count(),
        3
    );
    git(dir, &["checkout", "-q", "main"]);
    let trunk = commit(dir, "other.txt", "from main\n");
    (head, trunk)
}

/// The job's bundle, fetched into a fresh repo with `main` from `origin`, at `result`.
fn fetched_result(dir: &Path, origin: &Path, out: &Path) -> std::path::PathBuf {
    let check = dir.join("check");
    std::fs::create_dir(&check).unwrap();
    git(&check, &["init", "-q"]);
    git(
        &check,
        &["fetch", "-q", origin.to_str().unwrap(), "main", "pr"],
    );
    git(
        &check,
        &[
            "fetch",
            "-q",
            out.join(BUNDLE_FILE).to_str().unwrap(),
            "refs/heads/result:refs/heads/result",
        ],
    );
    check
}

#[tokio::test]
async fn a_branch_that_merged_the_trunk_in_is_updated_by_merging_it_again() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = merged_branch(&origin);

    // No agent: the branch already resolves the conflict a rebase would replay.
    let mut spec = spec(&origin, &head, &trunk);
    spec.leave_conflicts = true;
    spec.update = Update::Either;
    let out = tmp.path().join("out");
    let result = executor().run("t-merged", &spec, &out).await.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");

    let check = fetched_result(tmp.path(), &origin, &out);
    assert_merge_of(&check, &head, &trunk);
    assert_eq!(git(&check, &["show", "result:a.ts"]), "main\npr");
    assert_eq!(git(&check, &["show", "result:other.txt"]), "from main");
    let message = git(&check, &["log", "-1", "--format=%B", "result"]);
    assert!(message.starts_with("Merge main into pr"), "{message}");
    assert!(message.contains("Updated-by: mergeloop"), "{message}");

    // A repo that merges PRs by rebasing them gets its rebase, conflict and all.
    spec.update = Update::Rebase;
    let result = executor()
        .run("t-merged-rebase", &spec, &tmp.path().join("out2"))
        .await
        .unwrap();
    let JobOutcome::Failed { reason } = result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.starts_with("it conflicts in a.ts"), "{reason}");
}

/// `result` is a merge commit of `trunk` into `head`.
fn assert_merge_of(check: &Path, head: &str, trunk: &str) {
    assert_eq!(
        git(check, &["rev-list", "--parents", "-n1", "result"]),
        format!("{} {head} {trunk}", git(check, &["rev-parse", "result"]))
    );
}

#[tokio::test]
async fn a_linear_branch_whose_rebase_conflicts_and_merge_does_not_is_merged() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit(&origin, "a.ts", "base\n");
    git(&origin, &["checkout", "-q", "-b", "pr"]);
    // A change to `a.ts` the branch later undoes: replayed, it conflicts; merged, it is gone.
    commit(&origin, "a.ts", "tried\n");
    commit(&origin, "a.ts", "base\n");
    let head = commit(&origin, "feature.txt", "from the pr\n");
    git(&origin, &["checkout", "-q", "main"]);
    let trunk = commit(&origin, "a.ts", "main\n");

    let mut spec = spec(&origin, &head, &trunk);
    spec.leave_conflicts = true;
    spec.update = Update::Either;
    let out = tmp.path().join("out");
    let result = executor().run("t-linear", &spec, &out).await.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    let check = fetched_result(tmp.path(), &origin, &out);
    assert_merge_of(&check, &head, &trunk);
    assert_eq!(git(&check, &["show", "result:a.ts"]), "main");
}

#[tokio::test]
async fn a_linear_branch_that_rebases_cleanly_is_rebased() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");
    let mut spec = spec(&origin, &head, &trunk);
    spec.update = Update::Either;
    let out = tmp.path().join("out");
    let result = executor().run("t-clean", &spec, &out).await.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    let check = fetched_result(tmp.path(), &origin, &out);
    assert_eq!(git(&check, &["rev-parse", "result~1"]), trunk);
    assert_eq!(
        git(&check, &["rev-list", "--count", "--merges", "result"]),
        "0"
    );
}

#[tokio::test]
async fn a_rebase_that_ran_out_of_time_is_merged_instead() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, trunk) = remote(&origin, "feature.txt", "other.txt");
    let mut spec = spec(&origin, &head, &trunk);
    spec.update = Update::Merge;
    let out = tmp.path().join("out");
    let result = executor().run("t-forced", &spec, &out).await.unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    let check = fetched_result(tmp.path(), &origin, &out);
    assert_merge_of(&check, &head, &trunk);
}

#[tokio::test]
async fn a_merge_that_conflicts_has_the_agent_resolve_it_once() {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    let (head, _) = merged_branch(&origin);
    // The trunk changes `a.ts` again, after the branch's merge.
    let trunk = commit(&origin, "a.ts", "main again\n");

    let mut spec = spec(&origin, &head, &trunk);
    spec.update = Update::Either;
    spec.resolver.api = Some(ApiAccess {
        base_url: "http://127.0.0.1:9".into(),
        token: "job-token".into(),
        on_plan: false,
    });
    let out = tmp.path().join("out");
    let result = with_fake_claude_running(
        tmp.path(),
        "printf 'main again\\npr\\n' > a.ts",
        "Resolved.",
    )
    .run("t-merge-conflict", &spec, &out)
    .await
    .unwrap();
    assert_eq!(result.outcome, JobOutcome::Done, "{result:?}");
    let resolved = result
        .events
        .iter()
        .filter(|e| e.kind == "resolved")
        .count();
    assert_eq!(resolved, 1, "{:?}", result.events);

    let check = fetched_result(tmp.path(), &origin, &out);
    assert_merge_of(&check, &head, &trunk);
    assert_eq!(git(&check, &["show", "result:a.ts"]), "main again\npr");
    let message = git(&check, &["log", "-1", "--format=%B", "result"]);
    assert!(message.contains("Resolved-by: mergeloop"), "{message}");
    assert!(message.contains("Updated-by: mergeloop"), "{message}");
}

/// The Kelos job image (`docker build --target kelos-job -t mergeloop-kelos-job:latest .`).
const KELOS_IMAGE: &str = "mergeloop-kelos-job:latest";
const AGENTS_MD: &str = "KELOS-AGENTS-MD-SENTINEL: the operator's instructions.";
const REPO_AGENTS_MD: &str = "REPO-AGENTS-MD-SENTINEL: a PR's own instructions.";

/// Serves `base` over `git://` on a free port, to containers through Docker Desktop's host name.
/// Runs `git-daemon` itself, not `git daemon`, so that killing it stops the server.
fn git_daemon(base: &Path) -> (std::process::Child, u16) {
    let port = std::net::TcpListener::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let exec_path = git(base, &["--exec-path"]);
    let daemon = Command::new(Path::new(&exec_path).join("git-daemon"))
        .args(["--export-all", "--reuseaddr", "--listen=0.0.0.0"])
        .arg(format!("--port={port}"))
        .arg(format!(
            "--base-path={}",
            base.canonicalize().unwrap().display()
        ))
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    (daemon, port)
}

/// Serves `router` on all interfaces, for containers to reach. Returns its port.
async fn serve_for_containers(router: axum::Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(axum::serve(listener, router).into_future());
    port
}

/// Starts the job as Kelos starts a Task: `/kelos_entrypoint.sh <link>` from the image, as its
/// user, with the Task's agent definition in the environment. The container stays after it
/// ends, for the test to look in.
struct KelosTask {
    name: String,
    env: Vec<(String, String)>,
    plugins: std::path::PathBuf,
}

struct KelosPod(String);

#[async_trait::async_trait]
impl mergepatrol_executor::remote::Launch for KelosTask {
    async fn launch(
        &self,
        _: &str,
        link: &str,
    ) -> anyhow::Result<Box<dyn mergepatrol_executor::remote::Launched>> {
        let mut docker = tokio::process::Command::new("docker");
        docker
            .args(["run", "-d", "--name", &self.name])
            .arg("-v")
            .arg(format!("{}:/kelos/plugin:ro", self.plugins.display()));
        for (k, v) in &self.env {
            docker.arg("-e").arg(format!("{k}={v}"));
        }
        // A config file that says other than MergeLoop does, to show MergeLoop's flags win, and
        // says one thing they don't, to show Codex read it. In a pod the file holds only what the
        // agent definition put there.
        let decoy = "model = \"decoy-model\"\nmodel_provider = \"openai\"\nmodel_reasoning_effort = \"minimal\"\ndeveloper_instructions = \"USER-CONFIG-SENTINEL\"\n";
        docker
            .args(["--entrypoint", "bash", KELOS_IMAGE, "-c"])
            .arg(format!(
                "mkdir -p ~/.codex && printf '{decoy}' > ~/.codex/config.toml && exec /kelos_entrypoint.sh \"$1\""
            ))
            .args(["kelos", link]);
        let out = docker.output().await?;
        anyhow::ensure!(
            out.status.success(),
            "docker run: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(Box::new(KelosPod(self.name.clone())))
    }
}

#[async_trait::async_trait]
impl mergepatrol_executor::remote::Launched for KelosPod {
    async fn ended(&self) -> anyhow::Result<()> {
        let out = tokio::process::Command::new("docker")
            .args(["wait", &self.0])
            .output()
            .await?;
        let code = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        anyhow::ensure!(code == "0", "the pod exited {code}");
        Ok(())
    }
}

/// A Responses API that records each request and has the model give up.
fn fake_responses(seen: std::sync::Arc<parking_lot::Mutex<Vec<String>>>) -> axum::Router {
    axum::Router::new().fallback(move |uri: axum::http::Uri, body: String| {
        let seen = seen.clone();
        async move {
            if !uri.path().ends_with("/responses") {
                return (axum::http::StatusCode::NOT_FOUND, [("content-type", "text/plain")], String::new());
            }
            seen.lock().push(body);
            let event = |e: serde_json::Value| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap());
            let sse = [
                serde_json::json!({ "type": "response.created", "response": { "id": "r" } }),
                serde_json::json!({ "type": "response.output_item.done", "item": {
                    "type": "message", "role": "assistant", "id": "m",
                    "content": [{ "type": "output_text", "text": "MERGEPATROL_GIVE_UP: the fake model gives up" }],
                }}),
                serde_json::json!({ "type": "response.completed", "response": { "id": "r", "usage": {
                    "input_tokens": 1, "input_tokens_details": null, "output_tokens": 1,
                    "output_tokens_details": null, "total_tokens": 2,
                }}}),
            ]
            .map(event)
            .concat();
            (axum::http::StatusCode::OK, [("content-type", "text/event-stream")], sse)
        }
    })
}

/// A conflicting job, run as a Kelos Task from the Kelos image: the entrypoint installs the
/// Task's agent definition, runs the job from its link, and Codex reads the definition. Codex
/// talks to a fake model through MergeLoop's proxy.
/// Needs Docker, the Kelos image (see `KELOS_IMAGE`), and `git daemon`.
/// `cargo test -p mergepatrol --test job -- --ignored kelos`
#[tokio::test]
#[ignore]
async fn the_kelos_image_runs_a_job_with_the_tasks_agent_definition() {
    use std::sync::Arc;

    use mergepatrol_executor::proxy::{Api, ApiProxy, Credential, Upstreams};
    use mergepatrol_executor::remote::{Mailbox, RemoteExecutor};

    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin");
    std::fs::create_dir(&origin).unwrap();
    git(&origin, &["init", "-q", "-b", "main"]);
    commit(&origin, "AGENTS.md", REPO_AGENTS_MD);
    commit(
        &origin,
        "greet.py",
        "def greet(name):\n    return 'Hello ' + name\n",
    );
    git(&origin, &["checkout", "-q", "-b", "pr"]);
    let head = commit(
        &origin,
        "greet.py",
        "def greet(name):\n    return 'Hi ' + name\n",
    );
    git(&origin, &["checkout", "-q", "main"]);
    let trunk = commit(
        &origin,
        "greet.py",
        "def greet(person):\n    return 'Hello ' + person\n",
    );
    let (mut daemon, git_port) = git_daemon(tmp.path());

    let seen = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let model_port = serve_for_containers(fake_responses(seen.clone())).await;
    let proxy = Arc::new(ApiProxy::new(Upstreams {
        openai: format!("http://127.0.0.1:{model_port}"),
        ..Upstreams::default()
    }));
    let proxy_port = serve_for_containers(proxy.clone().router()).await;
    let mailbox = Arc::new(Mailbox::default());
    let mailbox_port = serve_for_containers(mailbox.clone().router()).await;
    let granted = proxy.grant(Provider::OpenAi, Credential::ApiKey("sk-test".into()), 100);

    let mut spec = spec(&origin, &head, &trunk);
    spec.clone_url = format!("git://host.docker.internal:{git_port}/origin");
    spec.resolver.provider = Provider::OpenAi;
    spec.resolver.model = "gpt-6.1-sol".into();
    spec.resolver.api = Some(ApiAccess {
        base_url: Api::of(Provider::OpenAi, "gpt-6.1-sol")
            .base_url(&format!("http://host.docker.internal:{proxy_port}")),
        token: granted.token.clone(),
        on_plan: false,
    });

    let plugins = tmp.path().join("plugins");
    let skill = plugins.join("probe/skills/kelos-probe");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(
        skill.join("SKILL.md"),
        "---\nname: kelos-probe\ndescription: KELOS-SKILL-SENTINEL, a skill from the Task's plugin.\n---\n\nSay hello.\n",
    )
    .unwrap();
    let job_url = format!("http://host.docker.internal:{mailbox_port}");
    let name = "mergeloop-kelos-task-test";
    let _ = Command::new("docker").args(["rm", "-f", name]).output();
    let executor = RemoteExecutor {
        mailbox,
        base_url: job_url.clone(),
        launch: Box::new(KelosTask {
            name: name.into(),
            env: vec![
                ("MERGELOOP_JOB_URL".into(), job_url),
                ("KELOS_AGENTS_MD".into(), AGENTS_MD.into()),
                ("KELOS_PLUGIN_DIR".into(), "/kelos/plugin".into()),
                (
                    "KELOS_MCP_SERVERS".into(),
                    r#"{"mcpServers":{"probe":{"url":"http://127.0.0.1:9/mcp"}}}"#.into(),
                ),
            ],
            plugins,
        }),
        timeout: Duration::from_secs(300),
    };
    let out = tmp.path().join("out");
    let result = executor.run("kelos", &spec, &out).await;
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let logs = Command::new("docker")
        .args(["logs", name])
        .output()
        .unwrap();
    println!("{}", String::from_utf8_lossy(&logs.stderr));
    let codex_home = tmp.path().join("codex-home");
    let copied = Command::new("docker")
        .args(["cp", &format!("{name}:/home/agent/.codex")])
        .arg(&codex_home)
        .output()
        .unwrap();
    Command::new("docker")
        .args(["rm", "-f", name])
        .output()
        .unwrap();
    assert!(copied.status.success(), "{copied:?}");

    // The job ran to its end and uploaded what happened: the fake model gave up.
    let result = result.unwrap();
    println!("{result:#?}");
    let JobOutcome::Failed { reason } = &result.outcome else {
        panic!("{result:?}")
    };
    assert!(reason.contains("the fake model gives up"), "{reason}");

    // The entrypoint installed the agent definition.
    let read = |p: &str| std::fs::read_to_string(codex_home.join(p)).unwrap();
    assert_eq!(read("AGENTS.md"), AGENTS_MD);
    assert!(read("skills/probe:kelos-probe/SKILL.md").contains("KELOS-SKILL-SENTINEL"));
    assert!(
        read("config.toml").contains("[mcp_servers.\"probe\"]\nurl = \"http://127.0.0.1:9/mcp\"")
    );

    // Codex read it and the config file, but not the PR's AGENTS.md, and MergeLoop's settings
    // beat the config file.
    let seen = seen.lock();
    assert!(!seen.is_empty(), "Codex never called the model");
    for body in seen.iter() {
        let request: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(request["model"], "gpt-6.1-sol");
        assert_eq!(request["reasoning"]["effort"], "medium");
        assert!(body.contains("KELOS-AGENTS-MD-SENTINEL"), "{body}");
        assert!(body.contains("KELOS-SKILL-SENTINEL"), "{body}");
        assert!(body.contains("USER-CONFIG-SENTINEL"), "{body}");
        assert!(!body.contains("REPO-AGENTS-MD-SENTINEL"), "{body}");
    }
}

/// The Kelos image refuses a link that is not a job link under `MERGELOOP_JOB_URL`, before any
/// network call: Kelos's generic webhook checks no signature.
/// Needs Docker and the Kelos image (see `KELOS_IMAGE`).
/// `cargo test -p mergepatrol --test job -- --ignored kelos`
#[tokio::test]
#[ignore]
async fn the_kelos_image_refuses_a_link_from_elsewhere() {
    let ours = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let theirs = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    for l in [&ours, &theirs] {
        l.set_nonblocking(true).unwrap();
    }
    let host = |l: &std::net::TcpListener| {
        format!(
            "http://host.docker.internal:{}",
            l.local_addr().unwrap().port()
        )
    };
    let (base, elsewhere) = (host(&ours), host(&theirs));
    let token = "0123456789abcdef".repeat(4);
    let run = |job_url: Option<&str>, link: &str| {
        let mut docker = tokio::process::Command::new("docker");
        docker.args(["run", "--rm"]);
        if let Some(url) = job_url {
            docker.arg("-e").arg(format!("MERGELOOP_JOB_URL={url}"));
        }
        docker.args([KELOS_IMAGE, link]);
        docker.kill_on_drop(true);
        docker.output()
    };
    let called = |l: &std::net::TcpListener| match l.accept() {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => false,
        Err(e) => panic!("{e}"),
    };

    let port = ours.local_addr().unwrap().port();
    for (job_url, link) in [
        (Some(base.as_str()), format!("{elsewhere}/jobs/{token}")),
        (Some(base.as_str()), format!("{base}0/jobs/{token}")),
        (
            Some(base.as_str()),
            format!(
                "http://host.docker.internal:{port}@{}/jobs/{token}",
                &elsewhere[7..]
            ),
        ),
        (
            Some(base.as_str()),
            format!("{base}/jobs/{token}/../../api"),
        ),
        (Some(base.as_str()), format!("{base}/jobs/{token}?x=1")),
        (Some(base.as_str()), format!("{base}/jobs/{token}\n")),
        (Some(base.as_str()), format!("{base}/jobs/{token}/")),
        (Some(base.as_str()), format!("{base}/jobs/{token}#x")),
        (Some(base.as_str()), format!("{base}/jobs/%2e%2e")),
        (Some(base.as_str()), format!("{base}/jobs/..")),
        (Some(base.as_str()), format!("{base}/jobs/")),
        (Some(base.as_str()), format!("{base}/other/{token}")),
        (Some(base.as_str()), String::new()),
        (Some(""), format!("{base}/jobs/{token}")),
        (None, format!("{base}/jobs/{token}")),
    ] {
        // A link let through would hang on `ours`, which never answers.
        let out = tokio::time::timeout(Duration::from_secs(30), run(job_url, &link))
            .await
            .unwrap_or_else(|_| panic!("{link:?} was not refused"))
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{link:?}: {stderr}");
        assert!(stderr.contains("kelos_entrypoint:"), "{link:?}: {stderr}");
        assert!(!called(&ours) && !called(&theirs), "{link:?} made a call");
    }

    // The control: a job link under MERGELOOP_JOB_URL, with trailing slashes on it, is fetched.
    let job = tokio::spawn(run(
        Some(&format!("{base}//")),
        &format!("{base}/jobs/{token}"),
    ));
    let mut fetched = false;
    for _ in 0..100 {
        if called(&ours) {
            fetched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    job.abort();
    assert!(fetched, "the job link was not fetched");
    assert!(!called(&theirs));
}

/// The Kelos image's job stops on the pod's SIGTERM, as it waits for its spec.
/// Needs Docker and the Kelos image (see `KELOS_IMAGE`).
/// `cargo test -p mergepatrol --test job -- --ignored kelos`
#[test]
#[ignore]
fn the_kelos_image_stops_on_sigterm() {
    // Takes the connection and never answers.
    let silent = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let base = format!(
        "http://host.docker.internal:{}",
        silent.local_addr().unwrap().port()
    );
    let name = "mergeloop-kelos-sigterm-test";
    let _ = Command::new("docker").args(["rm", "-f", name]).output();
    let started = Command::new("docker")
        .args(["run", "-d", "--name", name, "-e"])
        .arg(format!("MERGELOOP_JOB_URL={base}"))
        .args([KELOS_IMAGE, &format!("{base}/jobs/token")])
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    // Bounded, so a job that never connects fails the test rather than hanging it.
    silent.set_nonblocking(true).unwrap();
    let mut held = None;
    for _ in 0..150 {
        match silent.accept() {
            Ok(conn) => {
                held = Some(conn);
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(e) => panic!("{e}"),
        }
    }
    if held.is_none() {
        Command::new("docker")
            .args(["rm", "-f", name])
            .output()
            .unwrap();
        panic!("the job never asked for its spec");
    }

    let stopping = std::time::Instant::now();
    Command::new("docker")
        .args(["stop", "-t", "20", name])
        .output()
        .unwrap();
    let took = stopping.elapsed();
    let code = Command::new("docker")
        .args(["inspect", "-f", "{{.State.ExitCode}}", name])
        .output()
        .unwrap();
    Command::new("docker")
        .args(["rm", "-f", name])
        .output()
        .unwrap();
    // SIGTERM's own exit, well before Docker gives up and sends SIGKILL (137).
    assert_eq!(String::from_utf8_lossy(&code.stdout).trim(), "143");
    assert!(took < Duration::from_secs(10), "{took:?}");
}

/// The Kelos image runs as UID 61100, with the Codex it pins, and the folders a job writes to are
/// its own. Needs Docker and the Kelos image (see `KELOS_IMAGE`).
/// `cargo test -p mergepatrol --test job -- --ignored kelos`
#[test]
#[ignore]
fn the_kelos_image_runs_as_kelos_agent_user_and_can_write_its_folders() {
    let out = Command::new("docker")
        .args(["run", "--rm", "--entrypoint", "bash", KELOS_IMAGE, "-c"])
        .arg(
            "set -e; id -u; codex --version; \
             for d in \"$HOME\" \"$HOME/.codex\" \"$CARGO_HOME\" \"$GOPATH\" \"$(go env GOCACHE)\" \"${TMPDIR:-/tmp}/mergepatrol-out\"; do \
               mkdir -p \"$d\" && touch \"$d/written\" && echo \"$d\"; done",
        )
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "61100",
            "codex-cli 0.171.0",
            "/home/agent",
            "/home/agent/.codex",
            "/home/agent/.cargo",
            "/home/agent/go",
            "/home/agent/.cache/go-build",
            "/tmp/mergepatrol-out",
        ]
    );
}
