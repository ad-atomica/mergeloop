//! What a queued PR needs next from the agent that queued it, for the `mergeloop` CLI and the
//! `next_need` tool: one need at a time, read from where the queue has the PR, with a brief that
//! says what to do and the exact command to run after. The agent keeps no state: what it last
//! saw is the need's `id`, which it passes back as `after`, and the route waits until there is
//! something newer.

use std::time::Duration;

use axum::Json;
use axum::extract::{Path, Query, State};
use mergepatrol_core::{REPO_CONFIG_PATH, RepoName};
use mergepatrol_resolver::{COMMIT, REPLY, RESOLVE};
use mergepatrol_store::{EventRecord, ExitRecord};
use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use ts_rs::TS;

use crate::api::repo_name;
use crate::auth::{Caller, hash};
use crate::v1::{
    HoldReasonView, HoldView, PullStateView, QueueStateView, RepoStateView, RepoStatusView,
    SwitchView,
};
use crate::{ApiError, AppState};

/// The longest a call waits for something new. The load balancer allows an hour.
const MAX_WAIT: u64 = 50;
/// How often a waiting call reads the PR again.
const POLL: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export)]
pub enum NeedKind {
    /// It is not queued: queue it.
    Queue,
    /// Nothing for the agent yet: the queue is on it.
    Wait,
    /// Review threads on it are unresolved: work them.
    Threads,
    /// A reviewer whose approval is required asked for changes: make them.
    Changes,
    /// It is a draft: publish it once its work is done.
    Draft,
    /// The agent's review failed: its author may retry it, or a human reviews the PR instead.
    ReviewFailed,
    /// It waits on a human: nothing for the agent to do.
    Human,
    /// The queue ejected it: fix the cause, then queue it again.
    Ejected,
    /// Someone took it out of the queue.
    Removed,
    Merged,
    /// The repo's queue does not run.
    Off,
}

impl NeedKind {
    /// The `mergeloop` CLI's exit code for it: 0 for work to do, a failed review to retry
    /// included, 10 merged, 11 ejected, 12 waiting on a human. A repo whose queue does not run
    /// waits on one too: only a human sets it up. 2 is the CLI's own, for an error.
    fn exit_code(self) -> u8 {
        match self {
            NeedKind::Queue
            | NeedKind::Wait
            | NeedKind::Threads
            | NeedKind::Changes
            | NeedKind::Draft
            | NeedKind::ReviewFailed => 0,
            NeedKind::Merged => 10,
            NeedKind::Ejected => 11,
            NeedKind::Human | NeedKind::Removed | NeedKind::Off => 12,
        }
    }
}

/// What a PR needs next.
#[derive(Serialize, TS)]
#[ts(export)]
pub struct NeedView {
    pub needs: NeedKind,
    /// This need, as it is now. Pass it back as `after` to wait for the next one.
    pub id: String,
    /// `owner/name`.
    pub repo: String,
    pub number: u32,
    /// The stack's layer the need is on, when the PR is in a stack.
    pub layer: Option<u32>,
    /// What to do, for the agent.
    pub brief: String,
    /// The command to run once it is done.
    pub then: String,
    /// The `mergeloop` CLI's exit code for it.
    pub exit_code: u8,
    /// Where the queue has the PR, as `pull_status` says it.
    pub status: PullStateView,
}

#[derive(Deserialize)]
pub(crate) struct NextQuery {
    after: Option<String>,
    wait: Option<u64>,
    /// The brief is for an agent that `mergeloop daemon` runs on a PR it built.
    for_daemon: Option<bool>,
}

/// Who reads a need's brief: what it may do on GitHub differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reader {
    /// An agent that commits, pushes, and acts on GitHub itself.
    Agent,
    /// An agent that `mergeloop daemon` runs on a PR it built, as the App's bot: it changes
    /// files only, and the daemon commits, pushes, replies and resolves for it once it ends.
    Daemon,
}

pub(crate) async fn next_need(
    State(app): State<AppState>,
    caller: Caller,
    Path((id, owner, name, number)): Path<(u64, String, String, u64)>,
    Query(q): Query<NextQuery>,
) -> Result<Json<NeedView>, ApiError> {
    let repo = repo_name(owner, name)?;
    let id = caller.repo(&app, id, &repo).await?;
    let after = q.after.as_deref();
    let reader = match q.for_daemon {
        Some(true) => Reader::Daemon,
        _ => Reader::Agent,
    };
    let deadline = Instant::now() + Duration::from_secs(q.wait.unwrap_or(0).min(MAX_WAIT));
    // The PR's head, read from GitHub once a request, when an ejection is told against it.
    let mut head = None;
    loop {
        let view = read(&app, id, &repo, number, &mut head, after, reader).await?;
        let seen = Some(view.id.as_str()) == after;
        let settled = matches!(view.needs, NeedKind::Merged | NeedKind::Off);
        if settled || (!seen && view.needs != NeedKind::Wait) {
            return Ok(Json(view));
        }
        if Instant::now() + POLL > deadline {
            // Nothing newer than what the agent saw: it waits on.
            return Ok(Json(if seen { waiting(view) } else { view }));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The PR's newest events read for the one that began its need.
const EVENTS_READ: u32 = 50;

async fn read(
    app: &AppState,
    id: u64,
    repo: &RepoName,
    number: u64,
    head: &mut Option<Option<String>>,
    after: Option<&str>,
    reader: Reader,
) -> Result<NeedView, ApiError> {
    let status = crate::v1::statuses(app, repo, Some(id), &[number])
        .await?
        .remove(0);
    let exits = app.store.last_exits(id, repo, &[number]).await?;
    let exit = exits.iter().find(|e| e.pr == number);
    // A stack's hold is on a layer, whose review logs its events on that layer alone.
    let held = status
        .queue
        .as_ref()
        .and_then(|q| q.hold.as_ref())
        .and_then(|h| h.layer)
        .map_or(number, u64::from);
    let events = app.store.events(id, repo, Some(held), EVENTS_READ).await?;
    let enqueued = app.store.last_enqueued(id, repo, number).await?;
    // Only an ejection out of the queue is told against the PR's head.
    let judged = exit
        .filter(|e| e.outcome == "ejected" && status.queue.is_none())
        .and_then(|e| e.head.as_deref());
    if judged.is_some() && head.is_none() {
        // Unread, the ejection is told as the PR's need, as before its head was kept.
        let read = crate::api::installation(app, id)
            .await?
            .pull_head(repo, number)
            .await;
        *head = Some(match read {
            Ok(sha) => Some(sha),
            Err(e) => {
                tracing::warn!(%repo, pr = number, error = %format!("{e:#}"), "could not read the PR head");
                None
            }
        });
    }
    let head = head
        .as_ref()
        .filter(|_| judged.is_some())
        .cloned()
        .flatten();
    Ok(view(
        status,
        exit,
        &events,
        enqueued.as_deref(),
        head.as_deref(),
        after,
        reader,
    ))
}

/// The need of a PR, from where the queue has it, how it last left the queue, its newest event,
/// when it last joined the queue and its head now. `after` is the need the agent saw last.
fn view(
    status: PullStateView,
    exit: Option<&ExitRecord>,
    events: &[EventRecord],
    enqueued: Option<&str>,
    head: Option<&str>,
    after: Option<&str>,
    reader: Reader,
) -> NeedView {
    // The queue logs `enqueued` as it takes the PR back, before the PR's lane is saved: an exit
    // older than that event is how it left before, not where it is now. It is the last join,
    // not the newest event, that says so: a hold or a review ending is logged after it.
    let joining = status.queue.is_none()
        && matches!((exit, enqueued), (Some(e), Some(at)) if at > e.at.as_str());
    // An ejection judged the head it names: one of an older head says nothing of the PR now,
    // such as one the queue made before the agent pushed its fix.
    let stale = matches!(
        (exit.and_then(|e| e.head.as_deref()), head),
        (Some(judged), Some(now)) if judged != now
    );
    let exit = exit.filter(|_| status.queue.is_none() && !joining && !stale);
    let mut need = match joining {
        true => Need {
            kind: NeedKind::Wait,
            layer: None,
            detail: "it is joining the queue".into(),
        },
        false => need(&status, exit),
    };
    let hold = status.queue.as_ref().and_then(|q| q.hold.as_ref());
    let mut id = need_id(&need, exit, hold.and_then(|h| began(h, events)));
    // The agent saw it ejected, and runs `then`: it queues it again, and waits on that
    // until the queue takes it.
    let requeue = format!("{id}-q");
    // Not one someone took out: only they, or the user, queue it again.
    if need.kind == NeedKind::Ejected
        && (after == Some(id.as_str()) || after == Some(requeue.as_str()))
    {
        need = Need {
            kind: NeedKind::Queue,
            layer: None,
            detail: need.detail,
        };
        id = requeue;
    }
    let number = status.number;
    let then = format!("mergeloop {}#{number} --after {id}", status.repo);
    NeedView {
        brief: match reader {
            Reader::Agent => brief(&need, &status, &then),
            Reader::Daemon => {
                daemon_brief(&need, &status).unwrap_or_else(|| brief(&need, &status, &then))
            }
        },
        needs: need.kind,
        exit_code: need.kind.exit_code(),
        id,
        repo: status.repo.clone(),
        number,
        layer: need.layer,
        then,
        status,
    }
}

/// A need the agent already saw, while it waits for the next.
fn waiting(mut view: NeedView) -> NeedView {
    view.needs = NeedKind::Wait;
    view.exit_code = NeedKind::Wait.exit_code();
    view.brief = format!(
        "Nothing new since `{}`. Run `{}` again.",
        view.id, view.then
    );
    view
}

#[derive(Debug, PartialEq)]
struct Need {
    kind: NeedKind,
    layer: Option<u32>,
    /// What the queue says of it: the hold, or how it left.
    detail: String,
}

fn need(status: &PullStateView, exit: Option<&ExitRecord>) -> Need {
    let of = |kind, detail: String| Need {
        kind,
        layer: None,
        detail,
    };
    if status.mergeloop.state != RepoStateView::On {
        return of(NeedKind::Off, off(&status.mergeloop));
    }
    let Some(queue) = &status.queue else {
        return match exit {
            Some(e) if e.outcome == "merged" => of(NeedKind::Merged, e.detail.clone()),
            Some(e) if e.outcome == "merged-outside" => of(NeedKind::Merged, String::new()),
            Some(e) if e.outcome == "ejected" => of(NeedKind::Ejected, e.detail.clone()),
            Some(e) => of(NeedKind::Removed, e.outcome.clone()),
            None => of(NeedKind::Queue, "it is not queued".into()),
        };
    };
    let hold = match (queue.state, &queue.hold) {
        (QueueStateView::Held, Some(hold)) => hold,
        (QueueStateView::Running, _) => {
            return of(NeedKind::Wait, "the queue is running it".into());
        }
        _ => {
            return of(
                NeedKind::Wait,
                format!("it is number {} in line", queue.position),
            );
        }
    };
    let kind = match hold.reason {
        HoldReasonView::ReviewChanges | HoldReasonView::UnresolvedThreads => NeedKind::Threads,
        HoldReasonView::ChangesRequested => NeedKind::Changes,
        HoldReasonView::Draft => NeedKind::Draft,
        HoldReasonView::ReviewFailed => NeedKind::ReviewFailed,
        HoldReasonView::ReviewAsks
        | HoldReasonView::ReviewRequired
        | HoldReasonView::WorkflowApproval
        | HoldReasonView::ForkEditsOff
        | HoldReasonView::NoQueue
        | HoldReasonView::NoSubscription
        | HoldReasonView::AgentUnavailable => NeedKind::Human,
        // Each lifts by itself.
        HoldReasonView::FairUseLimit
        | HoldReasonView::PrepRebasing
        | HoldReasonView::PrepChecks
        | HoldReasonView::PrepFixing
        | HoldReasonView::Reviewing => NeedKind::Wait,
    };
    Need {
        kind,
        layer: hold.layer,
        detail: hold.message.clone(),
    }
}

/// Why a repo's queue does not run, and the one thing that runs it.
fn off(repo: &RepoStatusView) -> String {
    // Only a queue that would run is paused by its config: an off repo's error can be stale.
    // The error starts with the file's path, which may be the legacy one.
    if let (RepoStateView::Paused, Some(e)) = (repo.state, &repo.config_error) {
        return format!(
            "its config file does not parse: {e}. A PR that fixes that file, merged outside the queue, runs it"
        );
    }
    if !repo.installed {
        return "MergeLoop's GitHub App is not installed on it. A human installs the App on the repo, from the MergeLoop dashboard".into();
    }
    match repo.forced {
        Some(SwitchView::Off) => {
            "the MergeLoop dashboard turned it off. A human turns it on there".into()
        }
        _ => format!(
            "its default branch has no `{REPO_CONFIG_PATH}`. A PR that adds one, merged outside the queue, turns it on, or a human turns it on in the MergeLoop dashboard"
        ),
    }
}

/// The need as it is now: a new hold, or a new start of the same hold, makes it a new one, as a
/// review that sends findings back again after a push. Other events are none: an id keyed on
/// them gives the same need anew, as when the queue logs its next hold before it saves the lane
/// that holds it.
fn need_id(need: &Need, exit: Option<&ExitRecord>, began: Option<&EventRecord>) -> String {
    let began = began.map(|e| format!("{}|{}|{}", e.at, e.kind, e.message));
    let key = format!(
        "{:?}|{:?}|{}|{:?}|{began:?}",
        need.kind,
        need.layer,
        need.detail,
        exit.map(|e| e.id),
    );
    hash(&key)[..16].to_owned()
}

/// The newest of `events`, newest first, that began `hold`. A hold the agent's review ended in
/// shows as the review ends (`Entry::with_review`), before the queue logs it held: its review's
/// end began it, whichever way it ended, as a human who answers a review that asked them, by
/// asking for changes, sends it back without a review of its own. Any other hold began as the
/// queue logged it held.
fn began<'a>(hold: &HoldView, events: &'a [EventRecord]) -> Option<&'a EventRecord> {
    let of_review = match hold.reason {
        HoldReasonView::ReviewChanges
        | HoldReasonView::ReviewAsks
        | HoldReasonView::ReviewFailed => true,
        HoldReasonView::UnresolvedThreads
        | HoldReasonView::Reviewing
        | HoldReasonView::Draft
        | HoldReasonView::ReviewRequired
        | HoldReasonView::ChangesRequested
        | HoldReasonView::WorkflowApproval
        | HoldReasonView::ForkEditsOff
        | HoldReasonView::NoQueue
        | HoldReasonView::NoSubscription
        | HoldReasonView::FairUseLimit
        | HoldReasonView::PrepRebasing
        | HoldReasonView::PrepChecks
        | HoldReasonView::PrepFixing
        | HoldReasonView::AgentUnavailable => false,
    };
    events.iter().find(|e| match of_review {
        true => REVIEW_ENDS.contains(&e.kind.as_str()),
        false => e.kind == "held" && e.message == hold.message,
    })
}

/// How the agent's review ends, as `review::ended` logs it.
const REVIEW_ENDS: [&str; 3] = ["review-sent-back", "review-asks", "review-failed"];

/// What the agent does about the need.
fn brief(need: &Need, status: &PullStateView, then: &str) -> String {
    let (repo, number) = (status.repo.as_str(), status.number);
    let pr = need.layer.unwrap_or(number);
    let on = match need.layer {
        Some(layer) if layer != number => format!(" on #{layer}, a layer of its stack,"),
        _ => String::new(),
    };
    // A detail is a sentence of its own, which these briefs end themselves.
    let detail = need.detail.trim_end_matches('.');
    let args = args(repo, pr);
    match need.kind {
        NeedKind::Queue => format!(
            "#{number} is not queued. Queue it with `mergeloop call queue_pull {args}`, then run `{then}`."
        ),
        NeedKind::Wait => format!("Nothing for you yet: {detail}. Run `{then}`."),
        NeedKind::Threads => fill(THREADS, need, status).replace("{then}", then),
        NeedKind::Changes => format!(
            "A reviewer whose approval the branch requires asked for changes{on}. Read their review (`gh pr view {pr} --repo {repo} --comments`), make the changes, fetch the PR's branch and rebase your new commits onto it, and push once. Leave the base branch and its conflicts to MergeLoop. Reply to each of their comments with what changed. The PR goes on once they approve. Then run `{then}`."
        ),
        NeedKind::Draft => format!(
            "#{pr} is a draft{on}. If its work is done, publish it with `gh pr ready {pr} --repo {repo}`. If not, finish it first, or tell the user it waits on them. Then run `{then}`."
        ),
        NeedKind::ReviewFailed => format!(
            "MergeLoop's review{on} failed. Read why with `mergeloop call get_agent_review {args}`. If it says `refused`, the agent does not review #{pr} at all and a retry gives the same answer: tell the user to split it into smaller PRs or have a human review it on GitHub, then run `{then}` in the background. If it has `ran_out`, the agent ran out of its time or turns, and a retry on the same budget fails the same way: skip the retry, and tell the user a human reviews #{pr} on GitHub, then run `{then}` in the background. Otherwise, if you authored #{pr}, retry the review with `mergeloop call retry_agent_review {args}`, then run `{then}`. If the retry is refused, as when you are not its author or its retries are spent, a human reviews #{pr} on GitHub instead, approving it or requesting changes: tell the user, then run `{then}` in the background."
        ),
        NeedKind::Human => format!(
            "It waits on a human: {detail}. Nothing here is yours to do. Tell the user what it waits for, then run `{then}` in the background: it returns once something changes."
        ),
        NeedKind::Ejected => format!(
            "MergeLoop ejected #{number}: {detail}. Fix the cause on its branch, then fetch the branch, rebase your new commits onto it, and push. Then run `{then}`, which queues it again."
        ),
        NeedKind::Removed => format!(
            "#{number} was taken out of the queue ({detail}), not by a failure. Don't queue it again unless the user asks you to: if they do, run `mergeloop call queue_pull {args}`. Tell the user, then run `{then}` in the background: it returns once someone queues it again."
        ),
        NeedKind::Merged if detail.is_empty() => {
            format!("#{number} merged outside MergeLoop. Nothing is left to do.")
        }
        NeedKind::Merged => format!("#{number} merged, as {detail}. Nothing is left to do."),
        NeedKind::Off => format!(
            "MergeLoop does not queue {repo}: {detail}. Nothing here is yours to do unless the user asks: tell them."
        ),
    }
}

/// The PR's `mergeloop call` arguments.
fn args(repo: &str, pr: u32) -> String {
    format!(r#"'{{"repo":"{repo}","number":{pr}}}'"#)
}

/// The command that lists the PR's review threads.
fn threads(repo: &str, pr: u32) -> String {
    let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
    format!(
        r#"`gh api graphql -f query='{{ repository(owner: "{owner}", name: "{name}") {{ pullRequest(number: {pr}) {{ reviewThreads(first: 100) {{ nodes {{ id isResolved path line comments(first: 20) {{ nodes {{ author {{ login }} body }} }} }} }} }} }} }}'`"#
    )
}

/// What the agent the daemon runs does about the need, when it is one an agent works.
fn daemon_brief(need: &Need, status: &PullStateView) -> Option<String> {
    match need.kind {
        NeedKind::Threads => Some(fill(DAEMON_THREADS, need, status)),
        NeedKind::Changes => Some(fill(DAEMON_CHANGES, need, status)),
        _ => None,
    }
}

/// A brief's template with the need's placeholders filled: every one but `{then}`.
fn fill(text: &str, need: &Need, status: &PullStateView) -> String {
    let (repo, number) = (status.repo.as_str(), status.number);
    let pr = need.layer.unwrap_or(number);
    let on = match need.layer {
        Some(layer) if layer != number => format!(" on #{layer}, a layer of its stack,"),
        _ => String::new(),
    };
    text.replace("{on}", &on)
        .replace("{detail}", &need.detail)
        .replace("{repo}", repo)
        .replace("{pr}", &pr.to_string())
        .replace("{threads}", &threads(repo, pr))
        .replace("{args}", &args(repo, pr))
        .replace("{after}", DAEMON_AFTER)
        .replace("{REPLY}", REPLY)
        .replace("{RESOLVE}", RESOLVE)
        .replace("{COMMIT}", COMMIT)
}

/// What the daemon does once its agent ends.
const DAEMON_AFTER: &str = "You work in a checkout of the PR's branch, and `gh` acts as MergeLoop's App, which opened the PR. Change files only: do not commit, push, reply or resolve. Once you end, MergeLoop commits your change as one commit, pushes it, then posts your replies, each naming that commit, and resolves the threads you name.";

const DAEMON_THREADS: &str = "Review threads{on} hold the PR: {detail}. Work each unresolved one now. {after}

1. List the unresolved review threads of #{pr}: {threads}. MergeLoop's own findings, with their ids and evidence: `mergeloop call get_agent_review {args}`.
2. Read each thread and the code it points at. Fix it, at every place its **Also at** names, or decide it doesn't apply, for a reason the code shows: a file and line, a test, a doc. Only a call on scope, product or design, access you lack, or a change outside the repo is for a human.
3. End your last message with a line `{REPLY} <thread id> <reply>` for each thread you worked: one line on what changed, or the reason it doesn't apply. Then a line `{RESOLVE} <thread id>` for each you fixed or that doesn't apply. Another reviewer's thread that needs a human: reply with the decision needed and who should make it, and do not resolve it. If you changed files, end with a line `{COMMIT} <subject>`, the commit's one-line subject.

MergeLoop's reviewer reads no reply from the App, so a finding of its that doesn't apply is settled by resolving its thread, with the reason as your reply. Leave each thread MergeLoop's review marked **For a human** to them, with no reply: resolving it answers it as fine as it is. Never approve the PR.";

const DAEMON_CHANGES: &str = "A reviewer whose approval the branch requires asked for changes{on}. {after}

Read their review, `gh pr view {pr} --repo {repo} --json reviews`, and their comments on its lines in the review threads: {threads}. Make the changes. End your last message with a line `{REPLY} <thread id> <reply>` for each of their threads, one line on what changed, and a line `{COMMIT} <subject>`, the commit's one-line subject. The PR goes on once they approve.";

const THREADS: &str = "Review threads{on} hold the PR: {detail}. Work each unresolved one now, without waiting to be asked:

1. List the unresolved review threads of #{pr}: {threads}. MergeLoop's own findings, with their ids and evidence: `mergeloop call get_agent_review {args}`.
2. Read each thread and the code it points at. Fix it, at every place its **Also at** names, or decide it doesn't apply, for a reason the code shows: a file and line, a test, a doc. Only a call on scope, product or design, access you lack, or a change outside the repo is for a human.
3. Commit the fixes together, as few commits as you can: each push gets a new review. Fetch the PR's branch and rebase your new commits onto it, then push once. Leave the base branch and its conflicts to MergeLoop.
4. Reply in each thread you worked: the fix's short SHA and one line on what changed, or the reason it doesn't apply. Then resolve it: `gh api graphql -f query='mutation { resolveReviewThread(input: {threadId: \"ID\"}) { thread { isResolved } } }'`. Resolve only after the push. Another reviewer's thread that needs a human: reply with the decision needed and who should make it, and leave it unresolved.
5. To have MergeLoop's reviewer settle one of its findings now, rather than on the next push, reply in its thread mentioning MergeLoop's App, as the review's summary names it, with why it doesn't apply. The agent reads the code again, answers in the thread, and withdraws the finding if your reason holds.

Leave each thread MergeLoop's review marked **For a human** to them: resolving it answers it as fine as it is. Never approve a PR you built. Then run `{then}`.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{EjectedView, MergedView, QueueView};

    /// The need as an agent that acts on GitHub itself reads it.
    fn view(
        status: PullStateView,
        exit: Option<&ExitRecord>,
        newest: Option<&EventRecord>,
        after: Option<&str>,
    ) -> NeedView {
        let enqueued = newest
            .filter(|n| n.kind == "enqueued")
            .map(|n| n.at.as_str());
        let events: Vec<EventRecord> = newest.into_iter().cloned().collect();
        super::view(status, exit, &events, enqueued, None, after, Reader::Agent)
    }

    fn status(queue: Option<QueueView>) -> PullStateView {
        PullStateView {
            repo: "o/r".into(),
            number: 6,
            url: String::new(),
            mergeloop: RepoStatusView {
                state: RepoStateView::On,
                installed: true,
                has_config: true,
                forced: None,
                config_error: None,
                hold: None,
                missing_key: None,
            },
            queue,
            merged: None::<MergedView>,
            ejected: None::<EjectedView>,
        }
    }

    fn held(reason: HoldReasonView, layer: Option<u32>) -> Option<QueueView> {
        Some(QueueView {
            trunk: "main".into(),
            state: QueueStateView::Held,
            stage: None,
            hold: Some(HoldView {
                reason,
                layer,
                message: "the hold".into(),
            }),
            priority: false,
            position: 2,
            stack: None,
            batch_pr: None,
        })
    }

    fn exit(id: i64, outcome: &str) -> ExitRecord {
        ExitRecord {
            id,
            repo: "o/r".into(),
            trunk: "main".into(),
            pr: 6,
            outcome: outcome.into(),
            detail: "checks failed".into(),
            summary: Default::default(),
            enqueued_at: None,
            steps: None,
            head: None,
            at: "2026-11-04T10:00:00.000Z".into(),
        }
    }

    fn event(kind: &str) -> EventRecord {
        EventRecord {
            repo: "o/r".into(),
            pr: 6,
            at: "2026-11-04T10:00:00.000Z".into(),
            kind: kind.into(),
            message: String::new(),
        }
    }

    #[test]
    fn a_hold_is_the_authors_or_a_humans_or_lifts_by_itself() {
        let kind = |reason| need(&status(held(reason, None)), None).kind;
        assert_eq!(kind(HoldReasonView::ReviewChanges), NeedKind::Threads);
        assert_eq!(kind(HoldReasonView::UnresolvedThreads), NeedKind::Threads);
        assert_eq!(kind(HoldReasonView::ChangesRequested), NeedKind::Changes);
        assert_eq!(kind(HoldReasonView::Draft), NeedKind::Draft);
        assert_eq!(kind(HoldReasonView::ReviewAsks), NeedKind::Human);
        assert_eq!(kind(HoldReasonView::ReviewFailed), NeedKind::ReviewFailed);
        assert_eq!(kind(HoldReasonView::ReviewRequired), NeedKind::Human);
        assert_eq!(kind(HoldReasonView::Reviewing), NeedKind::Wait);
        assert_eq!(kind(HoldReasonView::PrepFixing), NeedKind::Wait);
        assert_eq!(kind(HoldReasonView::AgentUnavailable), NeedKind::Human);
    }

    #[test]
    fn an_agent_that_cannot_run_is_told_in_the_brief() {
        let hold = mergepatrol_core::Hold::AgentUnavailable {
            reason: "claude: Credit balance is too low".into(),
        };
        let mut status = status(held(HoldReasonView::AgentUnavailable, None));
        status.queue.as_mut().unwrap().hold = Some((&hold).into());
        let v = super::view(status, None, &[], None, None, None, Reader::Agent);
        assert_eq!(v.needs, NeedKind::Human);
        assert!(v.brief.contains("Credit balance is too low"), "{}", v.brief);
        assert!(v.brief.contains("workspace admin"), "{}", v.brief);
    }

    #[test]
    fn a_pr_out_of_the_queue_needs_what_its_exit_says() {
        let kind = |exit: Option<ExitRecord>| need(&status(None), exit.as_ref()).kind;
        assert_eq!(kind(None), NeedKind::Queue);
        assert_eq!(kind(Some(exit(1, "merged"))), NeedKind::Merged);
        assert_eq!(kind(Some(exit(1, "ejected"))), NeedKind::Ejected);
        assert_eq!(kind(Some(exit(1, "dequeued"))), NeedKind::Removed);
    }

    #[test]
    fn a_repo_whose_queue_does_not_run_needs_a_human_and_says_why() {
        let base = status(None).mergeloop;
        let cases = [
            (
                RepoStatusView {
                    installed: false,
                    ..base.clone()
                },
                "GitHub App is not installed",
            ),
            (
                RepoStatusView {
                    forced: Some(SwitchView::Off),
                    ..base.clone()
                },
                "dashboard turned it off",
            ),
            (
                RepoStatusView {
                    has_config: false,
                    ..base.clone()
                },
                "has no `.mergeloop/mergeloop.yml`",
            ),
            (
                RepoStatusView {
                    config_error: Some("bad yaml".into()),
                    ..base.clone()
                },
                "does not parse: bad yaml",
            ),
            // The file that did not parse was deleted: the error is stale.
            (
                RepoStatusView {
                    has_config: false,
                    config_error: Some("bad yaml".into()),
                    ..base
                },
                "has no `.mergeloop/mergeloop.yml`",
            ),
        ];
        for (mut repo, said) in cases {
            repo.state = match repo.config_error {
                Some(_) if repo.has_config => RepoStateView::Paused,
                _ => RepoStateView::Off,
            };
            let v = view(
                PullStateView {
                    mergeloop: repo,
                    ..status(None)
                },
                None,
                None,
                None,
            );
            assert_eq!((v.needs, v.exit_code), (NeedKind::Off, 12));
            assert!(v.brief.contains(said), "{said}:\n{}", v.brief);
        }
    }

    #[test]
    fn a_config_error_names_the_file_that_does_not_parse() {
        let mut repo = status(None).mergeloop;
        repo.state = RepoStateView::Paused;
        repo.config_error = Some(".mergepatrol/mergepatrol.yml: bad yaml".into());
        let v = view(
            PullStateView {
                mergeloop: repo,
                ..status(None)
            },
            None,
            None,
            None,
        );
        assert!(
            v.brief.contains(".mergepatrol/mergepatrol.yml: bad yaml"),
            "{}",
            v.brief
        );
        assert!(!v.brief.contains(".mergeloop/mergeloop.yml"), "{}", v.brief);
    }

    fn logged(at: &str, kind: &str, message: &str) -> EventRecord {
        EventRecord {
            at: format!("2026-11-04T10:{at}.000Z"),
            message: message.into(),
            ..event(kind)
        }
    }

    #[test]
    fn a_need_is_new_only_when_the_event_that_began_it_is() {
        let threads = |message: &str| {
            let mut queue = held(HoldReasonView::ReviewChanges, None);
            queue.as_mut().unwrap().hold.as_mut().unwrap().message = message.into();
            status(queue)
        };
        let sent_back = logged("00:00", "review-sent-back", "sent 1 of 4 things back");
        let first = super::view(
            threads("sent back"),
            None,
            std::slice::from_ref(&sent_back),
            None,
            None,
            None,
            Reader::Agent,
        );
        assert_eq!(first.then, format!("mergeloop o/r#6 --after {}", first.id));
        assert_eq!(first.exit_code, 0);
        // What the queue logs after it is no new need: its hold, a push, and the next hold,
        // logged before the lane that holds it is saved.
        let later = [
            logged("01:00", "held", "the agent is resolving its conflict"),
            logged("00:30", "head-moved", "the PR branch was pushed to"),
            logged("00:17", "held", "sent back"),
            sent_back.clone(),
        ];
        let seen = super::view(
            threads("sent back"),
            None,
            &later,
            None,
            None,
            Some(&first.id),
            Reader::Agent,
        );
        assert_eq!(seen.id, first.id);
        // A review that sends changes back again is.
        let again = [
            logged("02:00", "review-sent-back", "sent 1 of 2 things back"),
            sent_back,
        ];
        let again = super::view(
            threads("sent back"),
            None,
            &again,
            None,
            None,
            Some(&first.id),
            Reader::Agent,
        );
        assert_ne!(again.id, first.id);
    }

    #[test]
    fn a_human_who_sends_back_a_review_that_asked_them_makes_a_new_need() {
        let with = |reason| status(held(reason, None));
        let sent_back = [logged(
            "00:00",
            "review-sent-back",
            "sent 1 of 1 things back",
        )];
        let first = super::view(
            with(HoldReasonView::ReviewChanges),
            None,
            &sent_back,
            None,
            None,
            None,
            Reader::Agent,
        );
        // The next review asks a human, who asks for changes: no review sends it back.
        let asked = [
            logged("01:00", "review-asks", "asks a human about 1 of 1 things"),
            sent_back[0].clone(),
        ];
        let answered = super::view(
            with(HoldReasonView::ReviewChanges),
            None,
            &asked,
            None,
            None,
            Some(&first.id),
            Reader::Agent,
        );
        assert_eq!(answered.needs, NeedKind::Threads);
        assert_ne!(answered.id, first.id);
    }

    #[test]
    fn a_held_need_begins_at_its_own_hold() {
        let threads = || status(held(HoldReasonView::UnresolvedThreads, None));
        let at_hold = [logged("00:00", "held", "the hold")];
        let first = super::view(threads(), None, &at_hold, None, None, None, Reader::Agent);
        let later = [logged("00:30", "head-moved", ""), at_hold[0].clone()];
        let seen = super::view(threads(), None, &later, None, None, None, Reader::Agent);
        assert_eq!(seen.id, first.id);
        let held_again = [logged("01:00", "held", "the hold"), at_hold[0].clone()];
        let again = super::view(
            threads(),
            None,
            &held_again,
            None,
            None,
            None,
            Reader::Agent,
        );
        assert_ne!(again.id, first.id);
    }

    #[test]
    fn a_hold_transition_does_not_replay_the_old_threads_need() {
        let first = view(
            status(held(HoldReasonView::UnresolvedThreads, None)),
            None,
            Some(&event("review-sent-back")),
            None,
        );
        let current = view(
            status(held(HoldReasonView::ReviewRequired, None)),
            None,
            Some(&event("review-sent-back")),
            Some(&first.id),
        );
        assert_eq!(current.needs, NeedKind::Human);
        assert_ne!(current.id, first.id);
    }

    #[test]
    fn an_ejection_whose_reason_ends_in_a_period_does_not_double_it() {
        let mut ended = exit(4, "ejected");
        ended.detail = "the rebase failed: claude: Credit balance is too low.".into();
        let ejected = view(status(None), Some(&ended), None, None);
        assert!(
            ejected.brief.contains("is too low. Fix the cause"),
            "{}",
            ejected.brief
        );
    }

    #[test]
    fn an_ejection_the_agent_saw_is_queued_again() {
        let ejected = view(status(None), Some(&exit(4, "ejected")), None, None);
        assert_eq!((ejected.needs, ejected.exit_code), (NeedKind::Ejected, 11));
        let again = view(
            status(None),
            Some(&exit(4, "ejected")),
            None,
            Some(&ejected.id),
        );
        assert_eq!(again.needs, NeedKind::Queue);
        assert_ne!(again.id, ejected.id);
        // Queued, and not in a lane yet: still that need, which the agent saw.
        let queued = view(
            status(None),
            Some(&exit(4, "ejected")),
            None,
            Some(&again.id),
        );
        assert_eq!((queued.needs, queued.id), (NeedKind::Queue, again.id));
    }

    #[test]
    fn an_ejection_of_an_older_head_is_not_the_prs_need() {
        let ejected = ExitRecord {
            head: Some("h1".into()),
            ..exit(4, "ejected")
        };
        let need = |head| {
            let v = super::view(
                status(None),
                Some(&ejected),
                &[],
                None,
                head,
                None,
                Reader::Agent,
            );
            v.needs
        };
        assert_eq!(need(Some("h1")), NeedKind::Ejected);
        // The agent pushed its fix after the queue judged h1: it queues the PR again.
        assert_eq!(need(Some("h2")), NeedKind::Queue);
    }

    #[test]
    fn a_pr_merged_outside_the_queue_briefs_merged() {
        let outside = ExitRecord {
            detail: "abc".into(),
            ..exit(8, "merged-outside")
        };
        let merged = view(status(None), Some(&outside), None, None);
        assert_eq!((merged.needs, merged.exit_code), (NeedKind::Merged, 10));
        assert!(
            merged.brief.contains("merged outside MergeLoop"),
            "{}",
            merged.brief
        );
    }

    #[test]
    fn a_pr_queued_again_after_its_exit_waits_while_it_joins_the_queue() {
        let removed = view(status(None), Some(&exit(8, "dequeued")), None, None);
        // The queue took it back and logged so, and its lane is not saved yet.
        let enqueued = EventRecord {
            at: "2026-11-04T10:05:00.000Z".into(),
            ..event("enqueued")
        };
        let joining = view(
            status(None),
            Some(&exit(8, "dequeued")),
            Some(&enqueued),
            Some(&removed.id),
        );
        assert_eq!(joining.needs, NeedKind::Wait);
        assert!(joining.brief.contains("it is joining the queue"));
    }

    #[test]
    fn a_requeued_pr_waits_through_its_initial_hold_before_the_lane_is_saved() {
        let previous = exit(8, "ejected");
        let removed = view(status(None), Some(&previous), None, None);
        // `held` is logged right after `enqueued`, so it is the newest event.
        let held = EventRecord {
            at: "2026-11-04T10:05:01.000Z".into(),
            ..event("held")
        };
        let joining = super::view(
            status(None),
            Some(&previous),
            std::slice::from_ref(&held),
            Some("2026-11-04T10:05:00.000Z"),
            None,
            Some(&removed.id),
            Reader::Agent,
        );
        assert_eq!(joining.needs, NeedKind::Wait);
    }

    #[test]
    fn an_event_after_the_exit_that_is_not_a_requeue_keeps_the_exit() {
        let removed = view(status(None), Some(&exit(8, "dequeued")), None, None);
        let done = EventRecord {
            at: "2026-11-04T10:05:00.000Z".into(),
            ..event("review-done")
        };
        let after = view(status(None), Some(&exit(8, "dequeued")), Some(&done), None);
        assert_eq!(after.needs, removed.needs);
        assert_ne!(after.needs, NeedKind::Wait);
    }

    #[test]
    fn acknowledging_removal_does_not_authorize_requeue() {
        let removed = view(status(None), Some(&exit(8, "dequeued")), None, None);
        assert_eq!((removed.needs, removed.exit_code), (NeedKind::Removed, 12));
        // `after` acknowledges a need; the tool describes it as waiting for a newer one.
        // The agent has not received permission to reverse the user's removal.
        let acknowledged = view(
            status(None),
            Some(&exit(8, "dequeued")),
            None,
            Some(&removed.id),
        );
        assert_ne!(
            acknowledged.needs,
            NeedKind::Queue,
            "acknowledging a manual removal must not tell the CLI to queue the PR again"
        );
        assert!(removed.brief.contains("mergeloop call queue_pull"));
    }

    #[test]
    fn a_layers_need_points_at_the_layer() {
        let v = view(
            status(held(HoldReasonView::UnresolvedThreads, Some(4))),
            None,
            None,
            None,
        );
        assert_eq!(v.layer, Some(4));
        assert!(v.brief.contains("on #4, a layer of its stack"));
        assert!(v.brief.contains("pullRequest(number: 4)"));
        assert!(v.brief.ends_with(&format!("Then run `{}`.", v.then)));
    }

    /// The first `{name}` left in `text`, a placeholder no one filled.
    fn unfilled(text: &str) -> Option<&str> {
        text.match_indices('{').find_map(|(at, _)| {
            let rest = &text[at + 1..];
            let end = rest.find('}')?;
            let name = &rest[..end];
            (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphabetic()))
                .then_some(&text[at..at + end + 2])
        })
    }

    #[test]
    fn no_brief_leaves_a_placeholder_unfilled_and_a_threads_brief_names_its_pr() {
        use HoldReasonView::*;
        let reasons = [
            Draft,
            ReviewRequired,
            ChangesRequested,
            WorkflowApproval,
            ForkEditsOff,
            NoQueue,
            NoSubscription,
            FairUseLimit,
            PrepRebasing,
            PrepChecks,
            PrepFixing,
            AgentUnavailable,
            Reviewing,
            ReviewAsks,
            ReviewFailed,
            ReviewChanges,
            UnresolvedThreads,
        ];
        for reader in [Reader::Agent, Reader::Daemon] {
            for layer in [None, Some(4)] {
                for reason in reasons {
                    let v = super::view(
                        status(held(reason, layer)),
                        None,
                        &[],
                        None,
                        None,
                        None,
                        reader,
                    );
                    assert_eq!(
                        unfilled(&v.brief),
                        None,
                        "{reason:?} {layer:?}:\n{}",
                        v.brief
                    );
                    if v.needs == NeedKind::Threads {
                        let pr = layer.unwrap_or(6);
                        let named = format!("review threads of #{pr}:");
                        assert!(
                            v.brief.contains(&named),
                            "{reason:?} {layer:?}:\n{}",
                            v.brief
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_queued_prs_push_leaves_the_base_branch_to_mergeloop() {
        for reason in [
            HoldReasonView::ReviewChanges,
            HoldReasonView::UnresolvedThreads,
            HoldReasonView::ChangesRequested,
        ] {
            let brief = view(status(held(reason, None)), None, None, None).brief;
            assert!(brief.contains("push once"), "{reason:?}:\n{brief}");
            assert!(
                brief.contains("Leave the base branch and its conflicts to MergeLoop."),
                "{reason:?}:\n{brief}"
            );
        }
    }

    #[test]
    fn the_daemons_agent_changes_files_only_and_ends_with_what_the_daemon_posts() {
        for (reason, kind) in [
            (HoldReasonView::ReviewChanges, NeedKind::Threads),
            (HoldReasonView::ChangesRequested, NeedKind::Changes),
        ] {
            let v = super::view(
                status(held(reason, Some(4))),
                None,
                &[],
                None,
                None,
                None,
                Reader::Daemon,
            );
            assert_eq!(v.needs, kind);
            let brief = &v.brief;
            for said in [
                "do not commit, push, reply or resolve",
                "MERGELOOP_REPLY: <thread id>",
                "MERGELOOP_COMMIT: <subject>",
                "pullRequest(number: 4)",
                r#"repository(owner: "o", name: "r")"#,
            ] {
                assert!(brief.contains(said), "{kind:?} {said}:\n{brief}");
            }
            for unsaid in ["push once", "Then run", "mentioning MergeLoop's App", "{"] {
                assert!(
                    !brief
                        .replace(&threads("o/r", 4), "")
                        .replace(&args("o/r", 4), "")
                        .contains(unsaid),
                    "{kind:?} {unsaid}:\n{brief}"
                );
            }
        }
        let threads = super::view(
            status(held(HoldReasonView::UnresolvedThreads, None)),
            None,
            &[],
            None,
            None,
            None,
            Reader::Daemon,
        );
        assert!(threads.brief.contains("MERGELOOP_RESOLVE: <thread id>"));
        // Needs no agent works are as an agent reads them.
        let human = super::view(
            status(held(HoldReasonView::ReviewRequired, None)),
            None,
            &[],
            None,
            None,
            None,
            Reader::Daemon,
        );
        assert_eq!(
            human.brief,
            view(
                status(held(HoldReasonView::ReviewRequired, None)),
                None,
                None,
                None
            )
            .brief
        );
    }
}
