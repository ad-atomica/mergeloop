use std::collections::HashMap;

use anyhow::{Context, Result};
use base64::Engine;
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use mergepatrol_core::{Hold, LabelSpec, Labels, Person, PrNumber, PrSummary, RepoName, Review};

use crate::app::AsUser;
use crate::codeowners::{self, CodeOwners};
use crate::setup::Verdict;
use crate::{Installation, percent_encode, ref_path};

/// Marks the one comment per PR that MergeLoop keeps up to date.
const STICKY_MARKER: &str = "<!-- mergeloop:status -->";
/// The mark of the comment MergeLoop kept as Mergepatrol, which it edits on and on.
const LEGACY_STICKY_MARKER: &str = "<!-- mergepatrol:status -->";

#[derive(Debug, Clone)]
pub struct RepoSnapshot {
    /// GraphQL node ID, for `updateRefs`.
    pub id: String,
    pub default_branch: String,
    pub trunk_sha: String,
    /// `squash`, `merge` or `rebase`: the repo's default for this App, which GitHub says
    /// whether or not the repo allows it.
    pub merge_method: String,
    /// Of `squash`, `rebase` and `merge`, those the repo's settings allow.
    pub merge_methods: Vec<String>,
    /// Open PRs with the trigger label, oldest first.
    pub labeled: Vec<PullRequest>,
    /// Open PRs with the failed label, eligible for a later author retry.
    pub failed: Vec<PullRequest>,
    /// Queue labels the repo does not have yet.
    pub missing_labels: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRequest {
    pub number: PrNumber,
    /// `OPEN`, `CLOSED` or `MERGED`.
    pub state: String,
    pub title: String,
    pub body: String,
    pub is_draft: bool,
    pub is_cross_repository: bool,
    /// `APPROVED`, `REVIEW_REQUIRED`, `CHANGES_REQUESTED`, or `None` when no review is required.
    pub review_decision: Option<String>,
    pub base_ref_name: String,
    pub head_ref_name: String,
    pub head_ref_oid: String,
    #[serde(deserialize_with = "label_names")]
    pub labels: Vec<String>,
    /// The changed files, up to 100: what the trunk's code owners are checked against. Empty
    /// when the query did not ask.
    #[serde(default, deserialize_with = "file_paths")]
    pub files: Vec<String>,
    /// Whether a code owner must still approve, which `reviewDecision` can leave out.
    #[serde(skip)]
    pub awaits_code_owner: bool,
    /// The fixes its last commits show it used.
    #[serde(default, deserialize_with = "fixes_in_commits")]
    pub fix_commits: u32,
    /// GitHub says it conflicts with its base. False while GitHub has yet to work that out.
    #[serde(default, rename = "mergeable", deserialize_with = "conflicting")]
    pub conflicting: bool,
    /// The stack the PR is a layer of. `None` outside a stack.
    #[serde(default)]
    pub stack: Option<StackRef>,
    /// Whether the author lets maintainers, and so the App, push to a fork's branch.
    #[serde(default)]
    pub maintainer_can_modify: bool,
    /// The repo the head branch is in: a fork's, for a PR from one. `None` once it is deleted.
    #[serde(default)]
    pub head_repository: Option<HeadRepository>,
    /// How many of its review threads are unresolved. Zero when the query did not ask.
    #[serde(default, rename = "reviewThreads", deserialize_with = "unresolved")]
    pub unresolved_threads: u32,
    /// Whoever read the PR opened it: read as the App, a PR MergeLoop opened.
    #[serde(default)]
    pub viewer_did_author: bool,
    #[serde(flatten)]
    pub details: PrDetails,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeadRepository {
    /// `owner/name`.
    pub name_with_owner: String,
    pub owner: RepoOwner,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RepoOwner {
    /// `User` or `Organization`.
    #[serde(rename = "__typename")]
    pub kind: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackRef {
    pub number: PrNumber,
    /// The branch the whole stack merges into. A layer's own base is the layer below it.
    pub base_ref_name: String,
}

/// What the dashboard shows of a PR, as GraphQL returns it. The queue reads only its approvals,
/// for the code owners.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PrDetails {
    url: String,
    created_at: String,
    additions: u64,
    deletions: u64,
    changed_files: u64,
    author: Option<Actor>,
    #[serde(deserialize_with = "nodes")]
    latest_opinionated_reviews: Vec<ReviewNode>,
    /// A team asked to review comes back as `{}`: the App cannot read teams.
    #[serde(deserialize_with = "nodes")]
    review_requests: Vec<Value>,
    /// The last commit's `statusCheckRollup`.
    commits: Value,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Actor {
    login: String,
    avatar_url: String,
    /// `User` or `Bot`. A requested reviewer comes without it, and is always a user.
    #[serde(rename = "__typename", default)]
    typename: String,
}

impl From<Actor> for Person {
    fn from(a: Actor) -> Self {
        Person {
            login: a.login,
            avatar_url: a.avatar_url,
            bot: a.typename == "Bot",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReviewNode {
    state: String,
    author: Option<Actor>,
    /// Whoever read the PR wrote it: read as the App, MergeLoop's own review.
    #[serde(default)]
    viewer_did_author: bool,
}

impl PullRequest {
    pub fn is_open(&self) -> bool {
        self.state == "OPEN"
    }

    pub fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|l| l == label)
    }

    /// The branch the PR merges into: its base, or a stacked layer's, the stack's.
    pub fn merges_into(&self) -> &str {
        match &self.stack {
            Some(stack) => &stack.base_ref_name,
            None => &self.base_ref_name,
        }
    }

    /// Notes whether the default branch's code owners, if its rules require their review, must
    /// still approve. Only a PR into the default branch: another branch has rules of its own.
    fn check_code_owners(&mut self, owners: Option<&CodeOwners>) {
        let owners = owners.filter(|o| o.branch == self.merges_into());
        let approvers: Vec<&str> = self
            .details
            .latest_opinionated_reviews
            .iter()
            .filter(|r| r.state == "APPROVED")
            .filter_map(|r| Some(r.author.as_ref()?.login.as_str()))
            .collect();
        self.awaits_code_owner = owners.is_some_and(|o| o.awaits_review(&self.files, &approvers));
    }

    /// `reviewDecision`, with the code owners' review it leaves out.
    fn review_decision(&self) -> Option<&str> {
        match self.review_decision.as_deref() {
            None if self.awaits_code_owner => Some("REVIEW_REQUIRED"),
            decision => decision,
        }
    }

    /// Whether GitHub waits for an approval before it merges: a branch rule's, or a code
    /// owner's.
    pub fn awaits_approval(&self) -> bool {
        self.review_decision() == Some("REVIEW_REQUIRED")
    }

    /// How many files it changes against its base.
    pub fn changed_files(&self) -> u64 {
        self.details.changed_files
    }

    /// Whether `login` opened the PR. GitHub's logins ignore case.
    pub fn authored_by(&self, login: &str) -> bool {
        self.details
            .author
            .as_ref()
            .is_some_and(|a| a.login.eq_ignore_ascii_case(login))
    }

    /// Whether, read as the App, MergeLoop's own review asks for changes.
    pub fn changes_requested_by_viewer(&self) -> bool {
        self.details
            .latest_opinionated_reviews
            .iter()
            .any(|r| r.state == "CHANGES_REQUESTED" && r.viewer_did_author)
    }

    /// Whether, read as the App, MergeLoop's own review approves the PR: its approval, which
    /// GitHub has not dismissed on a push.
    pub fn approved_by_viewer(&self) -> bool {
        self.details
            .latest_opinionated_reviews
            .iter()
            .any(|r| r.state == "APPROVED" && r.viewer_did_author)
    }

    /// Why GitHub would not merge this PR yet, if it would not. Changes only MergeLoop's own
    /// review asks for are its review gate's to hold for, which dismisses them once it passes.
    pub fn hold_reason(&self) -> Option<Hold> {
        if self.is_draft {
            return Some(Hold::Draft);
        }
        let only_ours = self.changes_requested_by_viewer()
            && self
                .details
                .latest_opinionated_reviews
                .iter()
                .all(|r| r.state != "CHANGES_REQUESTED" || r.viewer_did_author);
        match self.review_decision() {
            Some("REVIEW_REQUIRED") => Some(Hold::ReviewRequired),
            Some("CHANGES_REQUESTED") if !only_ours => Some(Hold::ChangesRequested),
            _ => None,
        }
    }

    pub fn summary(&self) -> PrSummary {
        let d = self.details.clone();
        PrSummary {
            title: self.title.clone(),
            url: d.url,
            author: d.author.map(Person::from),
            created_at: d.created_at,
            head_ref: self.head_ref_name.clone(),
            fork: self.is_cross_repository,
            additions: d.additions,
            deletions: d.deletions,
            changed_files: d.changed_files,
            review_decision: self.review_decision().map(str::to_owned),
            reviews: d
                .latest_opinionated_reviews
                .into_iter()
                .filter_map(|r| {
                    Some(Review {
                        reviewer: r.author?.into(),
                        state: r.state,
                    })
                })
                .collect(),
            requested: d
                .review_requests
                .into_iter()
                .filter_map(|r| {
                    serde_json::from_value::<Actor>(r["requestedReviewer"].clone()).ok()
                })
                .map(Person::from)
                .collect(),
            fixes: self.fix_commits,
            fix_budget: 0,
            checks: d.commits["nodes"][0]["commit"]["statusCheckRollup"]["state"]
                .as_str()
                .map(str::to_owned),
            stack: Vec::new(),
        }
    }
}

fn nodes<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Vec<T>, D::Error> {
    #[derive(Deserialize)]
    struct Conn<T> {
        nodes: Vec<T>,
    }
    Ok(Conn::deserialize(d)?.nodes)
}

fn file_paths<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct File {
        path: String,
    }
    Ok(nodes::<D, File>(d)?.into_iter().map(|f| f.path).collect())
}

fn unresolved<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Thread {
        is_resolved: bool,
    }
    Ok(nodes::<D, Thread>(d)?
        .iter()
        .filter(|t| !t.is_resolved)
        .count() as u32)
}

fn label_names<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    struct Conn {
        nodes: Vec<Label>,
    }
    #[derive(Deserialize)]
    struct Label {
        name: String,
    }
    Ok(Conn::deserialize(d)?
        .nodes
        .into_iter()
        .map(|l| l.name)
        .collect())
}

#[derive(Debug, Clone, Serialize)]
pub struct TreeEntry {
    pub path: String,
    pub mode: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// `None` deletes the path.
    pub sha: Option<String>,
}

/// GitHub will not delete a ref, as a ruleset or a branch protection says: sending the request
/// again would not change that.
#[derive(Debug)]
pub struct DeleteRefused(pub String);

impl std::fmt::Display for DeleteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GitHub refused to delete {}", self.0)
    }
}

impl std::error::Error for DeleteRefused {}

/// Whether a delete's answer says the ref is not there: a 404, or a 422 that says it does not
/// exist. Any other 422, such as a ruleset's or a branch protection's refusal, is a failure.
fn ref_gone(res: &crate::app::Response) -> bool {
    res.status == StatusCode::NOT_FOUND
        || (res.status == StatusCode::UNPROCESSABLE_ENTITY
            && res.body["message"]
                .as_str()
                .is_some_and(|m| m.contains("does not exist")))
}

/// Whether GitHub gave up on a request for taking too long, which it answers as a 422 that
/// suggests a smaller one.
fn timed_out(res: &crate::app::Response) -> bool {
    res.status == StatusCode::UNPROCESSABLE_ENTITY
        && res.body["message"]
            .as_str()
            .is_some_and(|m| m.contains("timed out"))
}

/// A merge commit that GitHub made on a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchMerge {
    pub sha: String,
    pub tree: String,
}

#[derive(Debug)]
pub enum MergeOutcome {
    Merged { sha: String },
    Rejected(String),
}

/// How often to ask for the result of an asynchronous merge. A stack of three took 10 seconds.
const MERGE_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// GitHub's reason for not merging, from an error body or a failed result, without its full stop:
/// the ejection's sentence ends with one.
fn rejection(body: &Value) -> String {
    body["details"]["message"]
        .as_str()
        .or(body["message"].as_str())
        .unwrap_or("not mergeable")
        .trim_end_matches('.')
        .to_owned()
}

/// A PR's review threads, each with its first comment and its last.
const THREADS: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    reviewThreads(first: 100) { nodes { id isResolved resolvedBy { login }
      first: comments(first: 1) { nodes { databaseId body author { login } } }
      last: comments(last: 1) { nodes { databaseId body author { login } } } } } } }
}";

/// A comment that starts a review thread: on `line` of `path`, or on the whole file.
pub struct ThreadComment {
    pub path: String,
    pub line: Option<u32>,
    pub body: String,
}

/// A review thread, as `threads_marked` finds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewThread {
    /// Its GraphQL id, to resolve it by.
    pub id: String,
    pub resolved: bool,
    /// Who resolved it, while it is resolved.
    pub resolved_by: Option<String>,
    /// The comment that starts it, to reply to.
    pub comment_id: u64,
    pub body: String,
    /// The last reply, if any, as (login, body).
    pub reply: Option<(String, String)>,
}

/// What a PR shows on the dashboard. A macro, so `concat!` can build on it.
macro_rules! summary_fields {
    () => {
        "number state title body isDraft isCrossRepository reviewDecision baseRefName headRefName headRefOid labels(first: 100) { nodes { name } } stack { number baseRefName }
  maintainerCanModify headRepository { nameWithOwner owner { __typename } }
  url createdAt additions deletions changedFiles author { __typename login avatarUrl }
  viewerDidAuthor latestOpinionatedReviews(first: 20) { nodes { state viewerDidAuthor author { login avatarUrl } } }
  reviewRequests(first: 20) { nodes { requestedReviewer { ... on User { login avatarUrl } } } }
  commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }"
    };
}

/// A PR as the queue reads it: its files too, for the code owners, and whether its review
/// threads are resolved, for the review's gate.
fn fixes_in_commits<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
    let commits = Value::deserialize(d)?;
    let nodes = commits["nodes"].as_array().cloned().unwrap_or_default();
    let messages = nodes.iter().rev();
    Ok(mergepatrol_core::fixes_used(
        messages.filter_map(|n| n["commit"]["message"].as_str()),
    ))
}

fn conflicting<'de, D: serde::Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(Option::<String>::deserialize(d)?.as_deref() == Some("CONFLICTING"))
}

const PR_FIELDS: &str = concat!(
    summary_fields!(),
    " mergeable fixCommits: commits(last: 7) { nodes { commit { message } } } files(first: 100) { nodes { path } } reviewThreads(first: 100) { nodes { isResolved } pageInfo { hasNextPage endCursor } }"
);

/// The labeled PRs a snapshot reads at a time. GraphQL charges a point per 100 requests its lists
/// could take, one per list on each PR: a page of 25 PRs costs 1 point, of 100 5, on every tick.
const SNAPSHOT_PAGE: u32 = 25;

impl AsUser {
    /// The open PRs into any branch, a stack's layers too, up to `limit` (at most 100), updated
    /// last first. Their code owners are not checked, nor their files read: `review_decision`
    /// leaves out a code owner's review it requires.
    pub async fn open_pull_requests(
        &self,
        repo: &RepoName,
        limit: u32,
    ) -> Result<Vec<PullRequest>> {
        let query = format!(
            "query($owner: String!, $name: String!, $limit: Int!) {{
              repository(owner: $owner, name: $name) {{
                pullRequests(states: OPEN, first: $limit, orderBy: {{ field: UPDATED_AT, direction: DESC }}) {{
                  nodes {{ {} }}
                }}
              }}
            }}",
            summary_fields!()
        );
        let data: Value = self
            .graphql(
                "open pull requests",
                &query,
                json!({ "owner": repo.owner, "name": repo.name, "limit": limit }),
            )
            .await?;
        Ok(serde_json::from_value(
            data["repository"]["pullRequests"]["nodes"].clone(),
        )?)
    }
}

/// A snapshot as GraphQL returns it, before it is read: what the queue keeps between reads.
#[derive(Debug, Clone)]
pub struct SnapshotParts {
    /// The repository, without its PRs.
    pub repository: Value,
    /// PR nodes. The snapshot keeps those open and labeled.
    pub prs: Vec<Value>,
}

impl RepoSnapshot {
    /// The snapshot of a repository and PR nodes, as `snapshot_parts` and `pull_request_node`
    /// return them.
    pub fn from_parts(repository: &Value, prs: &[Value], labels: &Labels) -> Result<Self> {
        let r = repository;
        let mut kept: Vec<&Value> = prs
            .iter()
            .filter(|pr| queued(pr, &labels.trigger))
            .collect();
        kept.sort_by_key(|pr| (pr["createdAt"].as_str(), pr["number"].as_u64()));
        let labeled: Vec<PullRequest> = kept
            .into_iter()
            .map(|pr| PullRequest::from_node(pr, r))
            .collect::<Result<_>>()?;
        let failed = prs
            .iter()
            .filter(|pr| queued(pr, &labels.failed))
            .map(|pr| PullRequest::from_node(pr, r))
            .collect::<Result<_>>()?;
        let missing_labels = [
            ("trigger", &labels.trigger),
            ("priority", &labels.priority),
            ("failed", &labels.failed),
        ]
        .into_iter()
        .filter(|(alias, _)| r[alias].is_null())
        .map(|(_, name)| name.clone())
        .collect();
        Ok(RepoSnapshot {
            id: r["id"].as_str().context("repository.id")?.to_owned(),
            default_branch: r["defaultBranchRef"]["name"]
                .as_str()
                .context("default branch")?
                .to_owned(),
            trunk_sha: r["defaultBranchRef"]["target"]["oid"]
                .as_str()
                .context("trunk sha")?
                .to_owned(),
            merge_method: r["viewerDefaultMergeMethod"]
                .as_str()
                .unwrap_or("MERGE")
                .to_lowercase(),
            merge_methods: [
                ("squash", "squashMergeAllowed"),
                ("rebase", "rebaseMergeAllowed"),
                ("merge", "mergeCommitAllowed"),
            ]
            .into_iter()
            .filter(|(_, field)| r[*field].as_bool().unwrap_or(true))
            .map(|(method, _)| method.to_owned())
            .collect(),
            labeled,
            failed,
            missing_labels,
        })
    }
}

impl PullRequest {
    /// A PR node, as `pull_request_node` returns it, with the code owners of the repository, as
    /// `snapshot_parts` returns it.
    pub fn from_node(node: &Value, repository: &Value) -> Result<Self> {
        let mut pr: PullRequest = serde_json::from_value(node.clone())?;
        pr.check_code_owners(CodeOwners::from_repository(repository).as_ref());
        Ok(pr)
    }
}

/// Whether a PR node is open with the trigger label: in the snapshot.
pub fn queued(pr: &Value, trigger: &str) -> bool {
    pr["state"] == "OPEN"
        && pr["labels"]["nodes"]
            .as_array()
            .is_some_and(|l| l.iter().any(|l| l["name"] == trigger))
}

impl Installation {
    pub async fn snapshot(&self, repo: &RepoName, labels: &Labels) -> Result<RepoSnapshot> {
        let parts = self.snapshot_parts(repo, labels).await?;
        RepoSnapshot::from_parts(&parts.repository, &parts.prs, labels)
    }

    pub async fn snapshot_parts(&self, repo: &RepoName, labels: &Labels) -> Result<SnapshotParts> {
        let query = format!(
            "query($owner: String!, $name: String!, $label: String!, $priority: String!, $failed: String!, $page: Int!, $after: String) {{
              repository(owner: $owner, name: $name) {{
                id
                trigger: label(name: $label) {{ name }}
                priority: label(name: $priority) {{ name }}
                failed: label(name: $failed) {{ name }}
                viewerDefaultMergeMethod
                squashMergeAllowed
                rebaseMergeAllowed
                mergeCommitAllowed
                defaultBranchRef {{ name target {{ oid }} }}
                {code_owners}
                pullRequests(states: OPEN, labels: [$label], first: $page, after: $after, orderBy: {{ field: CREATED_AT, direction: ASC }}) {{
                  nodes {{ {PR_FIELDS} }}
                  pageInfo {{ hasNextPage endCursor }}
                }}
              }}
            }}",
            code_owners = codeowners::FIELDS,
        );
        // The labeled PRs come a page at a time. The rest of the repo is the same on every page:
        // the first page's.
        let (repository, mut prs, mut after) = self
            .snapshot_page(repo, labels, &query, Value::Null)
            .await?;
        while let Some(cursor) = after {
            let (_, page, next) = self.snapshot_page(repo, labels, &query, cursor).await?;
            prs.extend(page);
            after = next;
        }
        // Read the failed-label connection independently, including every page.
        let failed_query = query.replace("labels: [$label]", "labels: [$failed]");
        let (_, failed, mut after) = self
            .snapshot_page(repo, labels, &failed_query, Value::Null)
            .await?;
        prs.extend(failed);
        while let Some(cursor) = after {
            let (_, page, next) = self
                .snapshot_page(repo, labels, &failed_query, cursor)
                .await?;
            prs.extend(page);
            after = next;
        }
        prs.sort_by_key(|pr| pr["number"].as_u64());
        prs.dedup_by_key(|pr| pr["number"].as_u64());
        for pr in &mut prs {
            self.complete_review_threads(repo, pr).await?;
        }
        Ok(SnapshotParts { repository, prs })
    }

    /// The page of `query` after `after`: the repository without its PRs, the PR nodes, and the
    /// cursor of the next page, if there is one.
    async fn snapshot_page(
        &self,
        repo: &RepoName,
        labels: &Labels,
        query: &str,
        after: Value,
    ) -> Result<(Value, Vec<Value>, Option<Value>)> {
        let mut data: Value = self
            .graphql(
                "snapshot",
                query,
                json!({
                    "owner": repo.owner,
                    "name": repo.name,
                    "label": labels.trigger,
                    "priority": labels.priority,
                    "failed": labels.failed,
                    "page": SNAPSHOT_PAGE,
                    "after": after,
                }),
            )
            .await?;
        let mut repository = data["repository"].take();
        let page = repository
            .as_object_mut()
            .and_then(|r| r.remove("pullRequests"))
            .context("repository.pullRequests")?;
        let prs = page["nodes"].as_array().cloned().unwrap_or_default();
        let next = &page["pageInfo"];
        let more = next["hasNextPage"] == true && !next["endCursor"].is_null();
        let after = more.then(|| next["endCursor"].clone());
        Ok((repository, prs, after))
    }

    /// A PR, as the snapshot reads it, whatever its state and labels.
    pub async fn pull_request_node(&self, repo: &RepoName, number: PrNumber) -> Result<Value> {
        let query = format!(
            "query($owner: String!, $name: String!, $number: Int!) {{
              repository(owner: $owner, name: $name) {{ pullRequest(number: $number) {{ {PR_FIELDS} }} }}
            }}"
        );
        let mut data: Value = self
            .graphql(
                "pull request node",
                &query,
                json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        let mut pr = data["repository"]["pullRequest"].take();
        anyhow::ensure!(pr.is_object(), "no PR #{number} in {repo}");
        self.complete_review_threads(repo, &mut pr).await?;
        Ok(pr)
    }

    pub async fn pull_request(&self, repo: &RepoName, number: PrNumber) -> Result<PullRequest> {
        let query = format!(
            "query($owner: String!, $name: String!, $number: Int!) {{
              repository(owner: $owner, name: $name) {{
                pullRequest(number: $number) {{ {PR_FIELDS} }}
                {code_owners}
              }}
            }}",
            code_owners = codeowners::FIELDS,
        );
        let mut data: Value = self
            .graphql(
                "pull request",
                &query,
                json!({ "owner": repo.owner, "name": repo.name, "number": number }),
            )
            .await?;
        let r = &mut data["repository"];
        let mut pr = r["pullRequest"].take();
        self.complete_review_threads(repo, &mut pr).await?;
        PullRequest::from_node(&pr, r)
    }

    /// Count from a fresh read, since a snapshot can predate a newly posted thread.
    pub async fn unresolved_threads(&self, repo: &RepoName, number: PrNumber) -> Result<u32> {
        let mut pr = self.review_thread_page(repo, number, None).await?;
        self.complete_review_threads(repo, &mut pr).await?;
        Ok(unresolved(&pr["reviewThreads"])?)
    }

    /// Keep every thread in the PR node so cached reads count the same threads as fresh ones.
    async fn complete_review_threads(&self, repo: &RepoName, pr: &mut Value) -> Result<()> {
        let number = pr["number"].as_u64().context("pullRequest.number")?;
        let threads = &mut pr["reviewThreads"];
        while threads["pageInfo"]["hasNextPage"]
            .as_bool()
            .context("reviewThreads.pageInfo.hasNextPage")?
        {
            let cursor = threads["pageInfo"]["endCursor"]
                .as_str()
                .context("reviewThreads.pageInfo.endCursor")?;
            let mut next = self.review_thread_page(repo, number, Some(cursor)).await?;
            let page = &mut next["reviewThreads"];
            anyhow::ensure!(
                page["pageInfo"]["hasNextPage"] != true || page["pageInfo"]["endCursor"] != cursor,
                "review thread cursor did not advance"
            );
            threads["nodes"]
                .as_array_mut()
                .context("reviewThreads.nodes")?
                .append(
                    page["nodes"]
                        .as_array_mut()
                        .context("reviewThreads.nodes")?,
                );
            threads["pageInfo"] = page["pageInfo"].take();
        }
        Ok(())
    }

    async fn review_thread_page(
        &self,
        repo: &RepoName,
        number: PrNumber,
        after: Option<&str>,
    ) -> Result<Value> {
        let mut data: Value = self
            .graphql(
                "unresolved threads",
                "query($owner: String!, $name: String!, $number: Int!, $after: String) {
                  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
                    number reviewThreads(first: 100, after: $after) {
                      nodes { isResolved } pageInfo { hasNextPage endCursor }
                    } } }
                }",
                json!({ "owner": repo.owner, "name": repo.name, "number": number, "after": after }),
            )
            .await?;
        Ok(data["repository"]["pullRequest"].take())
    }

    /// The open PRs of the stack, bottom to top. Its merged layers are left out.
    pub async fn stack_layers(&self, repo: &RepoName, stack: PrNumber) -> Result<Vec<PrNumber>> {
        let r: Value = self
            .rest(Method::GET, &format!("/repos/{repo}/stacks/{stack}"), None)
            .await?;
        Ok(r["pull_requests"]
            .as_array()
            .context("stack pull_requests")?
            .iter()
            .filter(|p| p["state"] == "open")
            .filter_map(|p| p["number"].as_u64())
            .collect())
    }

    /// Whether `label` queues the PR: it is on the PR, or on any open layer of its stack, which
    /// the label on one layer queues whole.
    pub async fn labeled_for_queue(
        &self,
        repo: &RepoName,
        pr: &PullRequest,
        label: &str,
    ) -> Result<bool> {
        if pr.has_label(label) {
            return Ok(true);
        }
        let Some(stack) = &pr.stack else {
            return Ok(false);
        };
        for n in self.stack_layers(repo, stack.number).await? {
            if n != pr.number && self.pull_request(repo, n).await?.has_label(label) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub async fn branch_sha(&self, repo: &RepoName, branch: &str) -> Result<String> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!("/repos/{repo}/git/ref/heads/{}", ref_path(branch)),
                None,
            )
            .await?;
        Ok(r["object"]["sha"].as_str().context("ref sha")?.to_owned())
    }

    /// The head of PR `number`, from its `refs/pull/<n>/head`: where a fork PR's head shows in
    /// the base repo.
    pub async fn pull_head(&self, repo: &RepoName, number: PrNumber) -> Result<String> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!("/repos/{repo}/git/ref/pull/{number}/head"),
                None,
            )
            .await?;
        Ok(r["object"]["sha"].as_str().context("ref sha")?.to_owned())
    }

    /// Whether `head` lacks commits of `base`: it needs a rebase onto it.
    pub async fn behind(&self, repo: &RepoName, base: &str, head: &str) -> Result<bool> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!(
                    "/repos/{repo}/compare/{}...{}",
                    ref_path(base),
                    ref_path(head)
                ),
                None,
            )
            .await?;
        Ok(r["behind_by"].as_u64().context("behind_by")? > 0)
    }

    /// What `head` changes since it left `base`, as an id that a restack keeps: two heads
    /// with the same id change the same lines the same way. `None` when GitHub does not show
    /// the whole diff.
    pub async fn diff_id(&self, repo: &RepoName, base: &str, head: &str) -> Result<Option<String>> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!(
                    "/repos/{repo}/compare/{}...{}",
                    ref_path(base),
                    ref_path(head)
                ),
                None,
            )
            .await?;
        Ok(diff_id_of(&r))
    }

    /// How many files `head` changes since it left `base`, at most the `COMPARE_FILES` GitHub
    /// lists.
    pub async fn files_changed(&self, repo: &RepoName, base: &str, head: &str) -> Result<u64> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!(
                    "/repos/{repo}/compare/{}...{}",
                    ref_path(base),
                    ref_path(head)
                ),
                None,
            )
            .await?;
        Ok(r["files"].as_array().context("files")?.len() as u64)
    }

    /// The commits `head` has since it left `base`, oldest first. `None` when they are not one
    /// line of commits, as a merge makes, or GitHub may list only some of them.
    pub async fn commits(
        &self,
        repo: &RepoName,
        base: &str,
        head: &str,
    ) -> Result<Option<Vec<String>>> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!(
                    "/repos/{repo}/compare/{}...{}",
                    ref_path(base),
                    ref_path(head)
                ),
                None,
            )
            .await?;
        Ok(commits_of(&r))
    }

    /// Whether workflow runs on `sha` wait for a maintainer to approve them, as GitHub has a
    /// fork PR's from an outside contributor.
    pub async fn awaiting_approval(&self, repo: &RepoName, sha: &str) -> Result<bool> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!(
                    "/repos/{repo}/actions/runs?head_sha={sha}&status=action_required&per_page=1"
                ),
                None,
            )
            .await?;
        Ok(r["total_count"].as_u64().unwrap_or(0) > 0)
    }

    /// Whether PR `number` changes a file under `dir`.
    pub async fn changes_under(
        &self,
        repo: &RepoName,
        number: PrNumber,
        dir: &str,
    ) -> Result<bool> {
        // GitHub lists at most 3000 files, 100 a page.
        for page in 1..=30 {
            let files: Value = self
                .rest(
                    Method::GET,
                    &format!("/repos/{repo}/pulls/{number}/files?per_page=100&page={page}"),
                    None,
                )
                .await?;
            let files = files.as_array().context("PR files")?;
            let under = |f: &Value| {
                [&f["filename"], &f["previous_filename"]]
                    .iter()
                    .any(|n| n.as_str().is_some_and(|n| n.starts_with(dir)))
            };
            if files.iter().any(under) {
                return Ok(true);
            }
            if files.len() < 100 {
                break;
            }
        }
        Ok(false)
    }

    /// Creates `name`, a full ref outside `refs/heads/`, so that no workflow runs on it.
    pub async fn create_ref(&self, repo: &RepoName, name: &str, sha: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/git/refs"),
                Some(json!({ "ref": name, "sha": sha })),
            )
            .await?;
        Ok(())
    }

    /// Deletes the full ref `name`, if it is there. A [`DeleteRefused`] when GitHub will not.
    pub async fn delete_ref(&self, repo: &RepoName, name: &str) -> Result<()> {
        let name = name.strip_prefix("refs/").context("a full ref")?;
        let res = self
            .request(
                Method::DELETE,
                &format!("/repos/{repo}/git/refs/{}", ref_path(name)),
                None,
            )
            .await?;
        if !res.status.is_success() && !ref_gone(&res) {
            let why = format!("{name}: {} {}", res.status, res.body);
            if res.status.is_client_error() {
                return Err(DeleteRefused(why).into());
            }
            anyhow::bail!("delete ref {why}");
        }
        Ok(())
    }

    pub async fn create_blob(&self, repo: &RepoName, content: &[u8]) -> Result<String> {
        let content = base64::engine::general_purpose::STANDARD.encode(content);
        let r: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/git/blobs"),
                Some(json!({ "content": content, "encoding": "base64" })),
            )
            .await?;
        Ok(r["sha"].as_str().context("blob sha")?.to_owned())
    }

    /// `base_tree` with `entries` applied. No entries, as for an empty commit, is `base_tree`:
    /// GitHub answers a tree with none "Invalid tree info". When GitHub times out on a tree
    /// with many entries, as it says to, the tree is built incrementally: each half of the
    /// entries on top of the tree the half before made.
    pub async fn create_tree(
        &self,
        repo: &RepoName,
        base_tree: &str,
        entries: &[TreeEntry],
    ) -> Result<String> {
        let mut tree = base_tree.to_owned();
        let mut chunks = vec![entries];
        while let Some(chunk) = chunks.pop() {
            if chunk.is_empty() {
                continue;
            }
            let path = format!("/repos/{repo}/git/trees");
            let body = json!({ "base_tree": tree, "tree": chunk });
            let res = self.request(Method::POST, &path, Some(body)).await?;
            if res.status.is_success() {
                tree = res.body["sha"].as_str().context("tree sha")?.to_owned();
            } else if timed_out(&res) && chunk.len() > 1 {
                let (first, rest) = chunk.split_at(chunk.len() / 2);
                chunks.push(rest);
                chunks.push(first);
            } else {
                anyhow::bail!("POST {path}: {} {}", res.status, res.body);
            }
        }
        Ok(tree)
    }

    /// Creates a commit with no author or committer, so GitHub signs it as the App's bot.
    pub async fn create_commit(
        &self,
        repo: &RepoName,
        message: &str,
        tree: &str,
        parent: &str,
    ) -> Result<String> {
        self.create_commit_of(repo, message, tree, &[parent]).await
    }

    /// `create_commit` with each of `parents`, the first parent first: a merge commit.
    pub async fn create_commit_of(
        &self,
        repo: &RepoName,
        message: &str,
        tree: &str,
        parents: &[&str],
    ) -> Result<String> {
        let r: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/git/commits"),
                Some(json!({ "message": message, "tree": tree, "parents": parents })),
            )
            .await?;
        Ok(r["sha"].as_str().context("commit sha")?.to_owned())
    }

    /// Moves `branch` from `before` to `after`. It fails if the branch is not at `before`.
    pub async fn force_update_branch(
        &self,
        repo_id: &str,
        branch: &str,
        before: &str,
        after: &str,
    ) -> Result<()> {
        let force = BranchMove {
            branch,
            before,
            after,
            force: true,
        };
        self.update_branches(repo_id, &[force]).await
    }

    /// Makes each move, all or none: `updateRefs` is atomic. It fails if a branch is not at its
    /// `before`, also one whose `after` is the same.
    pub async fn update_branches(&self, repo_id: &str, moves: &[BranchMove<'_>]) -> Result<()> {
        let query = "mutation($repo: ID!, $updates: [RefUpdate!]!) {
            updateRefs(input: { repositoryId: $repo, refUpdates: $updates }) { clientMutationId }
        }";
        let updates: Vec<Value> = moves.iter().map(BranchMove::ref_update).collect();
        let _: Value = self
            .graphql(
                "update refs",
                query,
                json!({ "repo": repo_id, "updates": updates }),
            )
            .await?;
        Ok(())
    }

    pub async fn create_branch(&self, repo: &RepoName, branch: &str, sha: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/git/refs"),
                Some(json!({ "ref": format!("refs/heads/{branch}"), "sha": sha })),
            )
            .await?;
        Ok(())
    }

    /// Moves `branch` forward to `sha`, a commit it leads to: a push, so a PR it heads runs its
    /// workflows again.
    pub async fn fast_forward_branch(
        &self,
        repo: &RepoName,
        branch: &str,
        sha: &str,
    ) -> Result<()> {
        let _: Value = self
            .rest(
                Method::PATCH,
                &format!("/repos/{repo}/git/refs/heads/{}", ref_path(branch)),
                Some(json!({ "sha": sha, "force": false })),
            )
            .await?;
        Ok(())
    }

    /// Deletes `branch`, if it is there. GitHub closes the PRs it heads. A [`DeleteRefused`] when
    /// GitHub will not.
    pub async fn delete_branch(&self, repo: &RepoName, branch: &str) -> Result<()> {
        let res = self
            .request(
                Method::DELETE,
                &format!("/repos/{repo}/git/refs/heads/{}", ref_path(branch)),
                None,
            )
            .await?;
        if !res.status.is_success() && !ref_gone(&res) {
            let why = format!("{branch}: {} {}", res.status, res.body);
            if res.status.is_client_error() {
                return Err(DeleteRefused(why).into());
            }
            anyhow::bail!("delete branch {why}");
        }
        Ok(())
    }

    /// Merges `head` into `branch` on GitHub, with a merge commit. `None` when they conflict,
    /// or when `branch` already has `head`.
    pub async fn merge_into_branch(
        &self,
        repo: &RepoName,
        branch: &str,
        head: &str,
        message: &str,
    ) -> Result<Option<BranchMerge>> {
        let res = self
            .request(
                Method::POST,
                &format!("/repos/{repo}/merges"),
                Some(json!({ "base": branch, "head": head, "commit_message": message })),
            )
            .await?;
        match res.status {
            StatusCode::CREATED => Ok(Some(BranchMerge {
                sha: res.body["sha"].as_str().context("merge sha")?.to_owned(),
                tree: res.body["commit"]["tree"]["sha"]
                    .as_str()
                    .context("merge tree")?
                    .to_owned(),
            })),
            StatusCode::CONFLICT | StatusCode::NO_CONTENT => Ok(None),
            s => anyhow::bail!("merge {head} into {branch}: {s} {}", res.body),
        }
    }

    pub async fn open_draft_pr(
        &self,
        repo: &RepoName,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<PrNumber> {
        self.create_pr(repo, head, base, title, body, true).await
    }

    /// Opens a PR, ready for review, from `head` in the same repo.
    pub async fn open_pr(
        &self,
        repo: &RepoName,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
    ) -> Result<PrNumber> {
        self.create_pr(repo, head, base, title, body, false).await
    }

    async fn create_pr(
        &self,
        repo: &RepoName,
        head: &str,
        base: &str,
        title: &str,
        body: &str,
        draft: bool,
    ) -> Result<PrNumber> {
        let r: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/pulls"),
                Some(json!({ "head": head, "base": base, "title": title, "body": body, "draft": draft })),
            )
            .await?;
        r["number"].as_u64().context("PR number")
    }

    /// The messages of every commit on PR `number`, oldest first.
    pub async fn commit_messages(&self, repo: &RepoName, number: PrNumber) -> Result<Vec<String>> {
        let query = "query($owner: String!, $name: String!, $number: Int!, $after: String) {
            repository(owner: $owner, name: $name) {
              pullRequest(number: $number) {
                commits(first: 100, after: $after) {
                  pageInfo { hasNextPage endCursor }
                  nodes { commit { message } }
                }
              }
            }
        }";
        let mut messages = Vec::new();
        let mut after = Value::Null;
        loop {
            let vars =
                json!({ "owner": repo.owner, "name": repo.name, "number": number, "after": after });
            let data: Value = self.graphql("commit_messages", query, vars).await?;
            let commits = &data["repository"]["pullRequest"]["commits"];
            let nodes = commits["nodes"].as_array().context("the PR's commits")?;
            messages.extend(
                nodes
                    .iter()
                    .filter_map(|n| n["commit"]["message"].as_str().map(str::to_owned)),
            );
            if commits["pageInfo"]["hasNextPage"].as_bool() != Some(true) {
                return Ok(messages);
            }
            after = commits["pageInfo"]["endCursor"].clone();
        }
    }

    /// The PR's description as GitHub has it now, uncached.
    pub async fn pr_body(&self, repo: &RepoName, number: PrNumber) -> Result<String> {
        let r: Value = self
            .rest(Method::GET, &format!("/repos/{repo}/pulls/{number}"), None)
            .await?;
        Ok(r["body"].as_str().unwrap_or_default().to_owned())
    }

    pub async fn set_body(&self, repo: &RepoName, number: PrNumber, body: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::PATCH,
                &format!("/repos/{repo}/pulls/{number}"),
                Some(json!({ "body": body })),
            )
            .await?;
        Ok(())
    }

    pub async fn set_title(&self, repo: &RepoName, number: PrNumber, title: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::PATCH,
                &format!("/repos/{repo}/pulls/{number}"),
                Some(json!({ "title": title })),
            )
            .await?;
        Ok(())
    }

    pub async fn commit_tree(&self, repo: &RepoName, sha: &str) -> Result<String> {
        let r: Value = self
            .rest(
                Method::GET,
                &format!("/repos/{repo}/git/commits/{sha}"),
                None,
            )
            .await?;
        Ok(r["tree"]["sha"].as_str().context("commit tree")?.to_owned())
    }

    /// Merges the PR through the asynchronous merge API, the only one GitHub offers for a stacked
    /// PR: for one, it merges every layer up to `number`, or none. Waits for the result. A merge
    /// already pending for the PR, from before a restart, is waited for rather than requested
    /// again.
    pub async fn merge(
        &self,
        repo: &RepoName,
        number: PrNumber,
        sha: &str,
        method: &str,
    ) -> Result<MergeOutcome> {
        let outcome = self.request_merge(repo, number, sha, method).await;
        if let Ok(MergeOutcome::Merged { .. }) = outcome {
            return outcome;
        }
        // A merge can go through though GitHub says otherwise: a reply lost in a 502, a retry that
        // found it merged already, or a merge GitHub reported failed after it applied.
        match self.merged_as(repo, number, sha).await? {
            Some(sha) => Ok(MergeOutcome::Merged { sha }),
            None => outcome,
        }
    }

    /// What GitHub answers the merge, once it has finished.
    async fn request_merge(
        &self,
        repo: &RepoName,
        number: PrNumber,
        sha: &str,
        method: &str,
    ) -> Result<MergeOutcome> {
        let res = self
            .request(
                Method::PUT,
                &format!("/repos/{repo}/pulls/{number}/merge-async"),
                Some(json!({ "sha": sha, "merge_method": method, "merge_action": "direct_merge" })),
            )
            .await?;
        let mut result = match res.status {
            StatusCode::OK | StatusCode::ACCEPTED | StatusCode::CONFLICT => res.body,
            StatusCode::BAD_REQUEST
            | StatusCode::METHOD_NOT_ALLOWED
            | StatusCode::UNPROCESSABLE_ENTITY => {
                return Ok(MergeOutcome::Rejected(rejection(&res.body)));
            }
            s => anyhow::bail!("merge #{number}: {s} {}", res.body),
        };
        loop {
            match result["status"].as_str() {
                Some("merged") => {
                    let sha = match result["details"]["sha"].as_str() {
                        Some(sha) => sha.to_owned(),
                        // Merged before this request: the PR has its merge commit.
                        None => self.merge_commit(repo, number).await?,
                    };
                    return Ok(MergeOutcome::Merged { sha });
                }
                Some("failed") => return Ok(MergeOutcome::Rejected(rejection(&result))),
                // `direct_merge` never queues, so this is not a merge MergeLoop asked for.
                Some("enqueued") => {
                    return Ok(MergeOutcome::Rejected(
                        "the PR is in GitHub's merge queue".into(),
                    ));
                }
                Some("pending") => {}
                _ => anyhow::bail!("merge #{number}: unexpected result {result}"),
            }
            let uuid = result["details"]["uuid"]
                .as_str()
                .context("pending merge uuid")?
                .to_owned();
            tokio::time::sleep(MERGE_POLL).await;
            result = self
                .rest(
                    Method::GET,
                    &format!("/repos/{repo}/pulls/{number}/merge-async/{uuid}"),
                    None,
                )
                .await?;
        }
    }

    async fn merge_commit(&self, repo: &RepoName, number: PrNumber) -> Result<String> {
        let pr: Value = self
            .rest(Method::GET, &format!("/repos/{repo}/pulls/{number}"), None)
            .await?;
        Ok(pr["merge_commit_sha"]
            .as_str()
            .context("merge commit")?
            .to_owned())
    }

    /// Whether the PR is `OPEN`, `CLOSED` or `MERGED`, as GraphQL names them: one cheap read.
    pub async fn pull_state(&self, repo: &RepoName, number: PrNumber) -> Result<&'static str> {
        let pr: Value = self
            .rest(Method::GET, &format!("/repos/{repo}/pulls/{number}"), None)
            .await?;
        Ok(match (pr["merged_at"].is_null(), pr["state"].as_str()) {
            (false, _) => "MERGED",
            (true, Some("closed")) => "CLOSED",
            (true, _) => "OPEN",
        })
    }

    /// The merge commit of the PR, if it merged at `head`.
    pub async fn merged_as(
        &self,
        repo: &RepoName,
        number: PrNumber,
        head: &str,
    ) -> Result<Option<String>> {
        let pr: Value = self
            .rest(Method::GET, &format!("/repos/{repo}/pulls/{number}"), None)
            .await?;
        Ok((pr["merged"] == true && pr["head"]["sha"] == head)
            .then(|| pr["merge_commit_sha"].as_str().map(str::to_owned))
            .flatten())
    }

    /// Creates the label, unless the repo already has it.
    pub async fn create_label(&self, repo: &RepoName, label: &LabelSpec<'_>) -> Result<()> {
        let res = self
            .request(
                Method::POST,
                &format!("/repos/{repo}/labels"),
                Some(json!({
                    "name": label.name,
                    "color": label.color,
                    "description": label.description,
                })),
            )
            .await?;
        let exists = res.status == StatusCode::UNPROCESSABLE_ENTITY
            && res.body["errors"][0]["code"] == "already_exists";
        if !res.status.is_success() && !exists {
            anyhow::bail!("create label {}: {} {}", label.name, res.status, res.body);
        }
        Ok(())
    }

    pub async fn add_label(&self, repo: &RepoName, number: PrNumber, label: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/issues/{number}/labels"),
                Some(json!({ "labels": [label] })),
            )
            .await?;
        Ok(())
    }

    pub async fn remove_label(&self, repo: &RepoName, number: PrNumber, label: &str) -> Result<()> {
        let res = self
            .request(
                Method::DELETE,
                &format!(
                    "/repos/{repo}/issues/{number}/labels/{}",
                    percent_encode(label)
                ),
                None,
            )
            .await?;
        if !res.status.is_success() && res.status != StatusCode::NOT_FOUND {
            anyhow::bail!(
                "remove label {label} from #{number}: {} {}",
                res.status,
                res.body
            );
        }
        Ok(())
    }

    /// Approves the PR at `head` as the App, with `body`.
    pub async fn approve(
        &self,
        repo: &RepoName,
        number: PrNumber,
        head: &str,
        body: &str,
    ) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/pulls/{number}/reviews"),
                Some(json!({ "commit_id": head, "event": "APPROVE", "body": body })),
            )
            .await?;
        Ok(())
    }

    /// Posts a review of `head` with `verdict`: its body, and a thread for each comment. A
    /// request for changes GitHub turns down, on a PR the App opened, goes as a comment. A
    /// comment GitHub turns down, on a line outside the diff, goes in the body.
    pub async fn review_lines(
        &self,
        repo: &RepoName,
        number: PrNumber,
        head: &str,
        verdict: Verdict,
        body: &str,
        comments: &[ThreadComment],
    ) -> Result<()> {
        let path = format!("/repos/{repo}/pulls/{number}/reviews");
        let lines: Vec<Value> = comments
            .iter()
            .map(|c| match c.line {
                Some(line) => {
                    json!({ "path": c.path, "line": line, "side": "RIGHT", "body": c.body })
                }
                None => json!({ "path": c.path, "subject_type": "file", "body": c.body }),
            })
            .collect();
        let event = |v: Verdict| match v {
            Verdict::Approve => "APPROVE",
            Verdict::RequestChanges => "REQUEST_CHANGES",
            Verdict::Comment => "COMMENT",
        };
        let all = with_comments(body, comments);
        let mut tries = vec![(verdict, json!(lines), body)];
        if !comments.is_empty() {
            tries.push((verdict, json!([]), all.as_str()));
        }
        if verdict != Verdict::Comment {
            tries.push((Verdict::Comment, json!(lines), body));
            if !comments.is_empty() {
                tries.push((Verdict::Comment, json!([]), all.as_str()));
            }
        }
        let mut last = None;
        for (v, lines, body) in tries {
            let review =
                json!({ "commit_id": head, "event": event(v), "body": body, "comments": lines });
            let res = self.request(Method::POST, &path, Some(review)).await?;
            if res.status.is_success() {
                return Ok(());
            }
            if res.status != StatusCode::UNPROCESSABLE_ENTITY {
                anyhow::bail!("POST {path}: {} {}", res.status, res.body);
            }
            last = Some(format!("POST {path}: {} {}", res.status, res.body));
        }
        anyhow::bail!("{}", last.unwrap_or_default())
    }

    /// Dismisses each request for changes on the PR whose body holds one of `marks`: MergeLoop's
    /// own, once what it sent back no longer holds. How many it dismissed.
    pub async fn dismiss_reviews_marked(
        &self,
        repo: &RepoName,
        number: PrNumber,
        marks: &[&str],
        message: &str,
    ) -> Result<usize> {
        #[derive(Deserialize)]
        struct Review {
            id: u64,
            state: String,
            #[serde(default)]
            body: String,
        }
        let mut dismissed = 0;
        for page in 1.. {
            let reviews: Vec<Review> = self
                .rest(
                    Method::GET,
                    &format!("/repos/{repo}/pulls/{number}/reviews?per_page=100&page={page}"),
                    None,
                )
                .await?;
            for r in reviews.iter().filter(|r| {
                r.state == "CHANGES_REQUESTED" && marks.iter().any(|m| r.body.contains(m))
            }) {
                let _: Value = self
                    .rest(
                        Method::PUT,
                        &format!("/repos/{repo}/pulls/{number}/reviews/{}/dismissals", r.id),
                        Some(json!({ "message": message, "event": "DISMISS" })),
                    )
                    .await?;
                dismissed += 1;
            }
            if reviews.len() < 100 {
                break;
            }
        }
        Ok(dismissed)
    }

    /// The PR's review threads that start with a comment holding one of `marks`, up to 100:
    /// MergeLoop's own, as its reviews post them.
    pub async fn threads_marked(
        &self,
        repo: &RepoName,
        number: PrNumber,
        marks: &[&str],
    ) -> Result<Vec<ReviewThread>> {
        #[derive(Deserialize)]
        struct Data {
            repository: Repo,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Repo {
            pull_request: Pr,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Pr {
            review_threads: Nodes<Thread>,
        }
        #[derive(Deserialize)]
        struct Nodes<T> {
            nodes: Vec<T>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Thread {
            id: String,
            is_resolved: bool,
            resolved_by: Option<Author>,
            first: Nodes<Comment>,
            last: Nodes<Comment>,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Comment {
            database_id: u64,
            body: String,
            author: Option<Author>,
        }
        #[derive(Deserialize)]
        struct Author {
            login: String,
        }
        let data: Data = self
            .graphql(
                "review threads",
                THREADS,
                json!({
                    "owner": repo.owner, "name": repo.name, "number": number,
                }),
            )
            .await?;
        Ok(data
            .repository
            .pull_request
            .review_threads
            .nodes
            .into_iter()
            .filter_map(|t| {
                let first = t.first.nodes.into_iter().next()?;
                if !marks.iter().any(|m| first.body.contains(m)) {
                    return None;
                }
                let last = t.last.nodes.into_iter().next();
                let reply = last
                    .filter(|l| l.database_id != first.database_id)
                    .map(|l| (l.author.map(|a| a.login).unwrap_or_default(), l.body));
                Some(ReviewThread {
                    id: t.id,
                    resolved: t.is_resolved,
                    resolved_by: t.resolved_by.map(|a| a.login),
                    comment_id: first.database_id,
                    body: first.body,
                    reply,
                })
            })
            .collect())
    }

    /// Replies in the thread a review comment starts.
    pub async fn reply_in_thread(
        &self,
        repo: &RepoName,
        number: PrNumber,
        comment_id: u64,
        body: &str,
    ) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/pulls/{number}/comments/{comment_id}/replies"),
                Some(json!({ "body": fit_comment(body) })),
            )
            .await?;
        Ok(())
    }

    /// Resolves a review thread, or opens it again.
    pub async fn resolve_thread(&self, id: &str, resolved: bool) -> Result<()> {
        let mutation = match resolved {
            true => {
                "mutation($id: ID!) { resolveReviewThread(input: { threadId: $id }) { thread { id } } }"
            }
            false => {
                "mutation($id: ID!) { unresolveReviewThread(input: { threadId: $id }) { thread { id } } }"
            }
        };
        let _: Value = self
            .graphql("resolve thread", mutation, json!({ "id": id }))
            .await?;
        Ok(())
    }

    /// Asks these users, and teams as `org/team`, to review the PR. GitHub skips the PR's
    /// author.
    pub async fn request_reviewers(
        &self,
        repo: &RepoName,
        number: PrNumber,
        asked: &[String],
    ) -> Result<()> {
        if asked.is_empty() {
            return Ok(());
        }
        let (teams, users): (Vec<&String>, Vec<&String>) =
            asked.iter().partition(|a| a.contains('/'));
        let teams: Vec<&str> = teams
            .iter()
            .filter_map(|t| t.split_once('/').map(|(_, slug)| slug))
            .collect();
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/pulls/{number}/requested_reviewers"),
                Some(json!({ "reviewers": users, "team_reviewers": teams })),
            )
            .await?;
        Ok(())
    }

    /// Comments on the PR as the App.
    pub async fn comment(&self, repo: &RepoName, number: PrNumber, body: &str) -> Result<()> {
        let _: Value = self
            .rest(
                Method::POST,
                &format!("/repos/{repo}/issues/{number}/comments"),
                Some(json!({ "body": body })),
            )
            .await?;
        Ok(())
    }

    /// Whether `login` may push to the repo: GitHub's `write` or `admin`, which `maintain`
    /// reads as. Someone who is no collaborator may not.
    pub async fn can_write(&self, repo: &RepoName, login: &str) -> Result<bool> {
        let path = format!("/repos/{repo}/collaborators/{login}/permission");
        let res = self.request(Method::GET, &path, None).await?;
        if res.status == StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !res.status.is_success() {
            anyhow::bail!("GET {path}: {} {}", res.status, res.body);
        }
        Ok(matches!(
            res.body["permission"].as_str(),
            Some("write" | "admin")
        ))
    }

    /// Writes the status comment: edits the one MergeLoop posted before, or posts it.
    pub async fn sticky_comment(
        &self,
        repo: &RepoName,
        number: PrNumber,
        body: &str,
    ) -> Result<()> {
        let body = format!("{STICKY_MARKER}\n{body}");
        // Page by page, oldest first, until ours: a busy PR has more than a page.
        let mut mine = None;
        for page in 1.. {
            let comments: Vec<Value> = self
                .rest(
                    Method::GET,
                    &format!("/repos/{repo}/issues/{number}/comments?per_page=100&page={page}"),
                    None,
                )
                .await?;
            mine = comments
                .iter()
                .find(|c| {
                    c["user"]["type"] == "Bot"
                        && c["body"].as_str().is_some_and(|b| {
                            b.starts_with(STICKY_MARKER) || b.starts_with(LEGACY_STICKY_MARKER)
                        })
                })
                .and_then(|c| c["id"].as_u64());
            if mine.is_some() || comments.len() < 100 {
                break;
            }
        }
        match mine {
            Some(id) => {
                let _: Value = self
                    .rest(
                        Method::PATCH,
                        &format!("/repos/{repo}/issues/comments/{id}"),
                        Some(json!({ "body": body })),
                    )
                    .await?;
            }
            None => {
                let _: Value = self
                    .rest(
                        Method::POST,
                        &format!("/repos/{repo}/issues/{number}/comments"),
                        Some(json!({ "body": body })),
                    )
                    .await?;
            }
        }
        Ok(())
    }
}

/// The most files GitHub's compare lists: a diff with this many may have more.
const COMPARE_FILES: usize = 300;

/// The id of a compare's diff, from each file's name and patch. A hunk's line numbers are left
/// out, as the layers below a stack layer move its lines without changing them. `None` when a
/// file is too large for a patch, or the compare may list only some files.
fn diff_id_of(compare: &Value) -> Option<String> {
    use sha2::{Digest, Sha256};
    let files = compare["files"].as_array()?;
    if files.len() >= COMPARE_FILES {
        return None;
    }
    let mut hash = Sha256::new();
    for f in files {
        let patch = f["patch"].as_str();
        // A text file too large to show has lines changed and no patch. A binary file, or a
        // rename alone, has none: its content at the head stands for it.
        if patch.is_none() && f["changes"].as_u64() != Some(0) {
            return None;
        }
        let blob = if patch.is_none() { "sha" } else { "" };
        for field in ["filename", "previous_filename", "status", blob] {
            hash.update(f[field].as_str().unwrap_or("").as_bytes());
            hash.update([0]);
        }
        for line in patch.unwrap_or("").lines() {
            // `@@ -12,7 +12,9 @@ fn name` hashes as `@@ fn name`.
            if let Some((_, after)) = line.strip_prefix("@@ ").and_then(|l| l.split_once(" @@")) {
                hash.update(b"@@");
                hash.update(after.as_bytes());
            } else {
                hash.update(line.as_bytes());
            }
            hash.update(b"\n");
        }
        hash.update([0]);
    }
    Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// A compare's commits, oldest first, from the base up, each the only parent of the next. `None`
/// when one has another parent, or the compare lists only some of them.
fn commits_of(compare: &Value) -> Option<Vec<String>> {
    let listed = compare["commits"].as_array()?;
    if compare["total_commits"].as_u64()? != listed.len() as u64 {
        return None;
    }
    let mut child = HashMap::with_capacity(listed.len());
    for c in listed {
        let [parent] = c["parents"].as_array()?.as_slice() else {
            return None;
        };
        let (parent, sha) = (parent["sha"].as_str()?, c["sha"].as_str()?);
        if child.insert(parent, sha).is_some() {
            return None;
        }
    }
    let mut at = compare["merge_base_commit"]["sha"].as_str()?;
    let mut line = Vec::with_capacity(listed.len());
    while let Some(next) = child.remove(at) {
        line.push(next.to_owned());
        at = next;
    }
    (line.len() == listed.len()).then_some(line)
}

/// The most characters GitHub takes in a comment or a review's body.
const COMMENT_CHARS: usize = 65_536;

/// A review's body with its comments, for when GitHub turned the comments down on their lines.
/// Each goes in whole while there is room, as a part of a patch does not apply; the rest only say
/// where they are.
fn with_comments(body: &str, comments: &[ThreadComment]) -> String {
    let mut all = body.trim().to_owned();
    for c in comments {
        let place = match c.line {
            Some(line) => format!("{}:{line}", c.path),
            None => c.path.clone(),
        };
        let whole = format!("\n\n**`{place}`**\n{}", c.body);
        let short = format!(
            "\n\n**`{place}`**\nToo long to show here with the rest: the PR's review in MergeLoop shows it whole, with its test to download."
        );
        let room = COMMENT_CHARS.saturating_sub(all.chars().count());
        if whole.chars().count() <= room {
            all.push_str(&whole);
        } else if short.chars().count() <= room {
            all.push_str(&short);
        }
    }
    fit_comment(&all).into_owned()
}

/// A comment GitHub takes: one too long loses its end, which says so.
fn fit_comment(text: &str) -> std::borrow::Cow<'_, str> {
    const CUT: &str = "\n\n… (cut: too long for GitHub)";
    if text.chars().count() <= COMMENT_CHARS {
        return text.into();
    }
    let keep: String = text
        .chars()
        .take(COMMENT_CHARS - CUT.chars().count())
        .collect();
    format!("{keep}{CUT}").into()
}

/// A branch's move from `before` to `after`.
pub struct BranchMove<'a> {
    pub branch: &'a str,
    pub before: &'a str,
    pub after: &'a str,
    /// `after` need not descend from `before`: a force-push, which a branch may forbid. A merge
    /// of the base into the branch goes without.
    pub force: bool,
}

impl BranchMove<'_> {
    fn ref_update(&self) -> Value {
        json!({
            "name": format!("refs/heads/{}", self.branch),
            "beforeOid": self.before,
            "afterOid": self.after,
            "force": self.force,
        })
    }
}

#[cfg(test)]
mod fit_tests {
    use super::*;

    #[test]
    fn a_comment_too_long_for_github_loses_its_end() {
        assert_eq!(fit_comment("short"), "short");
        let long = "é".repeat(COMMENT_CHARS + 10);
        let fit = fit_comment(&long);
        assert_eq!(fit.chars().count(), COMMENT_CHARS);
        assert!(fit.ends_with("too long for GitHub)"));
    }

    #[test]
    fn a_review_body_holds_whole_comments_while_they_fit_and_points_at_the_rest() {
        let comment = |path: &str, body: String| ThreadComment {
            path: path.into(),
            line: Some(1),
            body,
        };
        let patch = |c: char| format!("```diff\n{}\n```", c.to_string().repeat(35_000));
        let all = with_comments(
            "**MergeLoop's review**",
            &[comment("a.rs", patch('a')), comment("b.rs", patch('b'))],
        );
        assert!(all.chars().count() <= COMMENT_CHARS);
        assert!(all.contains(&patch('a')), "the first goes in whole");
        assert!(!all.contains(&"b".repeat(100)), "no part of the second");
        assert!(all.contains("**`b.rs:1`**\nToo long to show here"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::fake;

    const NOT_MERGEABLE: &str = r#"{"message":"Pull Request is not mergeable"}"#;

    fn leak(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    /// A labeled PR as the snapshot query returns it.
    fn pr_node(number: u64) -> String {
        format!(
            r#"{{"number":{number},"state":"OPEN","title":"t","body":"","isDraft":false,"isCrossRepository":false,"reviewDecision":null,"baseRefName":"main","headRefName":"b{number}","headRefOid":"h{number}","labels":{{"nodes":[{{"name":"mp"}}]}},"files":{{"nodes":[]}},"reviewThreads":{{"nodes":[],"pageInfo":{{"hasNextPage":false}}}},"stack":null,"url":"u","createdAt":"2026-10-01T00:00:00Z","additions":0,"deletions":0,"changedFiles":0,"author":null,"latestOpinionatedReviews":{{"nodes":[]}},"reviewRequests":{{"nodes":[]}},"commits":{{"nodes":[]}}}}"#
        )
    }

    /// A PR of stack 9, with `labels`.
    fn layer(number: u64, labels: &[&str]) -> Value {
        let mut node: Value = serde_json::from_str(&pr_node(number)).unwrap();
        node["labels"]["nodes"] = labels.iter().map(|l| json!({ "name": l })).collect();
        node["stack"] = json!({ "number": 9, "baseRefName": "main" });
        node
    }

    fn pull_response(node: Value) -> &'static str {
        leak(json!({ "data": { "repository": { "pullRequest": node } } }).to_string())
    }

    #[tokio::test]
    async fn a_branch_name_reaches_github_whole() {
        // Raw in a URL, what follows `#` or `?` never reaches GitHub: a delete or a move of
        // `topic#42` would be one of `topic`.
        let repo = RepoName::parse("o/r").unwrap();
        let (gh, requests) = fake::serve(vec![
            (200, "", r#"{"object":{"sha":"s"}}"#),
            (200, "", r#"{"behind_by":0}"#),
            (200, "", "{}"),
            (404, "", "{}"),
            (404, "", "{}"),
            (200, "", "[]"),
            (404, "", "{}"),
        ])
        .await;
        let branch = "team/topic#42?x";
        gh.branch_sha(&repo, branch).await.unwrap();
        gh.behind(&repo, "main", branch).await.unwrap();
        gh.fast_forward_branch(&repo, branch, "s").await.unwrap();
        gh.delete_branch(&repo, branch).await.unwrap();
        gh.delete_ref(&repo, &format!("refs/heads/{branch}"))
            .await
            .unwrap();
        gh.pulls_from(&repo, branch).await.unwrap();
        // A label is one path segment, its slash too.
        gh.remove_label(&repo, 7, "merge/queue#1").await.unwrap();
        let encoded = "team/topic%2342%3Fx";
        assert_eq!(
            *requests.lock(),
            [
                format!("GET /repos/o/r/git/ref/heads/{encoded} HTTP/1.1"),
                format!("GET /repos/o/r/compare/main...{encoded} HTTP/1.1"),
                format!("PATCH /repos/o/r/git/refs/heads/{encoded} HTTP/1.1"),
                format!("DELETE /repos/o/r/git/refs/heads/{encoded} HTTP/1.1"),
                format!("DELETE /repos/o/r/git/refs/heads/{encoded} HTTP/1.1"),
                format!("GET /repos/o/r/pulls?state=all&head=o:{encoded} HTTP/1.1"),
                "DELETE /repos/o/r/issues/7/labels/merge%2Fqueue%231 HTTP/1.1".to_owned(),
            ]
        );
    }

    #[tokio::test]
    async fn the_label_on_any_open_layer_queues_a_stack_and_on_no_layer_it_does_not() {
        let repo = RepoName::parse("o/r").unwrap();
        let of = |node: Value| serde_json::from_value::<PullRequest>(node).unwrap();
        let stack = r#"{"pull_requests":[{"number":1,"state":"open"},{"number":2,"state":"open"},{"number":3,"state":"merged"}]}"#;

        // On the PR itself: GitHub need not be asked.
        let (gh, requests) = fake::serve(vec![]).await;
        let labeled = of(layer(2, &["mp"]));
        assert!(gh.labeled_for_queue(&repo, &labeled, "mp").await.unwrap());
        assert!(requests.lock().is_empty());

        // On a layer below: the whole stack is queued.
        let bare = of(layer(2, &[]));
        let (gh, _) = fake::serve(vec![
            (200, "", stack),
            (200, "", pull_response(layer(1, &["mp"]))),
        ])
        .await;
        assert!(gh.labeled_for_queue(&repo, &bare, "mp").await.unwrap());

        // On no open layer: only the other layer is read, not the PR again or the merged one.
        let (gh, requests) = fake::serve(vec![
            (200, "", stack),
            (200, "", pull_response(layer(1, &["other"]))),
        ])
        .await;
        assert!(!gh.labeled_for_queue(&repo, &bare, "mp").await.unwrap());
        assert_eq!(requests.lock().len(), 2);

        // Outside a stack, a PR's own labels are the answer.
        let (gh, requests) = fake::serve(vec![]).await;
        let mut alone = bare.clone();
        alone.stack = None;
        assert!(!gh.labeled_for_queue(&repo, &alone, "mp").await.unwrap());
        assert!(requests.lock().is_empty());
    }

    fn snapshot_page(numbers: std::ops::Range<u64>, next: Option<&str>) -> &'static str {
        let nodes: Vec<String> = numbers.map(pr_node).collect();
        let page_info = match next {
            Some(cursor) => format!(r#"{{"hasNextPage":true,"endCursor":"{cursor}"}}"#),
            None => r#"{"hasNextPage":false,"endCursor":null}"#.into(),
        };
        leak(format!(
            r#"{{"data":{{"repository":{{"id":"R","trigger":{{"name":"mp"}},"priority":null,"failed":{{"name":"mp:failed"}},"viewerDefaultMergeMethod":"SQUASH","defaultBranchRef":{{"name":"main","target":{{"oid":"t"}}}},"pullRequests":{{"nodes":[{}],"pageInfo":{page_info}}}}}}}}}"#,
            nodes.join(",")
        ))
    }

    #[tokio::test]
    async fn the_queue_counts_a_review_thread_on_page_two_until_it_is_resolved() {
        let repo = RepoName::parse("o/r").unwrap();
        let labels = Labels {
            trigger: "mp".into(),
            priority: "priority".into(),
            failed: "failed".into(),
        };
        for resolved in [false, true] {
            let gh = fake::answered_by(move |_, _, body| {
                let request: Value = serde_json::from_str(body).unwrap();
                let query = request["query"].as_str().unwrap();
                let vars = &request["variables"];
                let threads = query.split_once("reviewThreads(").unwrap().1;
                assert!(
                    threads.contains("nodes { isResolved } pageInfo { hasNextPage endCursor }")
                );
                let page = if vars["after"].is_null() {
                    json!({
                        "nodes": vec![json!({ "isResolved": true }); 100],
                        "pageInfo": { "hasNextPage": true, "endCursor": "thread-100" }
                    })
                } else {
                    assert_eq!(vars["number"], 7);
                    assert_eq!(vars["after"], "thread-100");
                    assert!(query.contains("after: $after"));
                    json!({
                        "nodes": [{ "isResolved": resolved }],
                        "pageInfo": { "hasNextPage": false, "endCursor": "thread-101" }
                    })
                };
                let mut pr: Value = serde_json::from_str(&pr_node(7)).unwrap();
                pr["reviewThreads"] = page;
                let repository = if query.contains("pullRequests(") {
                    let mut snapshot: Value =
                        serde_json::from_str(snapshot_page(0..0, None)).unwrap();
                    let mut repository = snapshot["data"]["repository"].take();
                    if query.contains("labels: [$label]") {
                        repository["pullRequests"]["nodes"] = json!([pr]);
                    }
                    repository
                } else {
                    json!({ "pullRequest": pr })
                };
                (
                    200,
                    json!({ "data": { "repository": repository } }).to_string(),
                )
            })
            .await;

            let expected = u32::from(!resolved);
            let snapshot = gh.snapshot(&repo, &labels).await.unwrap();
            assert_eq!(snapshot.labeled[0].unresolved_threads, expected);
            assert_eq!(gh.unresolved_threads(&repo, 7).await.unwrap(), expected);
            let node = gh.pull_request_node(&repo, 7).await.unwrap();
            assert_eq!(
                PullRequest::from_node(&node, &Value::Null)
                    .unwrap()
                    .unresolved_threads,
                expected
            );
            assert_eq!(
                gh.pull_request(&repo, 7).await.unwrap().unresolved_threads,
                expected
            );
        }
    }

    #[tokio::test]
    async fn the_snapshot_reads_every_page_of_labeled_prs() {
        let (gh, requests) = fake::serve(vec![
            (200, "", snapshot_page(1..101, Some("c1"))),
            (200, "", snapshot_page(101..103, None)),
            (
                200,
                "",
                leak(
                    snapshot_page(103..203, Some("f1"))
                        .replace("\"name\":\"mp\"", "\"name\":\"mp:failed\""),
                ),
            ),
            (
                200,
                "",
                leak(
                    snapshot_page(203..205, None)
                        .replace("\"name\":\"mp\"", "\"name\":\"mp:failed\""),
                ),
            ),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let labels = Labels {
            trigger: "mp".into(),
            priority: "mp:priority".into(),
            failed: "mp:failed".into(),
        };
        let snap = gh.snapshot(&repo, &labels).await.unwrap();
        let numbers: Vec<u64> = snap.labeled.iter().map(|p| p.number).collect();
        assert_eq!(numbers, (1..103).collect::<Vec<_>>());
        assert_eq!(
            snap.failed.iter().map(|p| p.number).collect::<Vec<_>>(),
            (103..205).collect::<Vec<_>>()
        );
        assert_eq!(snap.missing_labels, ["mp:priority"]);
        assert_eq!(requests.lock().len(), 4);
    }

    #[tokio::test]
    async fn the_sticky_comment_is_found_past_the_first_page() {
        let others: Vec<String> = (0..100)
            .map(|i| format!(r#"{{"id":{i},"user":{{"type":"User"}},"body":"lgtm"}}"#))
            .collect();
        let mine = format!(
            r#"[{{"id":4242,"user":{{"type":"Bot"}},"body":"{LEGACY_STICKY_MARKER}\nold"}}]"#
        );
        let (gh, requests) = fake::serve(vec![
            (200, "", leak(format!("[{}]", others.join(",")))),
            (200, "", leak(mine)),
            (200, "", "{}"),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        gh.sticky_comment(&repo, 7, "new").await.unwrap();
        assert_eq!(
            *requests.lock(),
            [
                "GET /repos/o/r/issues/7/comments?per_page=100&page=1 HTTP/1.1",
                "GET /repos/o/r/issues/7/comments?per_page=100&page=2 HTTP/1.1",
                "PATCH /repos/o/r/issues/comments/4242 HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn a_title_is_set_on_the_pull() {
        let (gh, requests) = fake::serve(vec![(200, "", "{}")]).await;
        let repo = RepoName::parse("o/r").unwrap();
        gh.set_title(&repo, 7, "fix: it").await.unwrap();
        assert_eq!(*requests.lock(), ["PATCH /repos/o/r/pulls/7 HTTP/1.1"]);
    }

    #[tokio::test]
    async fn a_tree_with_no_changes_is_its_base() {
        // What GitHub answers a tree with no entries, as for an empty commit.
        let invalid = r#"{"message":"Invalid tree info","status":"422"}"#;
        let (gh, requests) = fake::serve(vec![(422, "", invalid)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let tree = gh.create_tree(&repo, "base", &[]).await.unwrap();
        assert_eq!(tree, "base");
        assert!(requests.lock().is_empty());
    }

    #[tokio::test]
    async fn a_tree_github_times_out_on_is_built_in_halves() {
        let timeout = r#"{"message":"Sorry, your request timed out.  It's likely that your input was too large to process.","status":"422"}"#;
        let (gh, requests) = fake::serve(vec![
            (422, "", timeout),
            (201, "", r#"{"sha":"half1"}"#),
            (201, "", r#"{"sha":"whole"}"#),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        let entries: Vec<TreeEntry> = ["a", "b"]
            .into_iter()
            .map(|path| TreeEntry {
                path: path.into(),
                mode: "100644".into(),
                kind: "blob",
                sha: Some(path.into()),
            })
            .collect();
        let tree = gh.create_tree(&repo, "base", &entries).await.unwrap();
        assert_eq!(tree, "whole");
        assert_eq!(requests.lock().len(), 3);
    }

    #[tokio::test]
    async fn a_tree_rejected_for_another_reason_is_not_split() {
        let invalid = r#"{"message":"Invalid tree info","status":"422"}"#;
        let (gh, requests) = fake::serve(vec![(422, "", invalid)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let entries: Vec<TreeEntry> = ["a", "b"]
            .into_iter()
            .map(|path| TreeEntry {
                path: path.into(),
                mode: "100644".into(),
                kind: "blob",
                sha: Some(path.into()),
            })
            .collect();
        assert!(gh.create_tree(&repo, "base", &entries).await.is_err());
        assert_eq!(requests.lock().len(), 1);
    }

    async fn merge_answered(pr: &'static str) -> (MergeOutcome, Vec<String>) {
        merge_replied((405, "", NOT_MERGEABLE), pr).await
    }

    async fn merge_replied(reply: fake::Scripted, pr: &'static str) -> (MergeOutcome, Vec<String>) {
        let (gh, requests) = fake::serve(vec![reply, (200, "", pr)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let outcome = gh.merge(&repo, 7, "abc", "squash").await.unwrap();
        let requests = requests.lock().clone();
        (outcome, requests)
    }

    #[tokio::test]
    async fn a_merge_that_went_through_counts_though_its_reply_failed() {
        let pr = r#"{"merged":true,"head":{"sha":"abc"},"merge_commit_sha":"m1"}"#;
        let (outcome, requests) = merge_answered(pr).await;
        assert!(
            matches!(&outcome, MergeOutcome::Merged { sha } if sha == "m1"),
            "{outcome:?}"
        );
        assert_eq!(
            requests,
            [
                "PUT /repos/o/r/pulls/7/merge-async HTTP/1.1",
                "GET /repos/o/r/pulls/7 HTTP/1.1"
            ]
        );
    }

    /// GitHub bypasses rules on `merge-async` only when asked (`bypass_rules`, default false). So
    /// a repo that makes the App a bypass actor changes no merge MergeLoop makes today.
    #[tokio::test]
    async fn a_merge_never_asks_github_to_bypass_its_rules() {
        let (gh, requests) = fake::serve_whole(vec![(
            200,
            "",
            r#"{"status":"merged","details":{"sha":"m1"}}"#,
        )])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        gh.merge(&repo, 7, "abc", "squash").await.unwrap();
        let request = requests.lock()[0].clone();
        let body: Value = serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            body,
            json!({ "sha": "abc", "merge_method": "squash", "merge_action": "direct_merge" })
        );
    }

    #[tokio::test]
    async fn a_rejected_merge_stays_rejected() {
        let pr = r#"{"merged":false,"head":{"sha":"abc"},"merge_commit_sha":null}"#;
        let (outcome, _) = merge_answered(pr).await;
        assert!(
            matches!(&outcome, MergeOutcome::Rejected(m) if m.contains("not mergeable")),
            "{outcome:?}"
        );
    }

    /// agent-labs-dev/nebula#11706: GitHub merged the PR, yet answered the merge with this.
    const COULD_NOT_COMPLETE: &str = r#"{"status":"failed","details":{"message":"This merge could not be completed. Please try again."}}"#;

    #[tokio::test]
    async fn a_merge_github_reports_failed_counts_once_the_pr_shows_merged() {
        let pr = r#"{"merged":true,"head":{"sha":"abc"},"merge_commit_sha":"m1"}"#;
        let (outcome, requests) = merge_replied((202, "", COULD_NOT_COMPLETE), pr).await;
        assert!(
            matches!(&outcome, MergeOutcome::Merged { sha } if sha == "m1"),
            "{outcome:?}"
        );
        assert_eq!(
            requests,
            [
                "PUT /repos/o/r/pulls/7/merge-async HTTP/1.1",
                "GET /repos/o/r/pulls/7 HTTP/1.1"
            ]
        );
    }

    #[tokio::test]
    async fn a_merge_github_reports_failed_stays_rejected_while_the_pr_is_open() {
        let pr = r#"{"merged":false,"head":{"sha":"abc"},"merge_commit_sha":null}"#;
        let (outcome, _) = merge_replied((202, "", COULD_NOT_COMPLETE), pr).await;
        assert!(
            matches!(&outcome, MergeOutcome::Rejected(m) if m == "This merge could not be completed. Please try again"),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_rejection_drops_its_full_stop() {
        let body = json!({ "message": "Merge commits are not allowed on this repository." });
        assert_eq!(
            rejection(&body),
            "Merge commits are not allowed on this repository"
        );
    }

    /// nebula#11186 before its approval: `reviewDecision` is empty, though `main` requires a code
    /// owner's review and the PR changes an owned file.
    const UNREVIEWED: &str = r#"{"data":{"repository":{
        "pullRequest":{"number":11186,"state":"OPEN","title":"ci","body":"","isDraft":false,"isCrossRepository":false,
            "reviewDecision":null,"baseRefName":"main","headRefName":"ci","headRefOid":"abc",
            "labels":{"nodes":[]},"files":{"nodes":[{"path":".github/dependabot.yml"}]},
            "reviewThreads":{"nodes":[],"pageInfo":{"hasNextPage":false}},
            "url":"","createdAt":"","additions":1,"deletions":0,"changedFiles":1,"author":null,
            "latestOpinionatedReviews":{"nodes":[]},"reviewRequests":{"nodes":[]},"commits":{"nodes":[]}},
        "defaultBranchRef":{"name":"main","rules":{"nodes":[{"parameters":{"requireCodeOwnerReview":true}},{"parameters":null}]}},
        "codeowners0":{"text":"/.github/ @joaquim-verges @jnsdls\n"},"codeowners1":null,"codeowners2":null}}}"#;

    #[tokio::test]
    async fn a_pr_that_awaits_a_code_owner_is_held_though_review_decision_is_empty() {
        let (gh, _) = fake::serve(vec![(200, "", UNREVIEWED)]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let pr = gh.pull_request(&repo, 11186).await.unwrap();
        assert_eq!(pr.hold_reason(), Some(Hold::ReviewRequired));
        assert_eq!(
            pr.summary().review_decision.as_deref(),
            Some("REVIEW_REQUIRED")
        );
    }

    /// Whether the author's own approval may stand: GitHub takes none from them, so it stands
    /// only while GitHub asks no approval before it merges.
    #[tokio::test]
    async fn an_authors_own_approval_stands_only_where_none_is_required() {
        let by_ada = UNREVIEWED.replace(
            r#""author":null"#,
            r#""author":{"__typename":"User","login":"Ada","avatarUrl":"a"}"#,
        );
        let unowned = by_ada.replace(
            r#""codeowners0":{"text":"/.github/ @joaquim-verges @jnsdls\n"}"#,
            r#""codeowners0":null"#,
        );
        let required = unowned.replace(
            r#""reviewDecision":null"#,
            r#""reviewDecision":"REVIEW_REQUIRED""#,
        );
        let repo = RepoName::parse("o/r").unwrap();
        for (body, awaits) in [(&unowned, false), (&required, true), (&by_ada, true)] {
            let (gh, _) = fake::serve(vec![(200, "", body.clone().leak())]).await;
            let pr = gh.pull_request(&repo, 11186).await.unwrap();
            assert!(pr.authored_by("ada") && !pr.authored_by("bo"));
            assert_eq!(pr.awaits_approval(), awaits, "{body}");
        }
    }

    #[tokio::test]
    async fn changes_only_mergeloop_asks_for_are_not_githubs_hold() {
        let asked = |reviews: &str| {
            leak(
                UNREVIEWED
                    .replace(
                        r#""codeowners0":{"text":"/.github/ @joaquim-verges @jnsdls\n"}"#,
                        r#""codeowners0":null"#,
                    )
                    .replace(
                        r#""reviewDecision":null"#,
                        r#""reviewDecision":"CHANGES_REQUESTED""#,
                    )
                    .replace(r#""latestOpinionatedReviews":{"nodes":[]}"#, reviews),
            )
        };
        let ours = r#"{"state":"CHANGES_REQUESTED","viewerDidAuthor":true,"author":null}"#;
        let theirs = r#"{"state":"CHANGES_REQUESTED","viewerDidAuthor":false,"author":null}"#;
        let repo = RepoName::parse("o/r").unwrap();
        for (nodes, by_us, hold) in [
            (format!("[{ours}]"), true, None),
            (
                format!("[{ours},{theirs}]"),
                true,
                Some(Hold::ChangesRequested),
            ),
            (format!("[{theirs}]"), false, Some(Hold::ChangesRequested)),
        ] {
            let reviews = format!(r#""latestOpinionatedReviews":{{"nodes":{nodes}}}"#);
            let (gh, _) = fake::serve(vec![(200, "", asked(&reviews))]).await;
            let pr = gh.pull_request(&repo, 11186).await.unwrap();
            assert_eq!(pr.changes_requested_by_viewer(), by_us, "{nodes}");
            assert_eq!(pr.hold_reason(), hold, "{nodes}");
        }
    }

    #[tokio::test]
    async fn only_mergeloops_own_requests_for_changes_are_dismissed() {
        let reviews = r#"[
            {"id":1,"state":"CHANGES_REQUESTED","body":"**MergeLoop's review** <!-- mark -->"},
            {"id":2,"state":"CHANGES_REQUESTED","body":"a human's"},
            {"id":3,"state":"COMMENTED","body":"<!-- mark -->"}
        ]"#;
        let (gh, requests) = fake::serve(vec![(200, "", reviews), (200, "", "{}")]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let dismissed = gh.dismiss_reviews_marked(&repo, 7, &["<!-- mark -->"], "cleared");
        assert_eq!(dismissed.await.unwrap(), 1);
        assert_eq!(
            *requests.lock(),
            [
                "GET /repos/o/r/pulls/7/reviews?per_page=100&page=1 HTTP/1.1",
                "PUT /repos/o/r/pulls/7/reviews/1/dismissals HTTP/1.1",
            ]
        );
    }

    #[tokio::test]
    async fn a_delete_github_refuses_fails_and_one_of_a_ref_gone_does_not() {
        let gone = r#"{"message":"Reference does not exist","status":"422"}"#;
        let ruleset = r#"{"message":"Repository rule violations found\n\nCannot delete this branch\n\n","status":"422"}"#;
        let (gh, _) = fake::serve(vec![
            (422, "", gone),
            (422, "", gone),
            (404, "", "{}"),
            (422, "", ruleset),
            (422, "", ruleset),
        ])
        .await;
        let repo = RepoName::parse("o/r").unwrap();
        gh.delete_branch(&repo, "b").await.unwrap();
        gh.delete_ref(&repo, "refs/heads/b").await.unwrap();
        gh.delete_branch(&repo, "b").await.unwrap();
        let refused = gh.delete_branch(&repo, "b").await.unwrap_err();
        assert!(refused.to_string().contains("Cannot delete"), "{refused}");
        assert!(refused.is::<DeleteRefused>());
        let refused = gh.delete_ref(&repo, "refs/heads/b").await.unwrap_err();
        assert!(refused.is::<DeleteRefused>());
    }

    #[tokio::test]
    async fn a_line_github_turns_down_goes_in_the_body_of_a_request_for_changes() {
        let (gh, requests) = fake::serve_whole(vec![(422, "", "{}"), (200, "", "{}")]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let line = ThreadComment {
            path: "a.rs".into(),
            line: Some(9),
            body: "the finding".into(),
        };
        let lines = [line];
        let posted = gh.review_lines(&repo, 7, "abc", Verdict::RequestChanges, "body", &lines);
        posted.await.unwrap();
        let requests = requests.lock();
        assert_eq!(requests.len(), 2);
        let last = &requests[1];
        assert!(last.contains(r#""event":"REQUEST_CHANGES""#), "{last}");
        assert!(
            last.contains(r#""comments":[]"#) && last.contains("the finding"),
            "{last}"
        );
    }

    #[tokio::test]
    async fn a_request_for_changes_github_turns_down_goes_as_a_comment() {
        let (gh, requests) = fake::serve_whole(vec![(422, "", "{}"), (200, "", "{}")]).await;
        let repo = RepoName::parse("o/r").unwrap();
        gh.review_lines(&repo, 7, "abc", Verdict::RequestChanges, "body", &[])
            .await
            .unwrap();
        let requests = requests.lock();
        assert!(
            requests[0].contains(r#""event":"REQUEST_CHANGES""#),
            "{}",
            requests[0]
        );
        assert!(
            requests[1].contains(r#""event":"COMMENT""#),
            "{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn the_default_branch_code_owners_do_not_hold_a_pr_into_another_branch() {
        let into_release =
            UNREVIEWED.replace(r#""baseRefName":"main""#, r#""baseRefName":"release""#);
        let (gh, _) = fake::serve(vec![(200, "", leak(into_release))]).await;
        let repo = RepoName::parse("o/r").unwrap();
        let pr = gh.pull_request(&repo, 11186).await.unwrap();
        assert_eq!(pr.hold_reason(), None);
    }

    #[test]
    fn summary_reads_graphql() {
        let pr: PullRequest = serde_json::from_value(json!({
            "number": 7, "state": "OPEN", "title": "Fix it", "body": "", "isDraft": false,
            "isCrossRepository": false, "reviewDecision": "APPROVED", "baseRefName": "main",
            "headRefName": "fix", "headRefOid": "abc", "labels": { "nodes": [{ "name": "mergeloop" }] },
            "files": { "nodes": [{ "path": "src/a.rs" }] },
            "url": "https://github.com/o/r/pull/7", "createdAt": "2026-10-01T00:00:00Z",
            "additions": 3, "deletions": 1, "changedFiles": 2,
            "author": { "__typename": "Bot", "login": "mergeloop", "avatarUrl": "m" },
            "latestOpinionatedReviews": { "nodes": [
                { "state": "APPROVED", "author": { "login": "ann", "avatarUrl": "a" } },
                { "state": "CHANGES_REQUESTED", "author": null },
            ] },
            "reviewRequests": { "nodes": [
                { "requestedReviewer": { "login": "bob", "avatarUrl": "b" } },
                { "requestedReviewer": {} },
            ] },
            "commits": { "nodes": [{ "commit": { "statusCheckRollup": { "state": "PENDING" } } }] },
            "fixCommits": { "nodes": [
                { "commit": { "message": "the author's" } },
                { "commit": { "message": "Fix ci\n\nFixed-by: mergeloop, a" } },
            ] },
        }))
        .unwrap();
        let s = pr.summary();
        assert!(s.author.unwrap().bot);
        assert_eq!(s.head_ref, "fix");
        assert_eq!(
            s.reviews,
            [Review {
                reviewer: Person {
                    login: "ann".into(),
                    avatar_url: "a".into(),
                    bot: false,
                },
                state: "APPROVED".into(),
            }]
        );
        assert_eq!(
            s.requested,
            [Person {
                login: "bob".into(),
                avatar_url: "b".into(),
                bot: false,
            }]
        );
        assert_eq!(s.checks.as_deref(), Some("PENDING"));
        assert_eq!(s.fixes, 1);
    }

    fn compare(files: Value) -> Value {
        json!({ "behind_by": 0, "files": files })
    }

    fn file(name: &str, patch: &str) -> Value {
        json!({ "filename": name, "status": "modified", "changes": 2, "patch": patch })
    }

    #[test]
    fn a_restack_that_moves_a_layers_lines_keeps_its_diff_id() {
        let at_12 = compare(json!([file("a.rs", "@@ -12,2 +12,2 @@ fn f\n-old\n+new")]));
        let at_40 = compare(json!([file("a.rs", "@@ -40,2 +40,2 @@ fn f\n-old\n+new")]));
        assert!(diff_id_of(&at_12).is_some());
        assert_eq!(diff_id_of(&at_12), diff_id_of(&at_40));

        let other = compare(json!([file(
            "a.rs",
            "@@ -12,2 +12,2 @@ fn f\n-old\n+newer"
        )]));
        assert_ne!(diff_id_of(&at_12), diff_id_of(&other), "a changed line");
        let elsewhere = compare(json!([file("b.rs", "@@ -12,2 +12,2 @@ fn f\n-old\n+new")]));
        assert_ne!(diff_id_of(&at_12), diff_id_of(&elsewhere), "another file");

        // The context places the edit: the same lines put elsewhere in the file are another
        // change, so a change in the context is reviewed again, as it may be one.
        let here = compare(json!([file(
            "a.rs",
            "@@ -12,3 +12,3 @@\n read();\n-old\n+new"
        )]));
        let there = compare(json!([file(
            "a.rs",
            "@@ -40,3 +40,3 @@\n delete();\n-old\n+new"
        )]));
        assert_ne!(
            diff_id_of(&here),
            diff_id_of(&there),
            "the same lines elsewhere"
        );
    }

    #[test]
    fn a_diff_github_does_not_show_whole_has_no_id() {
        let binary =
            |sha| json!({ "filename": "a.png", "status": "modified", "changes": 0, "sha": sha });
        let renamed = &json!({ "filename": "b.rs", "previous_filename": "a.rs",
            "status": "renamed", "changes": 0, "sha": "s" });
        let id = diff_id_of(&compare(json!([binary("1"), renamed])));
        assert!(id.is_some());
        assert_ne!(
            id,
            diff_id_of(&compare(json!([binary("2"), renamed]))),
            "another image"
        );

        let large = json!({ "filename": "big.rs", "status": "modified", "changes": 9000 });
        assert_eq!(diff_id_of(&compare(json!([large]))), None);
        let many: Vec<Value> = (0..COMPARE_FILES)
            .map(|i| file(&format!("{i}.rs"), "+x"))
            .collect();
        assert_eq!(diff_id_of(&compare(Value::Array(many))), None);
    }

    /// A compare from `base` of `commits`, as (sha, parents), listed in the order given.
    fn compare_of(base: &str, commits: &[(&str, &[&str])]) -> Value {
        let commits: Vec<Value> = commits
            .iter()
            .map(|(sha, parents)| {
                let parents: Vec<Value> = parents.iter().map(|p| json!({ "sha": p })).collect();
                json!({ "sha": sha, "parents": parents })
            })
            .collect();
        json!({
            "merge_base_commit": { "sha": base },
            "total_commits": commits.len(),
            "commits": commits,
        })
    }

    #[test]
    fn a_line_of_commits_reads_oldest_first_whatever_order_github_lists_them_in() {
        let listed = compare_of("b", &[("2", &["1"]), ("1", &["b"]), ("3", &["2"])]);
        assert_eq!(
            commits_of(&listed),
            Some(vec!["1".into(), "2".into(), "3".into()])
        );
        assert_eq!(commits_of(&compare_of("b", &[])), Some(vec![]));
    }

    #[test]
    fn commits_that_are_not_one_line_read_as_none() {
        let merge = compare_of("b", &[("1", &["b"]), ("m", &["1", "t"])]);
        assert_eq!(commits_of(&merge), None, "a merge");
        let fork = compare_of("b", &[("1", &["b"]), ("2", &["b"])]);
        assert_eq!(commits_of(&fork), None, "two lines");
        let off = compare_of("b", &[("1", &["x"])]);
        assert_eq!(commits_of(&off), None, "not from the base");
        let mut some = compare_of("b", &[("1", &["b"])]);
        some["total_commits"] = json!(300);
        assert_eq!(commits_of(&some), None, "GitHub listed only some");
    }
}
