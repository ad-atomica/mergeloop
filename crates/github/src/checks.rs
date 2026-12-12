use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, bail};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use mergepatrol_core::{CheckFailure, RepoName};

use crate::{Installation, ref_path};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckState {
    Pending,
    Passed,
    Failed,
}

/// A GitHub Actions job that failed, as one of its attempts ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedJob {
    pub name: String,
    /// The failed attempt's page, with its log.
    pub url: String,
    pub cause: JobFailure,
}

/// What ended a failed job, as GitHub Actions concluded the job and its steps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobFailure {
    /// This step of the job's own failed: a test or build failure.
    Step(String),
    /// No step failed, and the job ended with this conclusion: the runner or GitHub Actions
    /// ended it, as a lost runner or a timeout does.
    Infrastructure(String),
}

impl FailedJob {
    /// `job` as the jobs API lists it, if it failed or timed out.
    fn of(job: &Value) -> Option<Self> {
        let conclusion = job["conclusion"].as_str()?;
        if !matches!(conclusion, "failure" | "timed_out") {
            return None;
        }
        let steps = job["steps"].as_array().map_or(&[][..], Vec::as_slice);
        let step = steps.iter().find(|s| s["conclusion"] == "failure");
        let cause = match step.and_then(|s| s["name"].as_str()) {
            Some(step) => JobFailure::Step(step.into()),
            None => JobFailure::Infrastructure(conclusion.into()),
        };
        Some(Self {
            name: job["name"].as_str()?.into(),
            url: job["html_url"].as_str()?.into(),
            cause,
        })
    }
}

impl std::fmt::Display for JobFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Step(step) => write!(f, "a test failure, in its step `{step}`"),
            Self::Infrastructure(conclusion) => write!(
                f,
                "an infrastructure failure: no step failed, and the job ended `{conclusion}`"
            ),
        }
    }
}

/// GitHub will not run a workflow run's failed jobs again, and says why: sending the request
/// again would not change that.
#[derive(Debug)]
pub struct RerunRefused(pub String);

impl std::fmt::Display for RerunRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub refused to run the failed jobs again: {}", self.0)
    }
}

impl std::error::Error for RerunRefused {}

/// The checks on one commit, by name. Check runs and commit statuses both count.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Checks {
    pub by_name: BTreeMap<String, Vec<CheckState>>,
    /// The checks that passed without running: skipped, or neutral.
    #[serde(default)]
    pub skipped: BTreeSet<String>,
    /// Whether a workflow run on the commit has yet to finish: queued behind its `concurrency`
    /// group, waiting for an approval, or running. Its jobs may not have check runs yet. `None`
    /// when no GitHub Actions check run is on the commit, so the workflow runs were not read:
    /// `Installation::workflows_running` reads them.
    #[serde(default)]
    pub workflows_running: Option<bool>,
    /// The failed checks that GitHub Actions can run again, each with its workflow run, which is
    /// on its first attempt. What failed again on a later attempt, or is no Actions job, stays
    /// failed.
    #[serde(default)]
    pub reruns: BTreeMap<String, u64>,
}

impl Checks {
    /// The verdict for `required`, with the checks that failed, or else those still pending. With
    /// no required checks, every check on the commit counts.
    pub fn verdict(&self, required: &[String]) -> (CheckState, Vec<String>) {
        let named = |state: CheckState| -> Vec<String> {
            if required.is_empty() {
                self.by_name
                    .iter()
                    .filter(|(_, reports)| reports.contains(&state))
                    .map(|(name, _)| name.clone())
                    .collect()
            } else {
                required
                    .iter()
                    .filter(|name| match self.by_name.get(*name) {
                        Some(reports) => reports.contains(&state),
                        None => state == CheckState::Pending,
                    })
                    .cloned()
                    .collect()
            }
        };
        let (failed, pending) = (named(CheckState::Failed), named(CheckState::Pending));
        if !failed.is_empty() {
            (CheckState::Failed, failed)
        } else if !pending.is_empty() {
            (CheckState::Pending, pending)
        } else {
            (CheckState::Passed, vec![])
        }
    }

    /// Whether any reported check in `required` is pending, counting all names when empty.
    pub fn has_pending(&self, required: &[String]) -> bool {
        self.by_name.iter().any(|(name, reports)| {
            reports.contains(&CheckState::Pending)
                && (required.is_empty() || required.contains(name))
        })
    }

    /// The `required` checks that never reported on the commit, once no check that did is still
    /// running: CI is done, and does not run them, as when a PR renames one. Empty while any
    /// check runs, as a job that waits for another creates its check only when it starts, and
    /// while a workflow run is known to have yet to finish, as one queued creates no check runs
    /// yet. Empty too while no check has reported at all: CI may not have started, as in an
    /// outage.
    pub fn unreported(&self, required: &[String]) -> Vec<String> {
        if self.by_name.is_empty() || self.workflows_running == Some(true) || self.has_pending(&[])
        {
            return Vec::new();
        }
        required
            .iter()
            .filter(|n| !self.by_name.contains_key(*n))
            .cloned()
            .collect()
    }
}

/// What a branch's rules ask of a merge into it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchRules {
    /// The status checks that must pass.
    pub checks: Vec<String>,
    /// The PR must also be up to date with the branch: GitHub merges only a PR that has every
    /// commit of the branch.
    pub strict: bool,
    /// Of `squash`, `rebase` and `merge`, those the rulesets allow.
    pub merge_methods: Vec<String>,
}

/// The merge methods, in the order to fall back on when the repo's default is not allowed.
const MERGE_METHODS: [&str; 3] = ["squash", "rebase", "merge"];

impl Default for BranchRules {
    fn default() -> Self {
        Self {
            checks: Vec::new(),
            strict: false,
            merge_methods: MERGE_METHODS.map(String::from).to_vec(),
        }
    }
}

impl BranchRules {
    /// The method to merge with: `default` if the rules allow it, or else the first they allow.
    pub fn merge_method(&self, default: &str) -> String {
        let allowed = |m: &str| self.merge_methods.iter().any(|a| a == m);
        if allowed(default) {
            return default.to_owned();
        }
        MERGE_METHODS
            .into_iter()
            .find(|m| allowed(m))
            .unwrap_or(default)
            .to_owned()
    }
}

impl Installation {
    /// What the branch's rulesets and classic protection ask of a merge into it.
    pub async fn branch_rules(&self, repo: &RepoName, branch: &str) -> Result<BranchRules> {
        let mut rules = BranchRules::default();
        let res = self
            .request(
                Method::GET,
                &format!("/repos/{repo}/rules/branches/{}", ref_path(branch)),
                None,
            )
            .await?;
        let active = match res.status {
            s if s.is_success() => res.body.as_array().cloned().unwrap_or_default(),
            // GitHub Free has no rulesets on a private repo, and answers 403 for them.
            StatusCode::NOT_FOUND | StatusCode::FORBIDDEN => Vec::new(),
            s => bail!("rules of {branch}: {s} {}", res.body),
        };
        for rule in &active {
            let params = &rule["parameters"];
            match rule["type"].as_str() {
                Some("required_status_checks") => {
                    rules.strict |= params["strict_required_status_checks_policy"] == true;
                    for check in params["required_status_checks"]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        if let Some(c) = check["context"].as_str() {
                            rules.checks.push(c.to_owned());
                        }
                    }
                }
                Some("pull_request") => {
                    if let Some(allowed) = params["allowed_merge_methods"].as_array() {
                        rules
                            .merge_methods
                            .retain(|m| allowed.iter().any(|a| a == m.as_str()));
                    }
                }
                Some("required_linear_history") => rules.merge_methods.retain(|m| m != "merge"),
                _ => {}
            }
        }
        // Classic protection needs the "administration: read" permission. Without it, rulesets are
        // all we see, and the trunk counts as strict: a batch would be rejected on a strict one.
        let res = self
            .request(
                Method::GET,
                &format!(
                    "/repos/{repo}/branches/{}/protection/required_status_checks",
                    ref_path(branch)
                ),
                None,
            )
            .await?;
        match res.status {
            s if s.is_success() => {
                rules.strict |= res.body["strict"] == true;
                for c in res.body["contexts"].as_array().into_iter().flatten() {
                    if let Some(c) = c.as_str() {
                        rules.checks.push(c.to_owned());
                    }
                }
            }
            // The branch has no classic protection, or none for status checks.
            StatusCode::NOT_FOUND => {}
            StatusCode::FORBIDDEN => rules.strict = true,
            s => bail!("required status checks of {branch}: {s} {}", res.body),
        }
        rules.checks.sort();
        rules.checks.dedup();
        Ok(rules)
    }

    pub async fn checks(&self, repo: &RepoName, sha: &str) -> Result<Checks> {
        let mut checks = Checks::default();

        let (runs, workflow_runs) = self.check_runs(repo, sha).await?;
        checks.workflows_running = workflow_runs.as_ref().map(|w| w.iter().any(unfinished));
        let workflow_runs = workflow_runs.unwrap_or_default();
        for run in latest_by_name(&runs, &workflow_runs) {
            let workflow_run = workflow_run_of(run, &workflow_runs);
            // Whether a run of this check's workflow on the commit has yet to finish: it may
            // run the job again, and a job run again shows its first attempt's failure until it
            // starts; or it replaced this run, which it cancelled, and has yet to create its own
            // check of this name.
            let workflow_running = workflow_run.is_some_and(|own| {
                workflow_runs
                    .iter()
                    .any(|w| w["workflow_id"] == own["workflow_id"] && unfinished(w))
            });
            let state = match (run["status"].as_str(), run["conclusion"].as_str()) {
                (Some("completed"), Some("success" | "neutral" | "skipped")) => CheckState::Passed,
                (Some("completed"), _) if workflow_running => CheckState::Pending,
                (Some("completed"), _) => CheckState::Failed,
                _ => CheckState::Pending,
            };
            if let Some(name) = run["name"].as_str() {
                checks
                    .by_name
                    .entry(name.to_owned())
                    .or_default()
                    .push(state);
                let first = workflow_run.filter(|w| w["run_attempt"] == 1);
                if let (CheckState::Failed, Some(id)) =
                    (state, first.and_then(|w| w["id"].as_u64()))
                {
                    checks.reruns.insert(name.to_owned(), id);
                }
                if matches!(run["conclusion"].as_str(), Some("neutral" | "skipped")) {
                    checks.skipped.insert(name.to_owned());
                }
            }
        }

        let statuses = self
            .all_pages(&format!("/repos/{repo}/commits/{sha}/status?"), "statuses")
            .await?;
        for s in &statuses {
            let state = match s["state"].as_str() {
                Some("success") => CheckState::Passed,
                Some("failure" | "error") => CheckState::Failed,
                _ => CheckState::Pending,
            };
            if let Some(name) = s["context"].as_str() {
                checks
                    .by_name
                    .entry(name.to_owned())
                    .or_default()
                    .push(state);
            }
        }

        Ok(checks)
    }
}

impl Installation {
    /// The check runs on `sha`, the latest of each name in each check suite. And the workflow
    /// runs on `sha`, read only when a GitHub Actions check run is on it.
    async fn check_runs(
        &self,
        repo: &RepoName,
        sha: &str,
    ) -> Result<(Vec<Value>, Option<Vec<Value>>)> {
        let runs = self
            .all_pages(
                &format!("/repos/{repo}/commits/{sha}/check-runs?filter=latest"),
                "check_runs",
            )
            .await?;
        if !runs.iter().any(|r| r["app"]["slug"] == "github-actions") {
            return Ok((runs, None));
        }
        let workflow_runs = self
            .all_pages(
                &format!("/repos/{repo}/actions/runs?head_sha={sha}"),
                "workflow_runs",
            )
            .await?;
        Ok((runs, Some(workflow_runs)))
    }

    /// Runs the failed jobs of the workflow run `run_id` again. GitHub needs the App's
    /// `actions: write` permission for it. A [`RerunRefused`] when GitHub will not run them
    /// again: 403, no permission or a run that cannot be run again; 404, the run gone; 409 and
    /// 422, a run still going or too old. Any other failure may pass when sent again.
    pub async fn rerun_failed_jobs(&self, repo: &RepoName, run_id: u64) -> Result<()> {
        let path = format!("/repos/{repo}/actions/runs/{run_id}/rerun-failed-jobs");
        let res = self.request(Method::POST, &path, None).await?;
        match res.status {
            s if s.is_success() => Ok(()),
            StatusCode::FORBIDDEN => {
                Err(RerunRefused(self.why_actions_refused(&res.body).await).into())
            }
            s @ (StatusCode::NOT_FOUND
            | StatusCode::CONFLICT
            | StatusCode::UNPROCESSABLE_ENTITY) => {
                Err(RerunRefused(format!("{s} {}", res.body)).into())
            }
            s => bail!("POST {path}: {s} {}", res.body),
        }
    }

    /// The jobs of the workflow run `run_id` named in `names` that failed on its latest attempt,
    /// each with its page and why GitHub Actions ended it.
    pub async fn failed_jobs(
        &self,
        repo: &RepoName,
        run_id: u64,
        names: &[String],
    ) -> Result<Vec<FailedJob>> {
        let path = format!("/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest");
        let jobs = self.all_pages(&path, "jobs").await?;
        Ok(jobs
            .iter()
            .filter(|job| names.iter().any(|n| job["name"] == n.as_str()))
            .filter_map(FailedJob::of)
            .collect())
    }

    /// Why GitHub refused an Actions write, from what the App requests and what this
    /// installation accepted: only a request the installation has yet to accept is the account
    /// owner's to accept. Without `actions: write` no rerun can pass, whatever else GitHub said;
    /// with it, or when the permissions cannot be read, GitHub's own answer says why.
    async fn why_actions_refused(&self, refusal: &Value) -> String {
        let permission = |path: String| async move {
            let read = self.get_as_app(&path).await;
            read.map(|v| v["permissions"]["actions"] == "write")
        };
        match permission("/app".into()).await {
            Ok(false) => return "the GitHub App does not request the `actions: write` permission; the App's owner adds it to the App's permissions on GitHub".into(),
            Ok(true) => {}
            Err(e) => return format!("{refusal} (reading the App's permissions failed: {e:#})"),
        }
        match permission(format!("/app/installations/{}", self.id)).await {
            Ok(false) => "the GitHub App's request for the `actions: write` permission is pending; the account's owner accepts it on GitHub".into(),
            Ok(true) => format!("{refusal}"),
            Err(e) => format!("{refusal} (reading the installation's permissions failed: {e:#})"),
        }
    }

    /// Whether a workflow run on `sha` has yet to finish: queued, waiting for an approval, or
    /// running. For a commit whose checks did not lead to read its workflow runs.
    pub async fn workflows_running(&self, repo: &RepoName, sha: &str) -> Result<bool> {
        let workflow_runs = self
            .all_pages(
                &format!("/repos/{repo}/actions/runs?head_sha={sha}"),
                "workflow_runs",
            )
            .await?;
        Ok(workflow_runs.iter().any(unfinished))
    }

    /// Every check run and workflow run on `sha`, older attempts included.
    pub async fn check_listing(&self, repo: &RepoName, sha: &str) -> Result<CheckListing> {
        let check_runs = self
            .all_pages(
                &format!("/repos/{repo}/commits/{sha}/check-runs?filter=all"),
                "check_runs",
            )
            .await?;
        let workflow_runs = self
            .all_pages(
                &format!("/repos/{repo}/actions/runs?head_sha={sha}"),
                "workflow_runs",
            )
            .await?;
        let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
        Ok(CheckListing {
            check_runs: check_runs
                .iter()
                .map(|r| ListedCheckRun {
                    id: r["id"].as_u64().unwrap_or_default(),
                    name: text(&r["name"]),
                    status: text(&r["status"]),
                    conclusion: r["conclusion"].as_str().map(str::to_owned),
                    suite: r["check_suite"]["id"].as_u64(),
                    completed_at: r["completed_at"].as_str().map(str::to_owned),
                })
                .collect(),
            workflow_runs: workflow_runs
                .iter()
                .map(|w| ListedWorkflowRun {
                    id: w["id"].as_u64().unwrap_or_default(),
                    workflow_id: w["workflow_id"].as_u64().unwrap_or_default(),
                    event: text(&w["event"]),
                    status: text(&w["status"]),
                    conclusion: w["conclusion"].as_str().map(str::to_owned),
                    created_at: text(&w["created_at"]),
                    suite: w["check_suite_id"].as_u64(),
                    run_started_at: w["run_started_at"].as_str().map(str::to_owned),
                })
                .collect(),
        })
    }
}

/// Every check run and workflow run on one commit, as GitHub lists them: what a check-related
/// ejection is kept with, to tell a race with a run GitHub had not listed yet from a real failure.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CheckListing {
    pub check_runs: Vec<ListedCheckRun>,
    pub workflow_runs: Vec<ListedWorkflowRun>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListedCheckRun {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub suite: Option<u64>,
    /// When it finished, as GitHub's UTC timestamp.
    pub completed_at: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListedWorkflowRun {
    pub id: u64,
    pub workflow_id: u64,
    /// What started it: `pull_request`, `push` and so on.
    pub event: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub created_at: String,
    pub suite: Option<u64>,
    /// When this attempt started, as GitHub's UTC timestamp: a rerun starts later than the check
    /// runs of the attempt before it.
    pub run_started_at: Option<String>,
}

impl CheckListing {
    /// Whether a run on the commit that has yet to finish can still report one of the checks
    /// `names`, or any check when `names` is empty: a check run of one not completed, or an
    /// unfinished workflow run of a workflow whose check runs report one, as a second run of a
    /// workflow replaces the first's results. A run of another workflow cannot.
    pub fn rerunning(&self, names: &[String]) -> bool {
        let named = |r: &&ListedCheckRun| names.is_empty() || names.contains(&r.name);
        // A later run of a workflow replaces an earlier one, whose check runs no longer count.
        let newest = |w: &ListedWorkflowRun| {
            self.workflow_runs
                .iter()
                .all(|o| o.workflow_id != w.workflow_id || o.id <= w.id)
        };
        let replaced = |suite: Option<u64>| {
            suite.is_some()
                && self
                    .workflow_runs
                    .iter()
                    .any(|w| w.suite == suite && !newest(w))
        };
        let counted: Vec<&ListedCheckRun> = self
            .check_runs
            .iter()
            .filter(named)
            .filter(|r| !replaced(r.suite))
            .collect();
        if counted.iter().any(|r| r.status != "completed") {
            return true;
        }
        let reporting: Vec<u64> = self
            .workflow_runs
            .iter()
            .filter(|w| {
                w.suite.is_some()
                    && self
                        .check_runs
                        .iter()
                        .filter(named)
                        .any(|r| r.suite == w.suite)
            })
            .map(|w| w.workflow_id)
            .collect();
        self.workflow_runs.iter().any(|w| {
            // A run still going whose jobs reported every judged check during this attempt is a
            // sibling job at work. A check with only a result from before the attempt began, or a
            // run that has not started again, is a rerun. The timestamps are one UTC format, so they order as text.
            let sibling = w.status == "in_progress"
                && w.suite.is_some()
                && counted.iter().any(|r| r.suite == w.suite)
                && self
                    .check_runs
                    .iter()
                    .filter(named)
                    .filter(|r| {
                        self.workflow_runs
                            .iter()
                            .any(|o| o.workflow_id == w.workflow_id && o.suite == r.suite)
                    })
                    .all(|r| {
                        // Each check the workflow reports has a result from this attempt,
                        // whichever suite's run listed an earlier one.
                        self.check_runs.iter().any(|o| {
                            o.suite == w.suite
                                && o.name == r.name
                                && match (&o.completed_at, &w.run_started_at) {
                                    (Some(done), Some(began)) => done >= began,
                                    _ => true,
                                }
                        })
                    });
            unfinished_status(&w.status)
                && newest(w)
                && !sibling
                && (names.is_empty() || reporting.contains(&w.workflow_id))
        })
    }

    /// Whether GitHub started a workflow run on the commit for a pull request event, as it does
    /// when a PR's head moves.
    pub fn pull_request_run(&self) -> bool {
        self.workflow_runs
            .iter()
            .any(|w| matches!(w.event.as_str(), "pull_request" | "pull_request_target"))
    }
}

impl std::fmt::Display for CheckListing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ended = |status: &str, conclusion: &Option<String>| match conclusion {
            Some(c) => format!("{status} {c}"),
            None => status.to_owned(),
        };
        write!(f, "check runs:")?;
        for r in &self.check_runs {
            let suite = r.suite.map(|s| s.to_string()).unwrap_or_default();
            let state = ended(&r.status, &r.conclusion);
            write!(f, " {} ({}, suite {suite}) {state};", r.name, r.id)?;
        }
        write!(f, " workflow runs:")?;
        for w in &self.workflow_runs {
            let suite = w.suite.map(|s| s.to_string()).unwrap_or_default();
            let state = ended(&w.status, &w.conclusion);
            write!(
                f,
                " {} (workflow {}, {}, suite {suite}, created {}) {state};",
                w.id, w.workflow_id, w.event, w.created_at
            )?;
        }
        Ok(())
    }
}

/// Whether a workflow run has yet to finish: queued, waiting for an approval or its
/// environment, or running.
fn unfinished(workflow_run: &Value) -> bool {
    workflow_run["status"]
        .as_str()
        .is_some_and(unfinished_status)
}

fn unfinished_status(status: &str) -> bool {
    matches!(
        status,
        "queued" | "pending" | "waiting" | "requested" | "in_progress"
    )
}

/// The workflow run whose check suite `run` is in.
fn workflow_run_of<'a>(run: &Value, workflow_runs: &'a [Value]) -> Option<&'a Value> {
    workflow_runs
        .iter()
        .find(|w| !w["check_suite_id"].is_null() && w["check_suite_id"] == run["check_suite"]["id"])
}

/// The check run that decides each name, as GitHub's required status checks read them. Of the
/// runs of one workflow, the latest run that reports the name decides it: a later run that does
/// not report it, as when it skips the job and a skipped job reports under its `name:`
/// expression's text, leaves the earlier run's check standing. Across workflows and apps, the
/// check that finished last decides, one still running being newer than any that finished.
fn latest_by_name<'a>(runs: &'a [Value], workflow_runs: &[Value]) -> Vec<&'a Value> {
    let workflow = |r: &Value| {
        workflow_run_of(r, workflow_runs)
            .and_then(|w| Some((w["workflow_id"].as_u64()?, w["id"].as_u64()?)))
    };
    let mut by_name: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for run in runs {
        if let Some(name) = run["name"].as_str() {
            by_name.entry(name).or_default().push(run);
        }
    }
    by_name
        .into_values()
        .filter_map(|candidates| {
            let mut newest_run: BTreeMap<u64, u64> = BTreeMap::new();
            for (id, run_id) in candidates.iter().filter_map(|r| workflow(r)) {
                let newest = newest_run.entry(id).or_insert(run_id);
                *newest = (*newest).max(run_id);
            }
            let age = |r: &Value| {
                let done = r["completed_at"].as_str();
                (
                    done.is_none(),
                    done.unwrap_or_default().to_owned(),
                    r["id"].as_u64(),
                )
            };
            candidates
                .into_iter()
                .filter(|r| workflow(r).is_none_or(|(id, run_id)| newest_run[&id] == run_id))
                .max_by_key(|r| age(r))
        })
        .collect()
}

/// The most a page of a list holds.
const PER_PAGE: usize = 100;

impl Installation {
    /// Every item of the list under `key`, page by page. `path` has its query started.
    async fn all_pages(&self, path: &str, key: &str) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        for page in 1.. {
            let sep = if path.ends_with('?') { "" } else { "&" };
            let res: Value = self
                .rest(
                    Method::GET,
                    &format!("{path}{sep}per_page={PER_PAGE}&page={page}"),
                    None,
                )
                .await?;
            let items = res[key].as_array().cloned().unwrap_or_default();
            let last = items.len() < PER_PAGE;
            all.extend(items);
            let total = res["total_count"].as_u64().unwrap_or(0) as usize;
            if last || all.len() >= total {
                break;
            }
        }
        Ok(all)
    }
}

/// How much of a failed job's log the fix agent gets: its end, where the error is.
const LOG_TAIL_BYTES: usize = 32 * 1024;
const ANNOTATIONS: usize = 50;
/// How many failed jobs beside the required ones the fix agent gets the logs of.
const UPSTREAM_JOBS: usize = 5;

impl Installation {
    /// What GitHub shows of why the checks `names` failed on `sha`.
    pub async fn check_failures(
        &self,
        repo: &RepoName,
        sha: &str,
        names: &[String],
    ) -> Result<Vec<CheckFailure>> {
        let mut found: BTreeMap<String, String> = BTreeMap::new();
        let (runs, workflow_runs) = self.check_runs(repo, sha).await?;
        let latest = latest_by_name(&runs, workflow_runs.as_deref().unwrap_or_default());
        for run in latest.iter().copied() {
            let Some(name) = run["name"]
                .as_str()
                .filter(|n| names.iter().any(|m| m == n))
            else {
                continue;
            };
            found.insert(name.to_owned(), self.check_run_details(repo, run).await?);
        }
        // A required check is often a gate job that only reports that the jobs it needs failed.
        // Those jobs ran in the same workflow run, which is one check suite.
        let suites: Vec<&Value> = latest
            .iter()
            .filter(|r| {
                r["app"]["slug"] == "github-actions"
                    && failed(r)
                    && r["name"].as_str().is_some_and(|n| found.contains_key(n))
            })
            .map(|r| &r["check_suite"]["id"])
            .filter(|id| !id.is_null())
            .collect();
        let mut upstream = Vec::new();
        for run in runs
            .iter()
            .filter(|r| {
                failed(r)
                    && suites.contains(&&r["check_suite"]["id"])
                    && r["name"]
                        .as_str()
                        .is_some_and(|n| !names.iter().any(|m| m == n))
            })
            .take(UPSTREAM_JOBS)
        {
            upstream.push(CheckFailure {
                name: run["name"].as_str().unwrap_or_default().to_owned(),
                details: self.check_run_details(repo, run).await?,
            });
        }
        let statuses = self
            .all_pages(&format!("/repos/{repo}/commits/{sha}/status?"), "statuses")
            .await?;
        for s in &statuses {
            let Some(name) = s["context"]
                .as_str()
                .filter(|n| names.iter().any(|m| m == n))
            else {
                continue;
            };
            let mut details = format!("Commit status: {}", s["state"].as_str().unwrap_or("?"));
            for (label, field) in [("Description", "description"), ("Details", "target_url")] {
                if let Some(v) = s[field].as_str().filter(|v| !v.is_empty()) {
                    details.push_str(&format!("\n{label}: {v}"));
                }
            }
            found.entry(name.to_owned()).or_insert(details);
        }
        Ok(names
            .iter()
            .map(|name| CheckFailure {
                name: name.clone(),
                details: found
                    .remove(name)
                    .unwrap_or_else(|| "GitHub shows nothing about this check.".into()),
            })
            .chain(upstream)
            .collect())
    }

    /// A check run's conclusion, output and annotations, and for a GitHub Actions job, the
    /// end of its log.
    async fn check_run_details(&self, repo: &RepoName, run: &Value) -> Result<String> {
        let mut details = format!(
            "Check run: {}",
            run["conclusion"].as_str().unwrap_or("failed")
        );
        let output = &run["output"];
        for field in ["title", "summary", "text"] {
            if let Some(v) = output[field].as_str().filter(|v| !v.trim().is_empty()) {
                details.push_str(&format!("\n\n{}", v.trim()));
            }
        }
        let id = run["id"].as_u64().unwrap_or_default();
        if output["annotations_count"].as_u64().unwrap_or(0) > 0 {
            let annotations: Value = self
                .rest(
                    Method::GET,
                    &format!("/repos/{repo}/check-runs/{id}/annotations?per_page={ANNOTATIONS}"),
                    None,
                )
                .await?;
            let lines: Vec<String> = annotations
                .as_array()
                .into_iter()
                .flatten()
                .map(|a| {
                    format!(
                        "- {}:{} [{}] {}",
                        a["path"].as_str().unwrap_or("?"),
                        a["start_line"].as_u64().unwrap_or(0),
                        a["annotation_level"].as_str().unwrap_or("?"),
                        a["message"].as_str().unwrap_or("").trim()
                    )
                })
                .collect();
            if !lines.is_empty() {
                details.push_str(&format!("\n\nAnnotations:\n{}", lines.join("\n")));
            }
        }
        // A GitHub Actions check run is a workflow job, with the same ID. Its log needs the
        // App's `actions: read` permission, which an App created before it lacks.
        if run["app"]["slug"] == "github-actions" {
            let res = self
                .request(
                    Method::GET,
                    &format!("/repos/{repo}/actions/jobs/{id}/logs"),
                    None,
                )
                .await?;
            match (res.status, res.body) {
                (s, Value::String(log)) if s.is_success() => {
                    details.push_str(&format!(
                        "\n\nThe end of the log:\n```\n{}\n```",
                        log_tail(&log)
                    ));
                }
                (StatusCode::FORBIDDEN, _) => details
                    .push_str("\n\n(No log: the GitHub App lacks the `actions: read` permission.)"),
                _ => {}
            }
        }
        if let Some(url) = run["details_url"].as_str() {
            details.push_str(&format!("\n\nDetails: {url}"));
        }
        Ok(details)
    }
}

fn failed(run: &Value) -> bool {
    matches!(run["conclusion"].as_str(), Some("failure" | "timed_out"))
}

/// The last `LOG_TAIL_BYTES` of a job log up to its last error, from a line start, without the
/// timestamp that GitHub Actions puts before each line. Post-job steps after the error can log
/// more than the whole tail.
fn log_tail(log: &str) -> String {
    let end = log.rfind("##[error]").map_or(log.len(), |i| {
        log[i..].find('\n').map_or(log.len(), |j| i + j)
    });
    let log = &log[..end];
    let mut start = log.len().saturating_sub(LOG_TAIL_BYTES);
    while !log.is_char_boundary(start) {
        start += 1;
    }
    let tail = &log[start..];
    let tail = match (start, tail.find('\n')) {
        (0, _) | (_, None) => tail,
        (_, Some(i)) => &tail[i + 1..],
    };
    tail.lines()
        .map(|l| match l.split_once(' ') {
            Some((stamp, rest))
                if stamp.len() >= 20 && stamp.ends_with('Z') && stamp.as_bytes()[4] == b'-' =>
            {
                rest
            }
            _ => l,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checks(list: &[(&str, CheckState)]) -> Checks {
        Checks {
            by_name: list
                .iter()
                .map(|(n, s)| ((*n).to_owned(), vec![*s]))
                .collect(),
            skipped: Default::default(),
            workflows_running: None,
            reruns: Default::default(),
        }
    }

    #[test]
    fn missing_required_check_is_pending() {
        let c = checks(&[("lint", CheckState::Passed)]);
        assert_eq!(c.verdict(&["test".into()]).0, CheckState::Pending);
    }

    #[test]
    fn a_passed_commit_missing_a_required_check_waits_for_it_by_name() {
        // Every reported check passed, but the required `check` never reported: the verdict
        // still waits, naming the missing check, so the hold can name it too.
        let c = checks(&[("lint", CheckState::Passed)]);
        let required = ["check".into()];
        assert_eq!(
            c.verdict(&required),
            (CheckState::Pending, vec!["check".to_owned()])
        );
        assert_eq!(c.unreported(&required), ["check"]);
    }

    #[test]
    fn a_required_check_is_unreported_only_once_every_reported_check_is_done() {
        let required = ["test".into(), "sift".into()];
        let running = checks(&[("test", CheckState::Passed), ("build", CheckState::Pending)]);
        assert!(running.unreported(&required).is_empty());
        let done = checks(&[("test", CheckState::Passed), ("build", CheckState::Failed)]);
        assert_eq!(done.unreported(&required), ["sift"]);
        assert!(done.unreported(&[]).is_empty());
    }

    #[tokio::test]
    async fn a_workflow_run_queued_behind_its_concurrency_group_keeps_its_checks_unreported() {
        // `lint` finished; the workflow that runs `sift` waits in its concurrency group, so it
        // has no check run yet.
        let runs = r#"{"total_count":1,"check_runs":[
            {"name":"lint","status":"completed","conclusion":"success","check_suite":{"id":10},"app":{"slug":"github-actions"}}]}"#;
        let queued = r#"{"total_count":2,"workflow_runs":[
            {"id":1,"workflow_id":7,"check_suite_id":10,"status":"completed"},
            {"id":2,"workflow_id":8,"check_suite_id":20,"status":"queued"}]}"#;
        let done = r#"{"total_count":2,"workflow_runs":[
            {"id":1,"workflow_id":7,"check_suite_id":10,"status":"completed"},
            {"id":2,"workflow_id":8,"check_suite_id":20,"status":"completed"}]}"#;
        let statuses = r#"{"total_count":0,"statuses":[]}"#;
        let (gh, _) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", queued),
            (200, "", statuses),
            (200, "", runs),
            (200, "", done),
            (200, "", statuses),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let required = ["lint".into(), "sift".into()];
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.workflows_running, Some(true));
        assert!(checks.unreported(&required).is_empty());
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.workflows_running, Some(false));
        assert_eq!(checks.unreported(&required), ["sift"]);
    }

    #[tokio::test]
    async fn without_an_actions_check_run_the_workflow_runs_are_read_only_when_asked() {
        // `lint` is a commit status; the workflow that runs `sift` is queued.
        let runs = r#"{"total_count":0,"check_runs":[]}"#;
        let statuses = r#"{"total_count":1,"statuses":[{"context":"lint","state":"success"}]}"#;
        let queued = r#"{"total_count":1,"workflow_runs":[
            {"id":2,"workflow_id":8,"check_suite_id":20,"status":"queued"}]}"#;
        let (gh, requests) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", statuses),
            (200, "", queued),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.workflows_running, None);
        assert_eq!(requests.lock().len(), 2);
        assert!(gh.workflows_running(&repo, "abc").await.unwrap());
        assert_eq!(
            requests.lock()[2],
            "GET /repos/o/r/actions/runs?head_sha=abc&per_page=100&page=1 HTTP/1.1"
        );
    }

    #[test]
    fn with_no_check_reported_at_all_none_is_unreported_yet() {
        assert!(checks(&[]).unreported(&["sift".into()]).is_empty());
    }

    #[test]
    fn only_required_checks_count() {
        let c = checks(&[
            ("test", CheckState::Passed),
            ("flaky-optional", CheckState::Failed),
        ]);
        assert_eq!(c.verdict(&["test".into()]).0, CheckState::Passed);
    }

    #[test]
    fn a_log_tail_starts_at_a_line_and_drops_the_timestamps() {
        let log = format!(
            "{}\n2026-10-29T10:00:00.1234567Z error[E0425]: cannot find value `x`\nplain line",
            "x".repeat(LOG_TAIL_BYTES)
        );
        assert_eq!(
            log_tail(&log),
            "error[E0425]: cannot find value `x`\nplain line"
        );
    }

    #[test]
    fn a_log_tail_ends_at_the_last_error() {
        let log = format!(
            "FAILED test_x\n2026-10-29T10:00:00.1234567Z ##[error]Process completed with exit code 1.\n{}",
            "post-job cleanup\n".repeat(LOG_TAIL_BYTES)
        );
        assert_eq!(
            log_tail(&log),
            "FAILED test_x\n##[error]Process completed with exit code 1."
        );
    }

    #[test]
    fn a_pending_verdict_names_the_checks_it_waits_for() {
        let c = checks(&[("lint", CheckState::Passed), ("test", CheckState::Pending)]);
        let required = ["lint".into(), "test".into(), "e2e".into()];
        assert_eq!(
            c.verdict(&required),
            (
                CheckState::Pending,
                vec!["test".to_owned(), "e2e".to_owned()]
            )
        );
    }

    /// A page of `n` items under `key`, named `<prefix><i>`, of `total` in all.
    fn page(
        key: &str,
        field: &str,
        prefix: &str,
        n: usize,
        total: usize,
        extra: &str,
    ) -> &'static str {
        let items: Vec<String> = (0..n)
            .map(|i| format!(r#"{{"{field}":"{prefix}{i}",{extra}}}"#))
            .collect();
        let body = format!(r#"{{"total_count":{total},"{key}":[{}]}}"#, items.join(","));
        Box::leak(body.into_boxed_str())
    }

    #[tokio::test]
    async fn same_named_check_run_and_commit_status_both_count() {
        let runs = r#"{"check_runs":[
            {"name":"run fails","status":"completed","conclusion":"failure"},
            {"name":"status fails","status":"completed","conclusion":"success"},
            {"name":"run pending","status":"in_progress"},
            {"name":"status pending","status":"completed","conclusion":"success"},
            {"name":"both pass","status":"completed","conclusion":"success"}
        ]}"#;
        let statuses = r#"{"statuses":[
            {"context":"run fails","state":"success"},
            {"context":"status fails","state":"failure"},
            {"context":"run pending","state":"success"},
            {"context":"status pending","state":"pending"},
            {"context":"both pass","state":"success"}
        ]}"#;
        let (gh, _) = crate::app::fake::serve(vec![(200, "", runs), (200, "", statuses)]).await;
        let checks = gh
            .checks(&RepoName::parse("o/r").unwrap(), "abc")
            .await
            .unwrap();
        for required in [vec!["run fails".into(), "status fails".into()], vec![]] {
            assert_eq!(
                checks.verdict(&required),
                (
                    CheckState::Failed,
                    vec!["run fails".into(), "status fails".into()]
                )
            );
        }
        let pending = vec!["run pending".into(), "status pending".into()];
        assert_eq!(checks.verdict(&pending), (CheckState::Pending, pending));
        assert_eq!(
            checks.verdict(&["both pass".into()]),
            (CheckState::Passed, vec![])
        );
    }

    #[tokio::test]
    async fn a_pending_status_still_counts_while_its_same_named_run_is_failed() {
        let runs =
            r#"{"check_runs":[{"name":"build","status":"completed","conclusion":"failure"}]}"#;
        let statuses = r#"{"statuses":[{"context":"build","state":"pending"}]}"#;
        let (gh, _) = crate::app::fake::serve(vec![(200, "", runs), (200, "", statuses)]).await;
        let checks = gh
            .checks(&RepoName::parse("o/r").unwrap(), "abc")
            .await
            .unwrap();
        assert_eq!(
            checks.verdict(&[]),
            (CheckState::Failed, vec!["build".into()])
        );
        assert!(checks.unreported(&["deploy".into()]).is_empty());
    }

    #[tokio::test]
    async fn checks_past_the_first_page_count() {
        let passed = r#""status":"completed","conclusion":"success""#;
        let (gh, requests) = crate::app::fake::serve(vec![
            (200, "", page("check_runs", "name", "run", 100, 101, passed)),
            (
                200,
                "",
                page("check_runs", "name", "late", 1, 101, r#""status":"queued""#),
            ),
            (
                200,
                "",
                page(
                    "statuses",
                    "context",
                    "ctx",
                    100,
                    101,
                    r#""state":"success""#,
                ),
            ),
            (
                200,
                "",
                page(
                    "statuses",
                    "context",
                    "slow",
                    1,
                    101,
                    r#""state":"pending""#,
                ),
            ),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.by_name.len(), 202);
        assert_eq!(
            checks.verdict(&["late0".into(), "slow0".into(), "run99".into()]),
            (
                CheckState::Pending,
                vec!["late0".to_owned(), "slow0".to_owned()]
            )
        );
        assert_eq!(
            *requests.lock(),
            [
                "GET /repos/o/r/commits/abc/check-runs?filter=latest&per_page=100&page=1 HTTP/1.1",
                "GET /repos/o/r/commits/abc/check-runs?filter=latest&per_page=100&page=2 HTTP/1.1",
                "GET /repos/o/r/commits/abc/status?per_page=100&page=1 HTTP/1.1",
                "GET /repos/o/r/commits/abc/status?per_page=100&page=2 HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn a_failed_gate_job_brings_the_logs_of_the_failed_jobs_it_gates() {
        let run = |id: u64, name: &str, conclusion: &str, suite: u64| {
            format!(
                r#"{{"id":{id},"name":"{name}","conclusion":"{conclusion}","check_suite":{{"id":{suite}}},"app":{{"slug":"github-actions"}},"output":{{}}}}"#
            )
        };
        let runs = format!(
            r#"{{"total_count":4,"check_runs":[{},{},{},{}]}}"#,
            run(1, "Integration Tests", "failure", 7),
            run(2, "Integration Tests / shard-1", "success", 7),
            run(3, "Integration Tests / shard-2", "failure", 7),
            run(4, "Lint", "failure", 8),
        );
        let (gh, requests) = crate::app::fake::serve(vec![
            (200, "", Box::leak(runs.into_boxed_str())),
            (200, "", r#"{"total_count":0,"workflow_runs":[]}"#),
            (200, "", "Integration suite failed"),
            (200, "", "FAIL auth.test.ts > reads the user once"),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let failures = gh
            .check_failures(&repo, "abc", &["Integration Tests".into()])
            .await
            .unwrap();
        let names: Vec<&str> = failures.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["Integration Tests", "Integration Tests / shard-2"]);
        assert!(failures[1].details.contains("FAIL auth.test.ts"));
        assert_eq!(
            requests.lock()[2..4],
            [
                "GET /repos/o/r/actions/jobs/1/logs HTTP/1.1",
                "GET /repos/o/r/actions/jobs/3/logs HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_waits_for_the_later_run_that_replaced_it() {
        // Two pushes in a second ran the workflow twice. The first run was cancelled, and its
        // gate failed; the second still runs, and has no gate yet.
        let runs = r#"{"total_count":3,"check_runs":[
            {"name":"Integration Tests / shard-1","status":"in_progress","check_suite":{"id":20},"app":{"slug":"github-actions"}},
            {"name":"Integration Tests","status":"completed","conclusion":"failure","check_suite":{"id":10},"app":{"slug":"github-actions"}},
            {"name":"Lint","status":"completed","conclusion":"failure","check_suite":{"id":30},"app":{"slug":"github-actions"}}]}"#;
        let workflow_runs = r#"{"total_count":3,"workflow_runs":[
            {"id":2,"workflow_id":7,"check_suite_id":20,"status":"in_progress"},
            {"id":1,"workflow_id":7,"check_suite_id":10,"status":"completed"},
            {"id":3,"workflow_id":8,"check_suite_id":30,"status":"completed"}]}"#;
        let (gh, _) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", workflow_runs),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(
            checks.verdict(&["Integration Tests".into()]),
            (CheckState::Pending, vec!["Integration Tests".to_owned()])
        );
        assert_eq!(
            checks.verdict(&["Lint".into()]),
            (CheckState::Failed, vec!["Lint".to_owned()])
        );
    }

    #[tokio::test]
    async fn a_later_run_that_skips_a_required_check_under_another_name_does_not_hide_it() {
        // nebula-desktop PR #6303's head: three runs of one workflow. The first ran the required
        // jobs and passed; the two later ones skipped them, and a skipped job reports under its
        // `name:` expression's text, so they never report the required names.
        let runs = r#"{"total_count":22,"check_runs":[
            {"id":144206428290,"name":"github.event_name && 'Desktop Pack Gate'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206426789,"name":"github.event_name && 'Desktop Vitest'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206426042,"name":"github.event_name && 'Umbrella Bun test'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206425750,"name":"github.event_name && 'CLI Bun test'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206425011,"name":"github.event_name && 'Lint and ratchets'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206425006,"name":"github.event_name && 'Typecheck and build'","status":"completed","conclusion":"skipped","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144206422673,"name":"Source checks","status":"completed","conclusion":"success","check_suite":{"id":127360383410},"app":{"slug":"github-actions"}},
            {"id":144187246677,"name":"Desktop Pack Gate","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186637905,"name":"github.event_name && 'Desktop Pack Gate'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186637368,"name":"Socket Security: Pull Request Alerts","status":"completed","conclusion":"success","check_suite":{"id":127345221055},"app":{"slug":"socket-security"}},
            {"id":144186637167,"name":"github.event_name && 'CLI Bun test'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186636988,"name":"github.event_name && 'Desktop Vitest'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186636279,"name":"github.event_name && 'Typecheck and build'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186635298,"name":"github.event_name && 'Umbrella Bun test'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186634901,"name":"github.event_name && 'Lint and ratchets'","status":"completed","conclusion":"skipped","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186632663,"name":"Source checks","status":"completed","conclusion":"success","check_suite":{"id":127345280329},"app":{"slug":"github-actions"}},
            {"id":144186586706,"name":"Desktop Vitest","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186586377,"name":"Umbrella Bun test","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186586376,"name":"CLI Bun test","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186585985,"name":"Source checks","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186585828,"name":"Typecheck and build","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}},
            {"id":144186585115,"name":"Lint and ratchets","status":"completed","conclusion":"success","check_suite":{"id":127345244986},"app":{"slug":"github-actions"}}]}"#;
        let workflow_runs = r#"{"total_count":3,"workflow_runs":[
            {"id":47092958204,"workflow_id":264948576,"check_suite_id":127360383410,"status":"completed","run_attempt":1},
            {"id":47087282014,"workflow_id":264948576,"check_suite_id":127345280329,"status":"completed","run_attempt":1},
            {"id":47087268633,"workflow_id":264948576,"check_suite_id":127345244986,"status":"completed","run_attempt":1}]}"#;
        let (gh, _) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", workflow_runs),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        let required = [
            "CLI Bun test",
            "Desktop Pack Gate",
            "Desktop Vitest",
            "Lint and ratchets",
            "Typecheck and build",
            "Umbrella Bun test",
        ]
        .map(String::from);
        assert_eq!(checks.verdict(&required), (CheckState::Passed, vec![]));
        assert!(checks.unreported(&required).is_empty());
    }

    #[tokio::test]
    async fn the_latest_run_of_a_workflow_that_reports_a_name_decides_it() {
        // Two finished runs of workflow 7: `scan` was cancelled in the first and passed in the
        // second; `test` failed in the second, though the first's passed after it. `lint` failed
        // in the first, and another app's `lint` passed after it.
        let runs = r#"{"total_count":6,"check_runs":[
            {"id":11,"name":"scan","status":"completed","conclusion":"cancelled","completed_at":"2026-12-03T10:00:00Z","check_suite":{"id":10},"app":{"slug":"github-actions"}},
            {"id":22,"name":"test","status":"completed","conclusion":"failure","completed_at":"2026-12-03T10:06:00Z","check_suite":{"id":20},"app":{"slug":"github-actions"}},
            {"id":21,"name":"scan","status":"completed","conclusion":"success","completed_at":"2026-12-03T10:05:00Z","check_suite":{"id":20},"app":{"slug":"github-actions"}},
            {"id":12,"name":"test","status":"completed","conclusion":"success","completed_at":"2026-12-03T10:10:00Z","check_suite":{"id":10},"app":{"slug":"github-actions"}},
            {"id":13,"name":"lint","status":"completed","conclusion":"failure","completed_at":"2026-12-03T10:01:00Z","check_suite":{"id":10},"app":{"slug":"github-actions"}},
            {"id":31,"name":"lint","status":"completed","conclusion":"success","completed_at":"2026-12-03T10:09:00Z","check_suite":{"id":30},"app":{"slug":"other-ci"}}]}"#;
        let workflow_runs = r#"{"total_count":2,"workflow_runs":[
            {"id":1,"workflow_id":7,"check_suite_id":10,"status":"completed","run_attempt":1},
            {"id":2,"workflow_id":7,"check_suite_id":20,"status":"completed","run_attempt":1}]}"#;
        let (gh, _) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", workflow_runs),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.by_name["scan"], [CheckState::Passed]);
        assert_eq!(checks.by_name["test"], [CheckState::Failed]);
        assert_eq!(checks.by_name["lint"], [CheckState::Passed]);
        assert_eq!(checks.reruns, BTreeMap::from([("test".to_owned(), 2)]));
    }

    #[tokio::test]
    async fn a_failed_gate_brings_its_own_runs_jobs_though_a_later_run_has_one_of_that_name() {
        // Run 1 has the failed gate and its failed `shard`; run 2 skipped the gate under another
        // name, and its `shard` passed.
        let run = |id: u64, name: &str, conclusion: &str, suite: u64| {
            format!(
                r#"{{"id":{id},"name":"{name}","status":"completed","conclusion":"{conclusion}","check_suite":{{"id":{suite}}},"app":{{"slug":"github-actions"}},"output":{{}}}}"#
            )
        };
        let runs = format!(
            r#"{{"total_count":3,"check_runs":[{},{},{}]}}"#,
            run(1, "gate", "failure", 10),
            run(2, "shard", "failure", 10),
            run(3, "shard", "success", 20),
        );
        let (gh, requests) = crate::app::fake::serve(vec![
            (200, "", Box::leak(runs.into_boxed_str())),
            (
                200,
                "",
                r#"{"total_count":2,"workflow_runs":[
                    {"id":1,"workflow_id":7,"check_suite_id":10,"status":"completed"},
                    {"id":2,"workflow_id":7,"check_suite_id":20,"status":"completed"}]}"#,
            ),
            (200, "", "gate failed"),
            (200, "", "FAIL shard"),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let failures = gh
            .check_failures(&repo, "abc", &["gate".into()])
            .await
            .unwrap();
        let names: Vec<&str> = failures.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["gate", "shard"]);
        assert_eq!(
            requests.lock()[3],
            "GET /repos/o/r/actions/jobs/2/logs HTTP/1.1"
        );
    }

    const REFUSED: &str = r#"{"message":"Resource not accessible by integration"}"#;

    #[tokio::test]
    async fn a_job_failed_on_its_first_attempt_may_run_again_once() {
        // `test` failed on the first attempt of run 1, and `lint` on the second of run 2. Run 3
        // runs `e2e` again: its first attempt's failure is not its verdict.
        let runs = r#"{"total_count":4,"check_runs":[
            {"name":"test","status":"completed","conclusion":"failure","check_suite":{"id":10},"app":{"slug":"github-actions"}},
            {"name":"lint","status":"completed","conclusion":"failure","check_suite":{"id":20},"app":{"slug":"github-actions"}},
            {"name":"e2e","status":"completed","conclusion":"failure","check_suite":{"id":30},"app":{"slug":"github-actions"}},
            {"name":"build","status":"completed","conclusion":"success","check_suite":{"id":30},"app":{"slug":"github-actions"}}]}"#;
        let workflow_runs = r#"{"total_count":3,"workflow_runs":[
            {"id":1,"workflow_id":7,"check_suite_id":10,"run_attempt":1,"status":"completed"},
            {"id":2,"workflow_id":8,"check_suite_id":20,"run_attempt":2,"status":"completed"},
            {"id":3,"workflow_id":9,"check_suite_id":30,"run_attempt":2,"status":"queued"}]}"#;
        let (gh, requests) = crate::app::fake::serve(vec![
            (200, "", runs),
            (200, "", workflow_runs),
            (200, "", r#"{"total_count":0,"statuses":[]}"#),
            (201, "", "{}"),
            // Refused while the request for `actions: write` is pending.
            (403, "", REFUSED),
            (200, "", r#"{"permissions":{"actions":"write"}}"#),
            (200, "", r#"{"permissions":{"actions":"read"}}"#),
            // Refused while the App does not request it.
            (403, "", REFUSED),
            (200, "", r#"{"permissions":{"checks":"write"}}"#),
            // Refused, and the App's permissions could not be read.
            (403, "", REFUSED),
            (500, "", "{}"),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let checks = gh.checks(&repo, "abc").await.unwrap();
        assert_eq!(checks.reruns, BTreeMap::from([("test".to_owned(), 1)]));
        assert_eq!(checks.by_name["lint"], [CheckState::Failed]);
        assert_eq!(checks.by_name["e2e"], [CheckState::Pending]);
        assert_eq!(checks.by_name["build"], [CheckState::Passed]);

        gh.rerun_failed_jobs(&repo, 1).await.unwrap();
        assert_eq!(
            requests.lock()[3],
            "POST /repos/o/r/actions/runs/1/rerun-failed-jobs HTTP/1.1"
        );
        let pending = gh.rerun_failed_jobs(&repo, 1).await.unwrap_err();
        assert!(pending.is::<RerunRefused>(), "{pending:#}");
        let pending = pending.to_string();
        assert!(
            pending.contains("request for the `actions: write` permission is pending"),
            "{pending}"
        );
        assert_eq!(requests.lock()[5], "GET /app HTTP/1.1");
        assert_eq!(requests.lock()[6], "GET /app/installations/1 HTTP/1.1");
        let unrequested = gh
            .rerun_failed_jobs(&repo, 1)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            unrequested.contains("does not request the `actions: write` permission"),
            "{unrequested}"
        );
        assert!(!unrequested.contains("accepts"), "{unrequested}");
        let unread = gh
            .rerun_failed_jobs(&repo, 1)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            unread.contains("Resource not accessible by integration")
                && unread.contains("reading the App's permissions failed"),
            "{unread}"
        );
    }

    #[tokio::test]
    async fn only_a_rerun_github_will_not_run_is_refused() {
        let (gh, _) = crate::app::fake::serve(vec![
            (404, "", r#"{"message":"Not Found"}"#),
            (409, "", r#"{"message":"This workflow is already running"}"#),
            (
                422,
                "",
                r#"{"message":"Unable to retry this workflow run"}"#,
            ),
            (400, "", r#"{"message":"Problems parsing JSON"}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        for status in ["404", "409", "422"] {
            let e = gh.rerun_failed_jobs(&repo, 1).await.unwrap_err();
            assert!(e.is::<RerunRefused>(), "{e:#}");
            assert!(e.to_string().contains(status), "{e:#}");
        }
        let e = gh.rerun_failed_jobs(&repo, 1).await.unwrap_err();
        assert!(!e.is::<RerunRefused>(), "{e:#}");
    }

    #[tokio::test]
    async fn a_failed_job_says_whether_a_step_or_its_runner_failed() {
        let jobs = r#"{"total_count":4,"jobs":[
            {"name":"test","conclusion":"failure","html_url":"https://github.com/o/r/actions/runs/1/job/11",
             "steps":[{"name":"Checkout","conclusion":"success"},{"name":"Run tests","conclusion":"failure"}]},
            {"name":"e2e","conclusion":"failure","html_url":"https://github.com/o/r/actions/runs/1/job/12",
             "steps":[{"name":"Checkout","conclusion":"success"}]},
            {"name":"slow","conclusion":"timed_out","html_url":"https://github.com/o/r/actions/runs/1/job/13","steps":[]},
            {"name":"lint","conclusion":"failure","html_url":"https://github.com/o/r/actions/runs/1/job/14","steps":[]},
            {"name":"build","conclusion":"success","html_url":"https://github.com/o/r/actions/runs/1/job/15","steps":[]}]}"#;
        let (gh, requests) = crate::app::fake::serve(vec![(200, "", jobs)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let names = ["test", "e2e", "slow", "build"].map(String::from);
        let failed = gh.failed_jobs(&repo, 1, &names).await.unwrap();
        assert_eq!(
            requests.lock()[0],
            "GET /repos/o/r/actions/runs/1/jobs?filter=latest&per_page=100&page=1 HTTP/1.1"
        );
        let job = |name: &str, n: u8, cause| FailedJob {
            name: name.into(),
            url: format!("https://github.com/o/r/actions/runs/1/job/{n}"),
            cause,
        };
        assert_eq!(
            failed,
            [
                job("test", 11, JobFailure::Step("Run tests".into())),
                job("e2e", 12, JobFailure::Infrastructure("failure".into())),
                job("slow", 13, JobFailure::Infrastructure("timed_out".into())),
            ]
        );
    }

    #[tokio::test]
    async fn rules_out_of_reach_on_github_free_count_as_none() {
        let upgrade = r#"{"message":"Upgrade to GitHub Pro or make this repository public to enable this feature."}"#;
        let (gh, _) = crate::app::fake::serve(vec![(403, "", upgrade), (403, "", upgrade)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let rules = gh.branch_rules(&repo, "main").await.unwrap();
        assert_eq!(rules.checks, Vec::<String>::new());
        assert_eq!(rules.merge_method("merge"), "merge");
    }

    #[tokio::test]
    async fn a_ruleset_narrows_the_merge_methods() {
        let rules = r#"[
            {"type":"pull_request","parameters":{"allowed_merge_methods":["squash","rebase"]}},
            {"type":"required_linear_history"},
            {"type":"pull_request","parameters":{"allowed_merge_methods":["merge","rebase"]}},
            {"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"ci"}]}}]"#;
        let (gh, _) = crate::app::fake::serve(vec![(200, "", rules), (404, "", "{}")]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let rules = gh.branch_rules(&repo, "main").await.unwrap();
        assert_eq!(rules.checks, ["ci"]);
        assert_eq!(rules.merge_methods, ["rebase"]);
        assert_eq!(rules.merge_method("merge"), "rebase");
    }

    #[test]
    fn the_default_merge_method_stays_while_allowed() {
        let squash_only = BranchRules {
            merge_methods: vec!["squash".into()],
            ..Default::default()
        };
        assert_eq!(squash_only.merge_method("merge"), "squash");
        assert_eq!(squash_only.merge_method("squash"), "squash");
        let no_merge = BranchRules {
            merge_methods: vec!["squash".into(), "rebase".into()],
            ..Default::default()
        };
        assert_eq!(no_merge.merge_method("rebase"), "rebase");
        assert_eq!(no_merge.merge_method("merge"), "squash");
    }

    #[test]
    fn without_required_checks_all_count() {
        let c = checks(&[("test", CheckState::Passed), ("lint", CheckState::Failed)]);
        assert_eq!(
            c.verdict(&[]),
            (CheckState::Failed, vec!["lint".to_owned()])
        );
    }

    #[test]
    fn only_a_run_of_a_checks_own_workflow_can_report_it_again() {
        let check = |name: &str, status: &str, suite| ListedCheckRun {
            id: 0,
            name: name.into(),
            status: status.into(),
            conclusion: None,
            suite: Some(suite),
            ..Default::default()
        };
        let run = |workflow_id, status: &str, suite| ListedWorkflowRun {
            id: 0,
            workflow_id,
            event: "pull_request".into(),
            status: status.into(),
            conclusion: None,
            created_at: String::new(),
            suite: Some(suite),
            ..Default::default()
        };
        let ci = vec!["ci".to_owned()];
        // ci failed in suite 1, of workflow 7; a deploy, workflow 9, waits for an approval.
        let mut listing = CheckListing {
            check_runs: vec![check("ci", "completed", 1), check("deploy", "waiting", 3)],
            workflow_runs: vec![run(7, "completed", 1), run(9, "waiting", 3)],
        };
        assert!(!listing.rerunning(&ci));
        assert!(listing.rerunning(&[]));
        // A second run of workflow 7 is queued, with no check runs yet.
        listing.workflow_runs.push(run(7, "queued", 2));
        assert!(listing.rerunning(&ci));
    }

    #[test]
    fn a_sibling_job_still_running_is_not_a_second_run_of_the_check() {
        let listing = CheckListing {
            check_runs: vec![ListedCheckRun {
                id: 0,
                name: "ci".into(),
                status: "completed".into(),
                conclusion: Some("success".into()),
                suite: Some(1),
                ..Default::default()
            }],
            workflow_runs: vec![ListedWorkflowRun {
                id: 0,
                workflow_id: 7,
                event: "pull_request".into(),
                status: "in_progress".into(),
                conclusion: None,
                created_at: String::new(),
                suite: Some(1),
                ..Default::default()
            }],
        };
        assert!(!listing.rerunning(&["ci".to_owned()]));
    }
}
