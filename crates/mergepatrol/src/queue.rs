//! Drives one repo: polls GitHub, keeps the lane in sync, and runs the PR at the head of the lane
//! through rebase, checks, fixes for failed checks, and merge.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use std::path::Path;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use futures_util::future::try_join_all;
use mergepatrol_analytics::{Analytics, Exit, QueuedPr};
use mergepatrol_billing::Billing;
use mergepatrol_core::{
    BatchStep, BuiltBatch, CHECKS_MISSING_FOR, CHECKS_TIMEOUT, Candidate, CheckFailure, ConfigPath,
    EjectReason, EntryState, Event, Hold, Job, Labels, Lane, LaneChange, LayerHead, PendingMerge,
    Person, Phase, PrNumber, PrSummary, RECHECK_MESSAGE, RepoName, RepoSettings, ReviewSettings,
    ReviewStatus, SpendTask, Transition, body_closing_commit_issues,
};
use mergepatrol_executor::protocol::{
    ApiAccess, BUNDLE_FILE, JobEvent, JobOutcome, JobResult, JobSpec, MAX_BUNDLE_BYTES,
    ResolverSpec, Task, Update,
};
use mergepatrol_executor::proxy::{Api, ApiProxy, Credential, Granted, REQUESTS_PER_JOB};
use mergepatrol_executor::{AgentTimedOut, AgentUnavailable, Executor, TimedOut};
use mergepatrol_git::{Git, cache_path};
use mergepatrol_github::{
    App, AppCredentials, BranchMerge, BranchMove, CheckState, FailedJob, Installation,
    MergeOutcome, PullRequest, RateLimited, RepoSnapshot,
};
use mergepatrol_store::{AgentTask, Change, GITHUB_APP, LaneKey, PgStore, Scope, Store, Vault};
use parking_lot::Mutex;
use secrecy::ExposeSecret;
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::cached::{Cached, Reader};
use crate::config::Config;
use crate::credentials::ChatGpt;
use crate::github::GitHub;
use crate::job::{GAVE_UP, LEFT_CONFLICT, RETITLED};
use crate::publish::{Publish, create_commits, create_merge, publish};
use crate::review::REVIEW_MARKS;
use crate::slots::{JobSlots, Outdated};

const CHECKS_POLL: Duration = Duration::from_secs(15);
/// With no required checks, how long after a publish its checks may first count as green: a
/// slow CI may not have created its checks yet, while a quick app's are already green.
const NO_CHECKS_GRACE: Duration = Duration::from_secs(120);
/// How often the instance running the queues checks that it still holds the queue lock, and
/// how often the others try to take it.
const LOCK_EVERY: Duration = Duration::from_secs(5);
/// How often to delete what nothing reads anymore.
const PRUNE_EVERY: Duration = Duration::from_secs(60 * 60);
/// How long a job's output, with its agent's transcript, stays on disk: to look into a job.
const JOB_OUTPUTS_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// How soon a repo turned on in the dashboard starts its queue.
const SUPERVISE_EVERY: Duration = Duration::from_secs(10);
/// How often to look for the config file in every repo of every installation. A push webhook
/// that adds or removes it is quicker.
const DISCOVER_EVERY: Duration = Duration::from_secs(5 * 60);
const RESOLVER_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub(crate) const RESOLVER_MAX_TURNS: u32 = 100;
const MERGE_RETRIES: u32 = 15;
const MERGE_RETRY_AFTER: Duration = Duration::from_secs(1);
/// How long a PR's job may keep failing on errors outside it, such as a GitHub outage, before
/// the PR is ejected. Shorter failures leave it at the head of the queue, to run again.
const JOB_ERRORS_FOR: Duration = Duration::from_secs(30 * 60);
/// A fix may change any file but these: CI's own config, and the queue's.
const FIX_PROTECTED: [&str; 3] = [".github/", ".mergeloop/", ".mergepatrol/"];
/// How long to wait for a fork PR's pull ref to follow a push to the fork.
const PULL_REF_WAIT: Duration = Duration::from_secs(30);
/// How long a fork PR may wait for its pin, the head its label went on at, before it leaves.
const PIN_WAIT: Duration = Duration::from_secs(5 * 60);
/// How long the reads of GitHub that the queue no longer makes stay: a repo turned off, a commit
/// long merged.
const GITHUB_READS_FOR: Duration = Duration::from_secs(24 * 60 * 60);
/// How often each subscription's seats are brought in line with Stripe.
const SYNC_SEATS_EVERY: Duration = Duration::from_secs(60);

pub struct Ctx {
    pub config: Config,
    /// The hosted GitHub App. `None` self-hosted: the App is in the vault.
    pub hosted_app: Option<AppCredentials>,
    pub vault: Arc<Vault>,
    pub store: Arc<dyn Store>,
    pub executor: Arc<dyn Executor>,
    /// Holds the workspaces' model credentials for the jobs, which get tokens.
    pub proxy: Arc<ApiProxy>,
    pub chatgpt: ChatGpt,
    /// Sandboxed jobs running at once, across repos. A PR waiting for its checks holds none.
    pub jobs: JobSlots,
    pub wakers: Arc<Wakers>,
    pub analytics: Analytics,
    pub prs: Prs,
    pub job_errors: JobErrors,
    /// When the queue first saw each fork PR it has no pin for yet.
    pub unpinned: Unpinned,
    /// Hosted: holds PRs over the plan's limits, and bills private repos. `None` self-hosted.
    pub billing: Option<Arc<Billing>>,
    /// Wakes the review worker: a tick started a review.
    pub reviews: Notify,
    /// Each repo's git cache, which the lane and the agent's jobs off it share.
    pub caches: Caches,
    pub prep: prep::Prep,
    pub flakes: Flakes,
}

/// The PRs on a commit whose failed jobs the queue ran again, and those jobs.
type Reran = (Vec<PrNumber>, Vec<FailedJob>);

/// The failed jobs the queue ran again, by the lane and commit they ran on, until its checks pass;
/// then, by PR and commit, what passing showed, for the comment the PR merges with. A stack's PR
/// keeps a note for each of its layers' commits.
#[derive(Default)]
pub struct Flakes {
    reran: Mutex<HashMap<(LaneKey, String), Reran>>,
    passed: Mutex<HashMap<(LaneKey, PrNumber), BTreeMap<String, String>>>,
}

impl Flakes {
    fn ran_again(&self, key: &LaneKey, prs: &[PrNumber], sha: &str, jobs: Vec<FailedJob>) {
        let at = (key.clone(), sha.to_owned());
        let mut reran = self.reran.lock();
        let (known_prs, known_jobs) = reran.entry(at).or_default();
        known_prs.extend(
            prs.iter()
                .filter(|n| !known_prs.contains(n))
                .copied()
                .collect::<Vec<_>>(),
        );
        for job in jobs {
            if !known_jobs.iter().any(|known| known.url == job.url) {
                known_jobs.push(job);
            }
        }
    }

    /// The jobs that ran again on `sha`, from every rerun of it, until `reported` forgets them.
    fn reran(&self, key: &LaneKey, sha: &str) -> Option<Reran> {
        self.reran
            .lock()
            .get(&(key.clone(), sha.to_owned()))
            .cloned()
    }

    /// Forgets the jobs that ran again on `sha`: their passing is recorded and noted.
    fn reported(&self, key: &LaneKey, sha: &str) {
        self.reran.lock().remove(&(key.clone(), sha.to_owned()));
    }

    /// Notes on PR `number` what passing on `sha` showed, once per commit.
    fn note(&self, key: &LaneKey, number: PrNumber, sha: &str, note: &str) {
        let mut passed = self.passed.lock();
        let notes = passed.entry((key.clone(), number)).or_default();
        notes.insert(sha.to_owned(), note.to_owned());
    }

    /// What passing showed on each of PR `number`'s commits, if anything did.
    fn notes(&self, key: &LaneKey, number: PrNumber) -> Option<String> {
        let passed = self.passed.lock();
        let notes = passed.get(&(key.clone(), number))?;
        Some(notes.values().cloned().collect::<Vec<_>>().join("\n\n"))
    }

    /// Forgets the PRs, which left the queue.
    fn forget(&self, key: &LaneKey, prs: &[PrNumber]) {
        self.reran
            .lock()
            .retain(|(k, _), (on, _)| k != key || !on.iter().any(|n| prs.contains(n)));
        self.passed
            .lock()
            .retain(|(k, n), _| k != key || !prs.contains(n));
    }
}

/// Reports the failed jobs that passed when the queue ran them again on `sha`: a failure that
/// was not the code's. Records it on each of their PRs, which merge with it in their comment. The
/// jobs are forgotten only once both are kept, so a failed write is retried on the next pass.
pub(crate) async fn report_rerun_passed(ctx: &Ctx, key: &LaneKey, sha: &str) -> Result<()> {
    let Some((prs, jobs)) = ctx.flakes.reran(key, sha) else {
        return Ok(());
    };
    let each: Vec<String> = jobs
        .iter()
        .map(|job| {
            format!(
                "`{}`, {} ([failed attempt]({}))",
                job.name, job.cause, job.url
            )
        })
        .collect();
    let each = each.join("; ");
    let note = format!(
        "Its failed jobs passed when they ran again, so their failure was likely flaky: {each}."
    );
    for n in &prs {
        ctx.flakes.note(key, *n, sha, &note);
    }
    record_all(ctx, key, &prs, "rerun-passed", &each).await?;
    ctx.flakes.reported(key, sha);
    Ok(())
}

/// Fork PRs waiting for their pin: the `labeled` webhook, or for their pull ref to show it.
#[derive(Default)]
pub struct Unpinned(Mutex<HashMap<(u64, RepoName, PrNumber), Instant>>);

impl Unpinned {
    /// How long ago the queue first saw the PR without its pin.
    fn waited(&self, key: &LaneKey, number: PrNumber) -> Duration {
        let mut map = self.0.lock();
        let k = (key.installation_id, key.repo.clone(), number);
        map.entry(k).or_insert_with(Instant::now).elapsed()
    }

    fn forget(&self, key: &LaneKey, number: PrNumber) {
        let k = (key.installation_id, key.repo.clone(), number);
        self.0.lock().remove(&k);
    }

    /// Forgets the repo's PRs that lost the label: a new labeling waits afresh.
    fn keep_labeled(&self, installation: u64, repo: &RepoName, labeled: &[PullRequest]) {
        let mut map = self.0.lock();
        map.retain(|(i, r, number), _| {
            *i != installation || r != repo || labeled.iter().any(|pr| pr.number == *number)
        });
    }
}

/// Since when each PR's job has failed on every try, on errors outside the job.
#[derive(Default)]
pub struct JobErrors(Mutex<HashMap<(u64, RepoName, PrNumber), Instant>>);

impl JobErrors {
    /// How long the PR's job has failed, this time included.
    fn failed(&self, key: &LaneKey, number: PrNumber) -> Duration {
        let mut map = self.0.lock();
        let key = (key.installation_id, key.repo.clone(), number);
        map.entry(key).or_insert_with(Instant::now).elapsed()
    }

    fn clear(&self, key: &LaneKey, number: PrNumber) {
        let mut map = self.0.lock();
        map.remove(&(key.installation_id, key.repo.clone(), number));
    }
}

/// Each PR in a repo's queue as of its last tick: whose queue events they are, and what the
/// history keeps of it once it leaves.
#[derive(Default)]
pub struct Prs(Mutex<HashMap<(u64, RepoName), HashMap<PrNumber, PrSummary>>>);

impl Prs {
    /// The PRs of the repo's lanes before they sync, so a PR that just left is still here, and
    /// the labeled PRs, so one that just joined is.
    fn update(
        &self,
        installation: u64,
        repo: &RepoName,
        lanes: &[Lane],
        labeled: &[PullRequest],
        builders: &Builders,
    ) {
        let left = lanes.iter().flat_map(|lane| &lane.entries);
        let left = left.map(|e| (e.number, builders.saved(e.number, e.summary.clone())));
        let labeled = labeled.iter().map(|pr| (pr.number, builders.summary(pr)));
        let prs = left.chain(labeled).collect();
        let mut map = self.0.lock();
        map.insert((installation, repo.clone()), prs);
    }

    fn get(&self, key: &LaneKey, number: PrNumber) -> Option<PrSummary> {
        let map = self.0.lock();
        map.get(&(key.installation_id, key.repo.clone()))?
            .get(&number)
            .cloned()
    }

    /// The PR's author, unless an App opened it: an App is no person to count events for.
    fn author(&self, key: &LaneKey, number: PrNumber) -> Option<String> {
        let author = self.get(key, number)?.author?;
        (!author.bot).then_some(author.login)
    }
}

/// The developers behind the repo's PRs that the build lane opened, by PR. The App opens a built
/// PR, so GitHub has the App's bot as its author: for seats and history it is the PR of the
/// developer who holds its build when the count is made.
#[derive(Default)]
struct Builders(HashMap<PrNumber, String>);

impl Builders {
    /// Those behind `prs`, the PRs this tick looks at.
    async fn read(ctx: &Ctx, installation: u64, repo: &RepoName, prs: &[PrNumber]) -> Result<Self> {
        let builders = ctx.store.builders(installation, repo, prs).await?;
        Ok(Self(builders.into_iter().collect()))
    }

    /// What the dashboard and the history show of `pr`: a PR the lane built is its developer's.
    fn summary(&self, pr: &PullRequest) -> PrSummary {
        let summary = pr.summary();
        match summary.author.as_ref().is_some_and(|a| a.bot) {
            true => self.saved(pr.number, summary),
            false => summary,
        }
    }

    /// `summary` of PR `number` as an earlier tick kept it, for whoever holds its build now.
    /// GitHub's author is not at hand for a PR that left: a build has only a PR the App opened.
    fn saved(&self, number: PrNumber, mut summary: PrSummary) -> PrSummary {
        if let Some(login) = self.0.get(&number) {
            summary.author = Some(Person {
                login: login.clone(),
                avatar_url: format!("https://github.com/{login}.png"),
                bot: false,
            });
        }
        summary
    }
}

/// Webhooks wake a repo's queue before its poll is due. Polling still runs, in case one is lost.
#[derive(Default)]
pub struct Wakers(Mutex<HashMap<(u64, RepoName), Arc<Notify>>>);

impl Wakers {
    fn get(&self, installation: u64, repo: &RepoName) -> Arc<Notify> {
        let mut map = self.0.lock();
        map.entry((installation, repo.clone())).or_default().clone()
    }

    /// Has the repo's queue tick now, as a webhook does.
    pub(crate) fn wake_repo(&self, installation: u64, repo: &RepoName) {
        self.get(installation, repo).notify_one();
    }

    /// Waits `timeout`, or less if a webhook arrives for the repo meanwhile, or arrived since
    /// the last wait.
    async fn wait(&self, installation: u64, repo: &RepoName, timeout: Duration) {
        let woken = self.get(installation, repo);
        let _ = tokio::time::timeout(timeout, woken.notified()).await;
    }
}

impl mergepatrol_web::Wake for Ctx {
    fn wake(&self, installation: u64, repo: RepoName) {
        self.wakers.wake_repo(installation, &repo);
    }

    fn pushed(&self, installation: u64, repo: &RepoName, number: PrNumber, head: &str) {
        self.jobs.saw(installation, repo, number, head);
    }
}

/// Runs the queues while this instance holds the queue lock, and stops them if it loses it, or
/// once `stop` is set. Every instance serves the dashboard and the webhooks, but only one runs
/// the queues.
pub async fn lead(ctx: Arc<Ctx>, store: Arc<PgStore>, mut stop: watch::Receiver<bool>) {
    let mut waiting = false;
    loop {
        match store.try_queue_lock().await {
            Ok(Some(mut lock)) => {
                tracing::info!("holding the queue lock: running the queues");
                waiting = false;
                let (alive, mut stopped) = mpsc::channel::<()>(1);
                let queues = (
                    Spawned::spawn(supervise(ctx.clone(), alive.clone()), &alive),
                    Spawned::spawn(discover(ctx.clone()), &alive),
                    Spawned::spawn(prune(ctx.clone()), &alive),
                    Spawned::spawn(sync_seats(ctx.clone()), &alive),
                    Spawned::spawn(crate::redeliver::redeliver(ctx.clone()), &alive),
                    Spawned::spawn(crate::review::run(ctx.clone(), alive.clone()), &alive),
                );
                let stopping = loop {
                    tokio::select! {
                        _ = tokio::time::sleep(LOCK_EVERY) => {}
                        _ = stop.wait_for(|s| *s) => break true,
                    }
                    let checked = tokio::time::timeout(LOCK_EVERY, lock.check()).await;
                    if let Err(e) = checked.map_err(anyhow::Error::from).and_then(|r| r) {
                        let error = format!("{e:#}");
                        tracing::error!(%error, "lost the queue lock: stopping the queues");
                        break false;
                    }
                };
                // The lock goes only once every queue task has stopped, so the queues never run
                // in two instances at once.
                drop((queues, alive));
                let _ = stopped.recv().await;
                drop(lock);
                if stopping {
                    return;
                }
            }
            Ok(None) if !waiting => {
                tracing::info!("another instance holds the queue lock: waiting for it");
                waiting = true;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = %format!("{e:#}"), "could not take the queue lock");
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(LOCK_EVERY) => {}
            _ = stop.wait_for(|s| *s) => return,
        }
    }
}

/// Deletes what nothing reads anymore, every `PRUNE_EVERY`: expired sessions, and job outputs
/// older than `JOB_OUTPUTS_FOR`.
async fn prune(ctx: Arc<Ctx>) {
    loop {
        let now = unix_now();
        match ctx.store.delete_expired_sessions(now).await {
            Ok(n) => tracing::info!(sessions = n, "deleted expired sessions"),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not delete expired sessions")
            }
        }
        match ctx.store.prune_github_reads(GITHUB_READS_FOR).await {
            Ok(n) => tracing::info!(rows = n, "deleted old GitHub reads"),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "could not delete old GitHub reads")
            }
        }
        let jobs = ctx.config.data_dir.join("jobs");
        match prune_job_outputs(&jobs, JOB_OUTPUTS_FOR).await {
            Ok(n) => tracing::info!(jobs = n, "deleted old job outputs"),
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "could not delete old job outputs"),
        }
        if let Some(billing) = &ctx.billing {
            match billing.prune(now).await {
                Ok(n) => tracing::info!(rows = n, "deleted old fair-use counts"),
                Err(e) => {
                    tracing::warn!(error = %format!("{e:#}"), "could not delete fair-use counts")
                }
            }
        }
        tokio::time::sleep(PRUNE_EVERY).await;
    }
}

/// Bills each subscription for its seats, every `SYNC_SEATS_EVERY`. One that fails goes again
/// next time.
async fn sync_seats(ctx: Arc<Ctx>) {
    let Some(billing) = &ctx.billing else {
        return;
    };
    loop {
        if let Err(e) = billing.sync().await {
            tracing::warn!(error = %format!("{e:#}"), "could not bill seats in Stripe");
        }
        tokio::time::sleep(SYNC_SEATS_EVERY).await;
    }
}

pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Deletes each job's output under `jobs` that has not changed for `age`: how many.
async fn prune_job_outputs(jobs: &Path, age: Duration) -> Result<usize> {
    let jobs = jobs.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut deleted = 0;
        let entries = match std::fs::read_dir(&jobs) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        for entry in entries {
            let entry = entry?;
            let modified = entry.metadata()?.modified()?;
            if modified.elapsed().unwrap_or_default() >= age {
                std::fs::remove_dir_all(entry.path())?;
                deleted += 1;
            }
        }
        anyhow::Ok(deleted)
    })
    .await?
}

/// Held by every queue task until it has stopped: the channel closes once all have.
pub(crate) type Alive = mpsc::Sender<()>;

/// A spawned queue task, which is stopped when it is dropped: stopping a task stops the ones it
/// runs.
struct Spawned(JoinHandle<()>);

impl Spawned {
    fn spawn(future: impl Future<Output = ()> + Send + 'static, alive: &Alive) -> Self {
        let alive = alive.clone();
        Self(tokio::spawn(async move {
            let _alive = alive;
            future.await
        }))
    }

    fn is_finished(&self) -> bool {
        self.0.is_finished()
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs a queue for each repo that is on, and stops the queues of repos that are turned off.
/// Waits until the GitHub App exists.
async fn supervise(ctx: Arc<Ctx>, alive: Alive) {
    let mut running = Running::new();
    loop {
        if let Err(e) = reconcile(&ctx, &mut running, &alive).await {
            tracing::error!(error = %format!("{e:#}"), "could not update the running queues");
        }
        tokio::time::sleep(SUPERVISE_EVERY).await;
    }
}

/// Keeps track of which repos have the config file on their default branch, so that a repo
/// queues once it has one.
async fn discover(ctx: Arc<Ctx>) {
    loop {
        if let Err(e) = discover_once(&ctx).await {
            tracing::error!(error = %format!("{e:#}"), "could not look for config files");
        }
        tokio::time::sleep(DISCOVER_EVERY).await;
    }
}

async fn discover_once(ctx: &Ctx) -> Result<()> {
    let Some(creds) = app_credentials(ctx).await? else {
        return Ok(());
    };
    let app = App::from_credentials(&creds)?;
    for inst in app.installations().await? {
        let gh = app.installation(inst.id);
        // One installation failing (suspended, say) does not stop the others.
        let found = async {
            let repos: Vec<RepoName> = gh
                .repositories()
                .await?
                .into_iter()
                .map(|r| r.repo)
                .collect();
            follow_renames(ctx.store.as_ref(), &gh, &repos).await?;
            let mut has = vec![false; repos.len()];
            for at in ConfigPath::ALL {
                let here = gh.have_file(&repos, at.path()).await?;
                has.iter_mut()
                    .zip(here)
                    .for_each(|(has, here)| *has |= here);
            }
            anyhow::Ok(
                repos
                    .into_iter()
                    .zip(has)
                    .filter_map(|(r, has)| has.then_some(r))
                    .collect::<Vec<_>>(),
            )
        };
        match found.await {
            Ok(with_config) => ctx.store.replace_has_config(inst.id, &with_config).await?,
            Err(e) => tracing::warn!(
                installation = inst.id,
                account = %inst.account,
                error = %format!("{e:#}"),
                "could not look for config files"
            ),
        }
    }
    Ok(())
}

/// Moves what MergeLoop keeps under a name the installation no longer lists to the name GitHub
/// gives that repo now. GitHub keeps serving old names, so nothing else would notice. A queue or
/// a review still running under the old name can write to it once more, which the next look
/// moves.
async fn follow_renames(store: &dyn Store, gh: &Installation, repos: &[RepoName]) -> Result<()> {
    let names = store.repo_names(gh.id).await?;
    for old in names.iter().filter(|name| !repos.contains(name)) {
        if let Some(new) = gh.current_name(old).await?
            && repos.contains(&new)
        {
            tracing::info!(installation = gh.id, %old, %new, "repo renamed");
            store.rename_repo(gh.id, old, &new).await?;
        }
    }
    Ok(())
}

/// The GitHub App: the hosted one from the environment, or the self-hosted one from the vault.
pub(crate) async fn app_credentials(ctx: &Ctx) -> Result<Option<AppCredentials>> {
    if let Some(app) = &ctx.hosted_app {
        return Ok(Some(app.clone()));
    }
    match ctx.vault.get(Scope::Instance, GITHUB_APP).await? {
        Some(json) => Ok(Some(serde_json::from_str(json.expose_secret())?)),
        None => Ok(None),
    }
}

/// Keyed by (installation, repo). The value keeps the App ID the task started with.
type Running = HashMap<(u64, RepoName), (u64, Spawned)>;

async fn reconcile(ctx: &Arc<Ctx>, running: &mut Running, alive: &Alive) -> Result<()> {
    let Some(creds) = app_credentials(ctx).await? else {
        return Ok(());
    };
    let wanted: Vec<(u64, RepoName)> = ctx
        .store
        .repos()
        .await?
        .into_iter()
        .filter(|s| s.on())
        .map(|s| (s.installation_id, s.repo))
        .collect();

    running.retain(|key, (app_id, task)| {
        // A new App (set up again) means new credentials: restart.
        let keep = wanted.contains(key) && *app_id == creds.id && !task.is_finished();
        if !keep {
            tracing::info!(installation = key.0, repo = %key.1, "stopping");
        }
        keep
    });
    for key in wanted {
        if let std::collections::hash_map::Entry::Vacant(slot) = running.entry(key) {
            let (installation, repo) = slot.key().clone();
            tracing::info!(installation, %repo, "watching");
            let gh = App::from_credentials(&creds)?.installation(installation);
            slot.insert((
                creds.id,
                Spawned::spawn(run_repo(ctx.clone(), gh, repo), alive),
            ));
        }
    }
    Ok(())
}

/// The least time between two ticks that a webhook starts. Webhooks come in bursts, a CI run's
/// checks most of all, and every tick spends the installation's rate limit: one tick takes in a
/// burst.
const TICK_GAP: Duration = Duration::from_secs(10);

async fn run_repo(ctx: Arc<Ctx>, gh: Installation, repo: RepoName) {
    // Stops with the queue: dropped when it is, which aborts this task.
    let _prep = Spawned(tokio::spawn(prep::drain(
        ctx.clone(),
        gh.clone(),
        repo.clone(),
    )));
    let sandbox = JobSandbox {
        ctx: &ctx,
        gh: &gh,
        runs: Runs::InLane,
    };
    let cached = Cached {
        gh: &gh,
        reader: Reader {
            installation: gh.id,
            reads: &gh,
            store: ctx.store.as_ref(),
            unkept: Default::default(),
        },
    };
    loop {
        let started = tokio::time::Instant::now();
        // Without webhooks, only a read tells what changed.
        let webhooks = webhooks(&ctx).await.unwrap_or(false);
        let github: &dyn GitHub = if webhooks { &cached } else { &gh };
        let ran = tick(&ctx, github, &sandbox, &repo).await;
        // A failed tick may have written part of its work.
        if webhooks && !matches!(ran, Ok(Ran::Idle)) {
            for change in [Change::Repo, Change::ValuesUnder(String::new())] {
                if let Err(e) = cached.reader.changed(&repo, change).await {
                    tracing::error!(installation = gh.id, %repo, error = %format!("{e:#}"), "could not mark the repo changed");
                }
            }
        }
        match ran {
            // The lane may have a next PR: start it now, not a poll later.
            Ok(Ran::Job) => continue,
            Ok(Ran::Idle) => {}
            Err(e) => match e.downcast_ref::<RateLimited>() {
                // A webhook would only fail the same way: wait for the limit to lift.
                Some(limited) => {
                    tracing::warn!(installation = gh.id, %repo, wait_secs = limited.remaining().as_secs(), "GitHub's rate limit is used up, waiting");
                    tokio::time::sleep(limited.remaining()).await;
                    continue;
                }
                None => {
                    tracing::error!(installation = gh.id, %repo, error = %format!("{e:#}"), "tick failed")
                }
            },
        }
        // A tick soon after a change read GitHub where it may still show what was before, and
        // kept nothing of it: it runs again once the change has settled, not a poll later.
        let wait = match cached.reader.unkept.settles_in() {
            Some(left) => ctx.config.poll.min(left),
            None => ctx.config.poll,
        };
        ctx.wakers.wait(gh.id, &repo, wait).await;
        tokio::time::sleep_until(started + TICK_GAP).await;
    }
}

enum Ran {
    Job,
    Idle,
}

enum Outcome {
    Merged(String),
    /// The heads it judged, one per PR, bottom to top: what the exits record, so a reader can
    /// tell the ejection of an older head from one of the PR as it is.
    Ejected(EjectReason, Vec<String>),
    Held(Hold),
    /// The label was removed while the job ran.
    Cancelled,
    /// It was merged or closed outside the queue while the job ran.
    Left,
    /// A stack gained or lost a PR while the job ran: it runs again, in its place.
    Restarted(String),
    /// A fork PR's author pushed after it was queued: it leaves the queue, for a maintainer to
    /// queue the new commits.
    Pushed(String),
}

/// One turn of each of the repo's lanes, one per base branch: the default branch first, then
/// each other branch a queued PR merges into, or a lane still holds. A lane runs at most one job
/// a turn, so a busy branch does not starve another. The lanes run one after the other: they
/// share the repo's git cache.
async fn tick(ctx: &Ctx, gh: &dyn GitHub, sandbox: &dyn Sandbox, repo: &RepoName) -> Result<Ran> {
    let Some(mut read) = read_repo(ctx, gh, repo).await? else {
        return Ok(Ran::Idle);
    };
    let mut ran = Ran::Idle;
    let mut failed = None;
    let mut visited = BTreeSet::new();
    while let Some(trunk) = read.trunks().into_iter().find(|t| !visited.contains(t)) {
        visited.insert(trunk.clone());
        match tick_lane(ctx, gh, sandbox, repo, &read, &trunk).await {
            // The lane may have let a retargeted PR go, for the next lane to take.
            Ok(Ran::Idle) => {
                read.lanes = ctx.store.repo_lanes(gh.installation_id(), repo).await?;
                continue;
            }
            Ok(Ran::Job) => ran = Ran::Job,
            // The other lanes still get their turn.
            Err(e) if failed.is_none() => failed = Some(e),
            Err(e) => {
                let error = format!("{e:#}");
                tracing::error!(installation = gh.installation_id(), %repo, %trunk, %error, "tick failed");
            }
        }
        // A job takes a while: the next lane reads GitHub again.
        match read_repo(ctx, gh, repo).await? {
            Some(r) => read = r,
            None => break,
        }
    }
    match failed {
        Some(e) => Err(e),
        None => Ok(ran),
    }
}

/// What a tick reads of a repo once, for all its lanes.
struct RepoRead {
    settings: RepoSettings,
    /// The agent's review, as the workspace and the config file set it.
    review: ReviewSettings,
    snap: RepoSnapshot,
    units: Vec<Unit>,
    /// The repo's lanes as saved, each with its trunk.
    lanes: Vec<(String, Lane)>,
    gate: Option<mergepatrol_billing::Hold>,
    builders: Builders,
}

impl RepoRead {
    /// The branches with a lane to run: the default branch, each listed branch a queued unit
    /// merges into, and each with a saved lane: its PRs may have left, as GitHub closes the PRs
    /// of a deleted branch, or the branch left the list, and a drained lane goes.
    fn trunks(&self) -> Vec<String> {
        let others: BTreeSet<&String> = self
            .units
            .iter()
            .map(|u| self.lane_of(&u.base))
            .chain(self.lanes.iter().map(|(trunk, _)| trunk))
            .filter(|t| **t != self.snap.default_branch)
            .collect();
        let default = std::iter::once(self.snap.default_branch.clone());
        default.chain(others.into_iter().cloned()).collect()
    }

    /// The trunk of the lane a unit into `base` waits in. A branch without a queue is not
    /// listed in the settings, as a PR stacked by hand on another PR's branch: its units wait in
    /// the default branch's lane, held.
    fn lane_of<'a>(&'a self, base: &'a String) -> &'a String {
        match self.settings.queues(base, &self.snap.default_branch) {
            true => base,
            false => &self.snap.default_branch,
        }
    }

    fn lane(&self, trunk: &str) -> Lane {
        let saved = self.lanes.iter().find(|(t, _)| t == trunk);
        saved.map(|(_, lane)| lane.clone()).unwrap_or_default()
    }

    /// The units that merge into `trunk`. A PR retargeted from another branch joins only once
    /// that branch's lane has let it go, so its history reads in order.
    fn units_into(&self, trunk: &str) -> Vec<Unit> {
        let elsewhere = |number: PrNumber| {
            self.lanes
                .iter()
                .any(|(t, lane)| t != trunk && lane.entries.iter().any(|e| e.number == number))
        };
        self.units
            .iter()
            .filter(|u| self.lane_of(&u.base) == trunk && !elsewhere(u.number))
            .cloned()
            .collect()
    }
}

/// The repo's settings, labels, labeled PRs and lanes. `None` while the config file does not
/// parse: the queue is paused.
async fn read_repo(ctx: &Ctx, gh: &dyn GitHub, repo: &RepoName) -> Result<Option<RepoRead>> {
    let installation = gh.installation_id();
    let file = gh.config_file(repo).await?;
    let inherited = ctx
        .store
        .inherited(installation, &ctx.config.repo_defaults)
        .await?;
    let settings = match file.settings(&inherited) {
        Ok(s) => s,
        Err(e) => {
            // Paused: the settings it would run with are a guess.
            tracing::warn!(installation, %repo, error = %e, "the config file does not parse");
            ctx.store
                .set_config_error(installation, repo, Some(&e))
                .await?;
            return Ok(None);
        }
    };
    ctx.store.set_config_error(installation, repo, None).await?;
    let labels = settings.labels();
    let mut snap = gh.snapshot(repo, &labels).await?;
    let mut requeued = false;
    // Only an ejection caused by required checks records retry intent. Keeping
    // the failed label is required: removing it is an explicit opt-out.
    for pr in &snap.failed {
        if pr.has_label(&labels.trigger) || pr.is_cross_repository || pr.hold_reason().is_some() {
            continue;
        }
        let marker = format!("retry-checks:{}", labels.failed);
        let Some(failed_head) = ctx
            .store
            .label_head(installation, repo, pr.number, &marker)
            .await?
        else {
            continue;
        };
        if failed_head.is_empty() || failed_head == pr.head_ref_oid {
            continue;
        }
        // CI on the new head has finished with no required check failed. A required check CI
        // never ran on it is the queue's own run to judge, as a check a workflow runs only on a
        // PR with the trigger label, which this PR lost when it was ejected.
        let rules = gh.branch_rules(repo, &pr.base_ref_name).await?;
        let checks = gh.checks(repo, &pr.head_ref_oid).await?;
        // An optional status still pending, as a deploy preview, does not hold it.
        let required_running = match rules.checks.is_empty() {
            true => checks.by_name.values().any(|s| *s == CheckState::Pending),
            false => rules
                .checks
                .iter()
                .any(|n| checks.by_name.get(n) == Some(&CheckState::Pending)),
        };
        if checks.by_name.is_empty()
            || checks.verdict(&rules.checks).0 == CheckState::Failed
            || required_running
        {
            continue;
        }
        let running = match checks.workflows_running {
            Some(running) => running,
            None => gh.workflows_running(repo, &pr.head_ref_oid).await?,
        };
        if running {
            continue;
        }
        gh.add_label(repo, pr.number, &labels.trigger).await?;
        gh.remove_label(repo, pr.number, &labels.failed).await?;
        gh.sticky_comment(
            repo,
            pr.number,
            "CI on the new head finished with no required check failed. Queued again after the check failure.",
        )
        .await?;
        requeued = true;
    }
    // So a PR queued again joins on this tick, read with its new labels, and not on the next.
    if requeued {
        snap = gh.snapshot(repo, &labels).await?;
    }
    // So people find the labels in GitHub's picker, not only in the docs.
    for spec in labels.specs() {
        if snap.missing_labels.iter().any(|m| m == spec.name) {
            gh.create_label(repo, &spec).await?;
        }
    }
    let lanes = ctx.store.repo_lanes(installation, repo).await?;
    ctx.unpinned.keep_labeled(installation, repo, &snap.labeled);
    let units = units(gh, repo, &snap.labeled).await?;
    let units = label_layers(gh, repo, &labels, units, &lanes).await?;
    let layers: Vec<PullRequest> = units.iter().flat_map(|u| u.layers.clone()).collect();
    for pr in &layers {
        ctx.jobs
            .saw(installation, repo, pr.number, &pr.head_ref_oid);
    }
    let saved: Vec<Lane> = lanes.iter().map(|(_, lane)| lane.clone()).collect();
    let left = saved
        .iter()
        .flat_map(|lane| &lane.entries)
        .map(|e| e.number);
    let seen: Vec<PrNumber> = left.chain(layers.iter().map(|pr| pr.number)).collect();
    let builders = Builders::read(ctx, installation, repo, &seen).await?;
    ctx.prs
        .update(installation, repo, &saved, &layers, &builders);
    let gate = match &ctx.billing {
        Some(b) => {
            b.gate(installation, &repo.owner, snap.private, unix_now())
                .await?
        }
        None => None,
    };
    let saved = ctx.store.review_settings(installation).await?;
    let mut review = saved.clone().unwrap_or_default().with(&settings.review);
    // On by default, but a review needs the workspace's model key: without one, a workspace
    // that never chose waits for no review, rather than for a human in its place.
    if review.enabled && saved.is_none() && settings.review.enabled.is_none() {
        review.enabled = ctx
            .chatgpt
            .credential(
                &ctx.vault,
                Scope::Installation(installation),
                settings.agent.model(SpendTask::Review).0,
            )
            .await?
            .is_some();
    }
    // For the status to tell before a PR is queued: whether the billing gate covers the repo,
    // and which keys the agent's tasks need.
    let agent: Vec<AgentTask> = [
        (SpendTask::Rebase, true),
        (SpendTask::Fix, settings.fix_ci.allowed() > 0),
        (SpendTask::Review, review.enabled),
    ]
    .into_iter()
    .filter(|(_, runs)| *runs)
    .map(|(task, _)| AgentTask {
        task,
        provider: settings.agent.model(task).0,
    })
    .collect();
    ctx.store
        .set_repo_read(installation, repo, snap.private, &agent)
        .await?;
    Ok(Some(RepoRead {
        settings,
        review,
        snap,
        units,
        lanes,
        gate,
        builders,
    }))
}

/// Why a unit into `base` waits: the branch has no queue.
fn no_queue(base: &str, default_branch: &str, settings: &RepoSettings) -> Hold {
    let queues =
        std::iter::once(default_branch).chain(settings.branches.iter().map(String::as_str));
    Hold::NoQueue {
        base: base.to_owned(),
        queues: queues.map(str::to_owned).collect(),
    }
}

/// One lock per repo's git cache.
#[derive(Default)]
pub struct Caches(Mutex<HashMap<RepoName, Arc<tokio::sync::Mutex<()>>>>);

impl Caches {
    async fn lock(&self, repo: &RepoName) -> tokio::sync::OwnedMutexGuard<()> {
        let lock = {
            let mut locks = self.0.lock();
            locks.entry(repo.clone()).or_default().clone()
        };
        lock.lock_owned().await
    }
}

/// Why a unit waits for the agent's review, the queue's first gate: each PR's review of its
/// head, which a tick starts, then its review threads. `heads` are each layer's, bottom to top,
/// as (PR, head, unresolved review threads). A head that changes what an approved one did, as a
/// layer that a restack moved onto new layers below, keeps that approval.
async fn review_hold(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    review: &ReviewSettings,
    stacked: bool,
    heads: &[(PrNumber, &str, u32)],
    started: &mut bool,
) -> Result<Option<Hold>> {
    if !review.enabled {
        return Ok(None);
    }
    let mut statuses = Vec::with_capacity(heads.len());
    let mut unresolved_hold = None;
    for (i, &(number, head, unresolved)) in heads.iter().enumerate() {
        let latest = ctx
            .store
            .latest_review(key.installation_id, &key.repo, number)
            .await?;
        let status = match latest {
            // A stale review of the head the lane sees: the worker read GitHub before it
            // caught up. It runs again.
            Some(r) if r.head_sha == head && r.status != ReviewStatus::Stale => {
                // The author resolved every thread of what it sent back to them: it goes on.
                if resolved(&r, unresolved)
                    && none_open_now(gh, &key.repo, number).await
                    && ctx.store.approve_resolved(r.id).await?
                {
                    record(
                        ctx,
                        key,
                        number,
                        "review-resolved",
                        "the author resolved every comment",
                    )
                    .await?;
                    ReviewStatus::Approved
                } else {
                    r.status
                }
            }
            _ => {
                // A layer's own changes start at the layer below.
                let base = match i {
                    0 => key.trunk.as_str(),
                    _ => heads[i - 1].1,
                };
                let diff_id = match gh.diff_id(&key.repo, base, head).await {
                    Ok(id) => id,
                    Err(e) => {
                        tracing::warn!(repo = %key.repo, pr = number, error = %format!("{e:#}"), "could not read the PR's diff");
                        None
                    }
                };
                let unreviewed =
                    unreviewed(ctx, gh, key, number, base, head, diff_id.as_deref()).await?;
                let carried = match &unreviewed {
                    Unreviewed::Nothing { approved } => {
                        ctx.store
                            .carry_review(key.installation_id, &key.repo, number, approved, head)
                            .await?
                    }
                    _ => false,
                };
                if carried {
                    let why = "its changes are those of the head it approved";
                    record(ctx, key, number, "review-carried", why).await?;
                    ReviewStatus::Approved
                } else {
                    let since = match unreviewed {
                        Unreviewed::After(at) => {
                            let why = format!(
                                "it approved the changes up to {}: only the commits pushed after it are reviewed",
                                &at[..7.min(at.len())]
                            );
                            record(ctx, key, number, "review-since", &why).await?;
                            Some(at)
                        }
                        _ => None,
                    };
                    let r = ctx
                        .store
                        .start_review(
                            key.installation_id,
                            &key.repo,
                            number,
                            head,
                            diff_id.as_deref(),
                            since.as_deref(),
                        )
                        .await?;
                    // Woken by the caller once the lane is saved: a PR just queued is in it then.
                    *started = true;
                    r.status
                }
            }
        };
        statuses.push((number, status));
        if review.require_resolved && unresolved > 0 {
            let hold = Hold::UnresolvedThreads { count: unresolved };
            if unresolved_hold.is_none() {
                unresolved_hold = Some(match stacked {
                    true => Hold::Layer {
                        number,
                        hold: Box::new(hold),
                    },
                    false => hold,
                });
            }
        }
    }
    Ok(Hold::of_reviews(stacked, statuses).or(unresolved_hold))
}

/// What of a PR's new head the agent has yet to review.
#[derive(Debug, PartialEq)]
enum Unreviewed {
    /// Nothing: it changes what the head `approved` did, as a rebase keeps them.
    Nothing {
        approved: String,
    },
    /// The commits after this one of the head, which changes what an approved head did: the
    /// author pushed them on top, after a rebase or without one.
    After(String),
    All,
}

/// What of PR `number`'s new `head` the agent has yet to review, from the PR's newest finished
/// review, once that approved. `base` is where the PR's changes start, and `diff_id` the id of
/// `head`'s. A head whose older commits changed, as an amend, a squash or a resolved conflict
/// does, is reviewed whole, as is one GitHub cannot say enough about.
async fn unreviewed(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    number: PrNumber,
    base: &str,
    head: &str,
    diff_id: Option<&str>,
) -> Result<Unreviewed> {
    let reviews = ctx
        .store
        .reviews_of(key.installation_id, &key.repo, number, u32::MAX)
        .await?;
    // A review that has yet to finish is of a head the PR left.
    let finished = reviews.into_iter().find(|r| {
        !matches!(
            r.status,
            ReviewStatus::Pending | ReviewStatus::Running | ReviewStatus::Stale
        )
    });
    let Some(approved) = finished.filter(|r| r.status == ReviewStatus::Approved) else {
        return Ok(Unreviewed::All);
    };
    // An approved head without an id, as one changing more files than GitHub's compare lists,
    // is found only as itself under the new commits.
    let id = approved.diff_id.as_deref();
    if id.is_some() && diff_id == id {
        return Ok(Unreviewed::Nothing {
            approved: approved.head_sha,
        });
    }
    let after = approved_within(gh, &key.repo, base, &approved.head_sha, id, head);
    Ok(match after.await {
        Ok(Some(at)) => Unreviewed::After(at),
        Ok(None) => Unreviewed::All,
        Err(e) => {
            tracing::warn!(repo = %key.repo, pr = number, error = %format!("{e:#}"), "could not read the PR's commits");
            Unreviewed::All
        }
    })
}

/// The commit of `head` whose changes are those of `approved`, whose diff id is `id` if it has
/// one, with more commits on top of it: as many commits from `base` as `approved` has.
async fn approved_within(
    gh: &dyn GitHub,
    repo: &RepoName,
    base: &str,
    approved: &str,
    id: Option<&str>,
    head: &str,
) -> Result<Option<String>> {
    let Some(was) = gh.commits(repo, base, approved).await? else {
        return Ok(None);
    };
    let Some(now) = gh.commits(repo, base, head).await? else {
        return Ok(None);
    };
    let Some(at) = was.len().checked_sub(1).and_then(|i| now.get(i)) else {
        return Ok(None);
    };
    if now.len() == was.len() {
        return Ok(None);
    }
    // On the approved head itself, no rebase moved it.
    if at == approved || id.is_some() && gh.diff_id(repo, base, at).await?.as_deref() == id {
        return Ok(Some(at.clone()));
    }
    Ok(None)
}

/// Shows on GitHub that the review gate lets the PRs go on: MergeLoop dismisses the changes its
/// review asked for, and, when its review ran, approves each layer at the head it reviewed, of
/// `heads`, as (PR, head, unresolved threads), unless its approval still stands. Never a PR the
/// App opened, which GitHub won't let it approve. One that fails stays: GitHub turns the merge
/// down, and says why.
async fn pass_review(
    gh: &dyn GitHub,
    repo: &RepoName,
    reviewed: bool,
    layers: &[PullRequest],
    heads: &[(PrNumber, &str, u32)],
) {
    for pr in layers.iter().filter(|pr| pr.changes_requested_by_viewer()) {
        let why = "MergeLoop's review no longer holds this PR.";
        let dismissed = gh.dismiss_reviews_marked(repo, pr.number, &REVIEW_MARKS, why);
        if let Err(e) = dismissed.await {
            tracing::warn!(%repo, pr = pr.number, error = %format!("{e:#}"), "could not dismiss the review's request for changes");
        }
    }
    if !reviewed {
        return;
    }
    let unapproved = layers
        .iter()
        .filter(|pr| !pr.viewer_did_author && !pr.approved_by_viewer());
    for pr in unapproved {
        let Some(&(_, head, _)) = heads.iter().find(|(n, ..)| *n == pr.number) else {
            continue;
        };
        let short = &head[..7.min(head.len())];
        let body =
            format!("MergeLoop's review approves `{short}`: nothing it found holds this PR.");
        if let Err(e) = gh.approve(repo, pr.number, head, &body).await {
            tracing::warn!(%repo, pr = pr.number, error = %format!("{e:#}"), "could not approve the PR");
        }
    }
}

/// Whether GitHub has no unresolved thread on the PR now. The lane's read can predate the threads
/// a review just posted, and would let it on before its author saw them.
async fn none_open_now(gh: &dyn GitHub, repo: &RepoName, number: PrNumber) -> bool {
    match gh.unresolved_threads(repo, number).await {
        Ok(n) => n == 0,
        Err(e) => {
            tracing::warn!(%repo, pr = number, error = %format!("{e:#}"), "could not read the PR's unresolved threads");
            false
        }
    }
}

/// Whether the author resolved what the agent's review sent back to them alone: each finding
/// had a thread, and no thread on the PR is left open.
fn resolved(r: &mergepatrol_store::ReviewRecord, unresolved: u32) -> bool {
    r.status == ReviewStatus::Changes
        && r.answered_by.is_none()
        && unresolved == 0
        && r.findings.iter().any(|f| f.sent_back)
        && r.findings
            .iter()
            .filter(|f| f.sent_back)
            .all(|f| f.threaded)
}

/// The queue moved PRs to heads it made, as (PR, before, after): their approvals hold.
async fn carry_reviews(ctx: &Ctx, key: &LaneKey, moved: &[(PrNumber, &str, &str)]) -> Result<()> {
    for (number, before, after) in moved {
        ctx.store
            .carry_review(key.installation_id, &key.repo, *number, before, after)
            .await?;
    }
    Ok(())
}

/// The queue's agent changed PR `number` from `before` to `after`: an approval holds only once
/// the agent reviewed that change.
async fn review_change(
    ctx: &Ctx,
    key: &LaneKey,
    number: PrNumber,
    before: &str,
    after: &str,
) -> Result<()> {
    ctx.store
        .review_queue_change(key.installation_id, &key.repo, number, before, after)
        .await
}

/// Syncs the lane of `trunk` with GitHub, and runs its next job, if it has one.
async fn tick_lane(
    ctx: &Ctx,
    gh: &dyn GitHub,
    sandbox: &dyn Sandbox,
    repo: &RepoName,
    read: &RepoRead,
    trunk: &str,
) -> Result<Ran> {
    let installation = gh.installation_id();
    let settings = read.settings.clone();
    let mut units = read.units_into(trunk);
    let snap = lane_snapshot(gh, repo, read, trunk, &units).await?;
    let key = LaneKey {
        installation_id: installation,
        repo: repo.clone(),
        trunk: trunk.to_owned(),
    };
    let at = LaneRead {
        key: &key,
        snap: &snap,
        settings: &settings,
    };
    let mut lane = read.lane(trunk);
    if let Some(merge) = lane.merging.as_ref() {
        // Sync leaves active jobs alone. This job was interrupted, so any unmerged
        // entries must qualify again before we can submit another merge.
        for entry in &mut lane.entries {
            if entry.state == EntryState::Active {
                entry.state = EntryState::Waiting;
            }
        }
        if let Some((sha, prs)) = completed_merge(gh, repo, merge).await? {
            // Report a completed merge before sync sees that its PRs left the queue.
            let number = merge.number;
            merged(ctx, &settings, gh, &key, &prs, &sha).await?;
            lane.remove(number);
            lane.merging = None;
            ctx.store.save_lane(&key, &lane).await?;
            ctx.flakes.forget(&key, &prs);
            units.retain(|u| u.number != number);
        }
    }
    sync_lane(ctx, gh, read, at, &mut lane, &units, &[]).await?;
    if let Some(merge) = &lane.merging {
        if lane.batch_branch.is_none()
            && lane
                .entries
                .iter()
                .any(|e| e.number == merge.number && e.state == EntryState::Waiting)
        {
            lane.activate(merge.number);
        } else {
            // A held or departed PR has no merge to resume. A batch resumes as a whole below.
            lane.merging = None;
            ctx.store.save_lane(&key, &lane).await?;
        }
    }

    // Jobs run inside the tick, so a job still active here was cut short by a restart. A single
    // PR runs again. A batch picks up where it was, unless what it tests changed: then it is
    // built again.
    if let Some(branch) = lane.batch_branch.clone() {
        if let Some(batch) = built_batch(&lane, &snap, &units, branch.clone(), &settings.labels()) {
            run_batch(ctx, &settings, gh, &key, &snap, &mut lane, batch).await?;
            return Ok(Ran::Job);
        }
        gh.delete_branch(repo, &branch).await?;
        lane.stop();
        ctx.store.save_lane(&key, &lane).await?;
    }
    let mut next = lane.active();
    if next.is_empty() {
        next = lane.next(settings.batch_size);
    }
    let Some(&number) = next.first() else {
        // The default branch's lane stays, empty, on the dashboard. Another goes once drained.
        if trunk != read.snap.default_branch && lane == Lane::default() {
            ctx.store.delete_lane(&key).await?;
        }
        return Ok(Ran::Idle);
    };
    let unit = units
        .iter()
        .find(|u| u.number == number)
        .context("the lane's next entry is not on GitHub")?
        .clone();
    let rules = gh.branch_rules(repo, &key.trunk).await?;

    // GitHub merges a PR behind the trunk, which a batch's PRs are, unless the trunk is strict.
    if next.len() > 1 && !rules.strict {
        let ready = batchable(gh, repo, &units, &rules.checks, &next).await?;
        if let Some(batch) =
            build_batch(ctx, gh, &key, &snap, &mut lane, &ready, &settings.labels()).await?
        {
            run_batch(ctx, &settings, gh, &key, &snap, &mut lane, batch).await?;
            return Ok(Ran::Job);
        }
    }

    lane.activate(number);
    ctx.store.save_lane(&key, &lane).await?;

    let job = run_job(ctx, gh, sandbox, at, &read.review, &mut lane, &unit);
    let outcome = match job.await {
        Ok(o) => o,
        // Not the PR's fault, and likely to pass: it stays active, so the next tick runs it again.
        Err(e) if ctx.job_errors.failed(&key, number) < JOB_ERRORS_FOR => {
            return Err(e.context(format!("the job of #{number}")));
        }
        // Still not the PR's fault, so its ejection says what was. The job may have published
        // since the tick read the unit: the ejection records the heads as GitHub has them, and
        // the tick's own when it cannot be read.
        Err(e) => {
            let heads = match unit.branch_heads(gh, repo).await {
                Ok(heads) => heads,
                Err(_) => head_shas(&unit),
            };
            Outcome::Ejected(
                match AgentUnavailable::of(&e) {
                    Some(why) => EjectReason::AgentUnavailable(why.to_string()),
                    None => EjectReason::RebaseFailed(format!("{e:#}")),
                },
                heads,
            )
        }
    };
    ctx.job_errors.clear(&key, number);
    finish(ctx, &settings, gh, &key, &mut lane, &unit, outcome).await?;
    Ok(Ran::Job)
}

/// The snapshot as the lane of `trunk` sees it: its trunk's head. A lane with no PR left reads
/// none, as its branch may be gone.
async fn lane_snapshot(
    gh: &dyn GitHub,
    repo: &RepoName,
    read: &RepoRead,
    trunk: &str,
    units: &[Unit],
) -> Result<RepoSnapshot> {
    let trunk_sha = if trunk == read.snap.default_branch {
        read.snap.trunk_sha.clone()
    } else if units.is_empty() {
        String::new()
    } else {
        gh.branch_sha(repo, trunk).await?
    };
    Ok(RepoSnapshot {
        trunk_sha,
        ..read.snap.clone()
    })
}

/// While a job waits for checks, how often the repo's lanes take in the PRs labeled, unlabeled,
/// held or released meanwhile: as often as a tick would.
struct SyncWhileRunning(Instant);

impl SyncWhileRunning {
    fn new() -> Self {
        Self(Instant::now())
    }

    /// Syncs the repo's lanes with GitHub, if a poll has passed since the last time, so a PR
    /// labeled while the job waits shows its place in the queue. The job's own entries in `lane`
    /// stay as they are: the job sees to them. A lane whose sync fails stays as it was, for the
    /// next time: it is no failure of the job.
    async fn poll(&mut self, ctx: &Ctx, gh: &dyn GitHub, key: &LaneKey, lane: &mut Lane) {
        if self.0.elapsed() < ctx.config.poll {
            return;
        }
        self.0 = Instant::now();
        if let Err(e) = sync_while_running(ctx, gh, key, lane).await {
            let error = format!("{e:#}");
            tracing::warn!(installation = key.installation_id, repo = %key.repo, trunk = %key.trunk, %error, "could not sync the lanes while a job runs");
        }
    }
}

async fn sync_while_running(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    lane: &mut Lane,
) -> Result<()> {
    let Some(read) = read_repo(ctx, gh, &key.repo).await? else {
        return Ok(());
    };
    for trunk in read.trunks() {
        let units = read.units_into(&trunk);
        let snap = lane_snapshot(gh, &key.repo, &read, &trunk, &units).await?;
        if trunk == key.trunk {
            // On a copy: one that fails partway must not leave its entries for the job to save,
            // or the next sync would find them and say nothing of them.
            let running = lane.active();
            let mut synced = lane.clone();
            let at = LaneRead {
                key,
                snap: &snap,
                settings: &read.settings,
            };
            sync_lane(ctx, gh, &read, at, &mut synced, &units, &running).await?;
            *lane = synced;
            continue;
        }
        let mut other = read.lane(&trunk);
        // A merge or a batch that a restart cut short is that lane's own tick to see through.
        if other.merging.is_some() || other.batch_branch.is_some() {
            continue;
        }
        let other_key = LaneKey {
            trunk: trunk.clone(),
            ..key.clone()
        };
        let at = LaneRead {
            key: &other_key,
            snap: &snap,
            settings: &read.settings,
        };
        sync_lane(ctx, gh, &read, at, &mut other, &units, &[]).await?;
    }
    Ok(())
}

/// Makes the lane match `units`, the labeled PRs and stacks that merge into its trunk: each
/// joins, waits, goes on hold or leaves, with an event and a comment, and the lane is saved. The
/// entries of `running`, a job's that is under way, stay as they are.
async fn sync_lane(
    ctx: &Ctx,
    gh: &dyn GitHub,
    read: &RepoRead,
    at: LaneRead<'_>,
    lane: &mut Lane,
    units: &[Unit],
    running: &[PrNumber],
) -> Result<()> {
    let LaneRead {
        key,
        snap,
        settings,
    } = at;
    let installation = key.installation_id;
    let repo = &key.repo;
    let trunk = key.trunk.as_str();
    let gate = read.gate.clone();
    let labels = settings.labels();
    let units: Vec<&Unit> = units
        .iter()
        .filter(|u| !running.contains(&u.number))
        .collect();

    // A review this tick starts waits for the lane it is in: the worker is woken after the save.
    let mut started = false;

    let mut candidates = Vec::new();
    // The PRs this sync took out of the queue with a comment that says why.
    let mut dropped: HashSet<PrNumber> = HashSet::new();
    for &unit in &units {
        if unit.stacked && unit.layers.iter().any(|pr| pr.is_cross_repository) {
            let why = "Stacks with a PR from a fork are not supported yet.";
            eject(ctx, settings, gh, key, &unit.judged(), why, "fork").await?;
            dropped.extend(unit.prs());
            continue;
        }
        let mut pin = None;
        // A fork PR's head from its pull ref, which the PR's GraphQL lags behind.
        let mut top = unit.top().clone();
        if unit.fork() {
            top.head_ref_oid = gh.pull_head(repo, top.number).await?;
            match fork_pin(ctx, key, lane, &top, &labels.trigger).await? {
                Pin::Keep => {}
                Pin::Join(head) => pin = Some(head),
                Pin::Wait => continue,
                Pin::Drop { kind, why } => {
                    drop_fork(ctx, settings, gh, key, unit.number, kind, &why).await?;
                    dropped.insert(unit.number);
                    continue;
                }
            }
        }
        let hold = if let Some(gate) = &gate {
            Some(gate.reason.clone())
        } else if unit.base != trunk {
            Some(no_queue(&unit.base, &read.snap.default_branch, settings))
        } else if let Some(draft) = unit.hold_reason().filter(|h| *h.innermost() == Hold::Draft) {
            Some(draft)
        } else if let Some(reason) = match lane.is_active(unit.number) {
            // The lane's own job has it: a restart cut it short, or it runs in a batch.
            true => None,
            false => prep::hold(ctx, gh, key, snap, settings, unit).await?,
        } {
            Some(reason)
        } else if let Some(reason) = {
            let heads: Vec<(PrNumber, &str, u32)> = unit
                .layers
                .iter()
                .map(|pr| match pr.number == top.number {
                    true => (pr.number, top.head_ref_oid.as_str(), top.unresolved_threads),
                    false => (pr.number, pr.head_ref_oid.as_str(), pr.unresolved_threads),
                })
                .collect();
            let hold = review_hold(
                ctx,
                gh,
                key,
                &read.review,
                unit.stacked,
                &heads,
                &mut started,
            )
            .await?;
            if hold.is_none() {
                pass_review(gh, repo, read.review.enabled, &unit.layers, &heads).await;
            }
            hold
        } {
            Some(reason)
        } else if let Some(reason) = unit.hold_reason() {
            Some(reason)
        } else if unit.fork() {
            match fork_block(gh, key, &snap.trunk_sha, &top).await? {
                Some(Block::Hold(reason)) => Some(reason),
                Some(Block::Eject(why)) => {
                    let why = format!("Ejected: {why}.");
                    eject(ctx, settings, gh, key, &unit.judged(), &why, "fork").await?;
                    dropped.extend(unit.prs());
                    continue;
                }
                None => None,
            }
        } else {
            None
        };
        candidates.push(Candidate {
            number: unit.number,
            priority: unit.layers.iter().any(|pr| pr.has_label(&labels.priority)),
            hold,
            summary: PrSummary {
                fixes: unit.layers.iter().map(|pr| pr.fix_commits).sum(),
                fix_budget: match unit.fork() {
                    true => 0,
                    false => settings.fix_ci.allowed(),
                },
                stack: match unit.stacked {
                    true => unit
                        .layers
                        .iter()
                        .map(|pr| (pr.number, read.builders.summary(pr)).into())
                        .collect(),
                    false => Vec::new(),
                },
                ..read.builders.summary(&unit.layers[0])
            },
            layers: if unit.stacked { unit.prs() } else { Vec::new() },
            pin,
            labeled: match unit.stacked {
                true => unit
                    .layers
                    .iter()
                    .filter(|pr| pr.has_label(&labels.trigger))
                    .map(|pr| pr.number)
                    .collect(),
                false => Vec::new(),
            },
        });
    }

    // A running job's entries stay as they are.
    for e in lane.entries.iter().filter(|e| running.contains(&e.number)) {
        candidates.push(Candidate {
            number: e.number,
            priority: e.priority,
            hold: None,
            summary: e.summary.clone(),
            layers: e.layers.clone(),
            pin: None,
            labeled: e.labeled.clone(),
        });
    }

    // The PRs of each entry, also of those that leave the lane now.
    let mut prs_of: HashMap<PrNumber, Vec<PrNumber>> =
        lane.entries.iter().map(|e| (e.number, e.prs())).collect();
    prs_of.extend(units.iter().map(|u| (u.number, u.prs())));
    let prs_of = |n: PrNumber| prs_of.get(&n).cloned().unwrap_or(vec![n]);
    // A PR still in the queue, in another entry, has not left it.
    let queued: HashSet<PrNumber> = candidates.iter().flat_map(|c| prs_of(c.number)).collect();
    let getting_ready: HashSet<PrNumber> = lane
        .entries
        .iter()
        .filter(|e| matches!(&e.state, EntryState::Held(h) if h.of_prep()))
        .map(|e| e.number)
        .collect();
    // Each entry's PRs before the sync: a stack's layers join and leave it while it stays.
    let before: HashMap<PrNumber, Vec<PrNumber>> =
        lane.entries.iter().map(|e| (e.number, e.prs())).collect();
    // Each entry's comment, the last its changes call for.
    let mut comments: Vec<(PrNumber, String)> = Vec::new();
    for change in lane.sync(&candidates) {
        let (number, kind, message, comment) = match change {
            LaneChange::Enqueued(n) => {
                if let Some(b) = &ctx.billing {
                    let unit = units.iter().find(|u| u.number == n);
                    let authors = unit.map(|u| u.authors(&read.builders));
                    let authors = authors.unwrap_or_default();
                    b.queued(installation, snap.private, &authors, unix_now())
                        .await?;
                }
                (
                    n,
                    "enqueued",
                    "added to the queue".to_owned(),
                    Some(ENQUEUED.to_owned()),
                )
            }
            LaneChange::Dequeued { number, .. } => {
                ctx.job_errors.clear(key, number);
                let left = exit_left(ctx, gh, key, &prs_of(number)).await?;
                let left: Vec<PrNumber> = left
                    .into_iter()
                    .filter(|n| !queued.contains(n) && !dropped.contains(n))
                    .collect();
                comment_left(gh, repo, &labels.trigger, &left).await;
                continue;
            }
            LaneChange::Held { number, reason } => {
                let comment = match &gate {
                    Some(g) if g.reason == reason => Some(g.comment.clone()),
                    // The agent's review, and a human's answer to it, are on the PR already. How
                    // many comments are unresolved is not: it says so as the count changes. Nor
                    // is a review that failed before it could post one.
                    _ if reason.of_review()
                        && !matches!(
                            reason.innermost(),
                            Hold::UnresolvedThreads { .. } | Hold::ReviewFailed
                        ) =>
                    {
                        None
                    }
                    // Once as it starts: each step after shows on the dashboard.
                    _ if reason.of_prep() => {
                        (!getting_ready.contains(&number)).then(|| GETTING_READY.to_owned())
                    }
                    _ => Some(on_hold(&reason)),
                };
                (number, "held", reason.to_string(), comment)
            }
            LaneChange::Released(n) => (
                n,
                "released",
                "can merge again".to_owned(),
                Some("No longer on hold. Waiting in its place in the queue.".to_owned()),
            ),
        };
        record_all(ctx, key, &prs_of(number), kind, &message).await?;
        if let Some(comment) = comment {
            comments.retain(|(n, _)| *n != number);
            comments.push((number, comment));
        }
    }
    // The layers that joined or left a stack that stays, which its own changes do not cover.
    let mut joined_comments: Vec<(Vec<PrNumber>, String)> = Vec::new();
    for e in lane.entries.clone() {
        let Some(old) = before.get(&e.number) else {
            continue;
        };
        let now = e.prs();
        let left: Vec<PrNumber> = old.iter().filter(|n| !now.contains(n)).copied().collect();
        let joined: Vec<PrNumber> = now.iter().filter(|n| !old.contains(n)).copied().collect();
        if !left.is_empty() {
            let left = exit_left(ctx, gh, key, &left).await?;
            let left: Vec<PrNumber> = left
                .into_iter()
                .filter(|n| !queued.contains(n) && !dropped.contains(n))
                .collect();
            comment_left(gh, repo, &labels.trigger, &left).await;
        }
        if !joined.is_empty() {
            record_all(ctx, key, &joined, "enqueued", "added to the queue").await?;
            // A stack entry's standing comment covers its existing layers, but newly joined
            // layers may still show a stale pre-stack comment. Refresh those layers directly.
            if let Some(comment) = standing(&e.state, gate.as_ref()) {
                joined_comments.push((joined, comment));
            }
        }
    }
    for (number, comment) in comments {
        comment_all(gh, repo, &prs_of(number), &comment).await?;
    }
    for (prs, comment) in joined_comments {
        comment_all(gh, repo, &prs, &comment).await?;
    }
    ctx.store.save_lane(key, lane).await?;
    if started {
        ctx.reviews.notify_one();
    }
    Ok(())
}

/// What the queue merges as one: a PR, or a stack of PRs, which GitHub merges all at once.
#[derive(Clone, Debug)]
pub(crate) struct Unit {
    /// The PR's number, or the stack's.
    pub(crate) number: PrNumber,
    /// The branch it merges into: the PR's base, or the stack's.
    base: String,
    /// A stack's open PRs, bottom to top, or the PR alone.
    layers: Vec<PullRequest>,
    stacked: bool,
}

impl Unit {
    /// The PR that GitHub merges: a stack's top layer, which merges every layer below it.
    fn top(&self) -> &PullRequest {
        self.layers.last().expect("a unit has a PR")
    }

    fn prs(&self) -> Vec<PrNumber> {
        self.layers.iter().map(|pr| pr.number).collect()
    }

    /// Each PR, with the head it has.
    fn judged(&self) -> Vec<(PrNumber, Option<&str>)> {
        let layers = self.layers.iter();
        layers
            .map(|pr| (pr.number, Some(pr.head_ref_oid.as_str())))
            .collect()
    }

    /// A PR from a fork, whose author is not trusted: the queue never batches it, runs no agent
    /// on it, and merges only a head it was queued at or published itself.
    fn fork(&self) -> bool {
        !self.stacked && self.top().is_cross_repository
    }

    /// How comments name it: `#7`, or a stack's layers, `#7, #8, #9`.
    fn refs(&self) -> String {
        let refs: Vec<String> = self
            .layers
            .iter()
            .map(|pr| format!("#{}", pr.number))
            .collect();
        refs.join(", ")
    }

    /// Whether every PR of it has `label`: MergeLoop put the trigger on each layer of a stack it
    /// queued, so a layer without it had it taken off by a person.
    fn has_label(&self, label: &str) -> bool {
        self.layers.iter().all(|pr| pr.has_label(label))
    }

    /// The people whose PRs it has: who opened them, or the developer behind a PR the lane
    /// built. No App, nor a deleted account.
    fn authors(&self, builders: &Builders) -> Vec<String> {
        let mut authors: Vec<String> = self
            .layers
            .iter()
            .filter_map(|pr| builders.summary(pr).author)
            .filter(|a| !a.bot)
            .map(|a| a.login)
            .collect();
        authors.sort();
        authors.dedup();
        authors
    }

    /// Why GitHub would not merge it yet: a stack waits for every layer.
    fn hold_reason(&self) -> Option<Hold> {
        self.layers.iter().find_map(|pr| {
            let reason = pr.hold_reason()?;
            Some(if self.stacked {
                Hold::Layer {
                    number: pr.number,
                    hold: Box::new(reason),
                }
            } else {
                reason
            })
        })
    }

    /// Whether the agent may change it: it has `label`, merges into `trunk` as the same unit, and
    /// no PR of it is closed or from a fork.
    fn fixable(&self, label: &str, trunk: &str) -> bool {
        let stack = self.stacked.then_some(self.number);
        self.has_label(label)
            && self.layers.iter().all(|pr| {
                pr.is_open()
                    && !pr.is_cross_repository
                    && pr.stack.as_ref().map(|s| s.number) == stack
                    && pr.merges_into() == trunk
            })
    }

    /// How many fixes its PRs used, of the one budget they share.
    async fn fixes_used(&self, gh: &dyn GitHub, repo: &RepoName) -> Result<u32> {
        let mut used = 0;
        for pr in &self.layers {
            used += gh.fixes_used(repo, pr.number).await?;
        }
        Ok(used)
    }

    /// What layer `layer` sits on: the layer below's head, or the trunk's.
    async fn below(&self, gh: &dyn GitHub, key: &LaneKey, layer: usize) -> Result<String> {
        match layer {
            0 => gh.branch_sha(&key.repo, &key.trunk).await,
            _ => Ok(self.layers[layer - 1].head_ref_oid.clone()),
        }
    }

    /// The unit as GitHub shows it now.
    async fn refreshed(&self, gh: &dyn GitHub, repo: &RepoName) -> Result<Unit> {
        let mut layers = Vec::with_capacity(self.layers.len());
        for pr in &self.layers {
            layers.push(gh.pull_request(repo, pr.number).await?);
        }
        Ok(Unit {
            layers,
            ..self.clone()
        })
    }

    /// The branch a refreshed unit merges into now, if it is not `trunk`: it was retargeted,
    /// and leaves this lane for that branch's.
    fn retargeted(&self, trunk: &str) -> Option<String> {
        let base = self.layers[0].merges_into();
        (base != trunk).then(|| format!("{} now targets `{base}`", self.refs()))
    }

    /// How the stack changed since this unit was read: a PR joined or left it.
    async fn reshaped(&self, gh: &dyn GitHub, repo: &RepoName) -> Result<Option<String>> {
        if !self.stacked || gh.stack_layers(repo, self.number).await? == self.prs() {
            return Ok(None);
        }
        Ok(Some(format!("the stack of {} changed", self.refs())))
    }

    /// Each layer's branch head on GitHub, bottom to top.
    async fn branch_heads(&self, gh: &dyn GitHub, repo: &RepoName) -> Result<Vec<String>> {
        let mut heads = Vec::with_capacity(self.layers.len());
        for pr in &self.layers {
            heads.push(pr_head(gh, repo, pr).await?);
        }
        Ok(heads)
    }
}

/// A PR's head on GitHub now: its branch's, or for a fork PR, its pull ref's.
async fn pr_head(gh: &dyn GitHub, repo: &RepoName, pr: &PullRequest) -> Result<String> {
    match pr.is_cross_repository {
        true => gh.pull_head(repo, pr.number).await,
        false => gh.branch_sha(repo, &pr.head_ref_name).await,
    }
}

/// What the queue does with a fork PR's head, as the PR's pull ref shows it.
enum Pin {
    /// In the lane, at a head it may merge.
    Keep,
    /// Joins the lane at this head, the one its label went on at.
    Join(String),
    /// Not yet in the lane: its pin has not come, or the pull ref does not show it yet.
    Wait,
    /// Leaves the queue.
    Drop { kind: &'static str, why: String },
}

/// What a fork PR's author pushed after a maintainer queued it, nobody queued: the queue merges
/// only the head the label went on at, and the heads it published itself. The pin comes from
/// the `labeled` webhook; only without webhooks is it the head at first sight.
async fn fork_pin(
    ctx: &Ctx,
    key: &LaneKey,
    lane: &mut Lane,
    pr: &PullRequest,
    label: &str,
) -> Result<Pin> {
    let head = &pr.head_ref_oid;
    if let Some(entry) = lane.entries.iter().find(|e| e.number == pr.number) {
        return Ok(match entry.heads.contains(head) {
            true => Pin::Keep,
            // Queued before the queue pinned fork PRs.
            false if entry.heads.is_empty() => {
                lane.accept(pr.number, head);
                Pin::Keep
            }
            false => Pin::Drop {
                kind: "pushed",
                why: "new commits were pushed to it after it was queued".into(),
            },
        });
    }
    let labeled = ctx
        .store
        .label_head(key.installation_id, &key.repo, pr.number, label)
        .await?;
    let pin = match labeled {
        Some(pin) => Some(pin),
        None if !webhooks(ctx).await? => Some(head.clone()),
        None => None,
    };
    if pin.as_ref() == Some(head) {
        ctx.unpinned.forget(key, pr.number);
        return Ok(Pin::Join(head.clone()));
    }
    // The webhook may come after the poll, and the pull ref may lag behind the label.
    if ctx.unpinned.waited(key, pr.number) < PIN_WAIT {
        return Ok(Pin::Wait);
    }
    ctx.unpinned.forget(key, pr.number);
    Ok(match pin {
        Some(_) => Pin::Drop {
            kind: "pushed",
            why: "new commits were pushed to it after its label went on".into(),
        },
        None => Pin::Drop {
            kind: "unpinned",
            why: "GitHub sent no webhook for its label, so MergeLoop cannot tell which commits were queued".into(),
        },
    })
}

/// Whether GitHub delivers webhooks to this MergeLoop: it does only with a secret, and to https.
pub(crate) async fn webhooks(ctx: &Ctx) -> Result<bool> {
    let secret = app_credentials(ctx)
        .await?
        .is_some_and(|app| app.webhook_secret.is_some());
    Ok(secret && ctx.config.public_url.starts_with("https://"))
}

/// Takes a fork PR out of the queue, for a maintainer to queue it as it is now.
async fn drop_fork(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    number: PrNumber,
    kind: &str,
    why: &str,
) -> Result<()> {
    let labels = settings.labels();
    record(ctx, key, number, kind, why).await?;
    gh.remove_label(&key.repo, number, &labels.trigger).await?;
    gh.remove_label(&key.repo, number, &labels.priority).await?;
    let comment = format!(
        "Dequeued: {why}. MergeLoop merges a PR from a fork only as it was when its label went on. Add `{}` again to queue it as it is now.",
        labels.trigger
    );
    gh.sticky_comment(&key.repo, number, &comment).await
}

/// What stops the queue from taking a fork PR on.
#[derive(Debug, PartialEq, Eq)]
enum Block {
    /// A maintainer, or the author, can lift it without a push.
    Hold(Hold),
    /// Only the author's push can mend it, which drops the PR from the queue anyway.
    Eject(String),
}

/// Why the queue cannot take fork PR `pr` on now, onto the trunk at `trunk_sha`. A PR already on
/// the trunk, or that merges as it is, needs nothing pushed to its fork.
async fn fork_block(
    gh: &dyn GitHub,
    key: &LaneKey,
    trunk_sha: &str,
    pr: &PullRequest,
) -> Result<Option<Block>> {
    let repo = &key.repo;
    let trunk = &key.trunk;
    if gh.awaiting_approval(repo, &pr.head_ref_oid).await? {
        return Ok(Some(Block::Hold(Hold::WorkflowApproval)));
    }
    if !gh.behind(repo, trunk_sha, &pr.head_ref_oid).await? || green_and_clean(gh, key, pr).await? {
        return Ok(None);
    }
    let rebase_it = format!("rebase it onto `{trunk}` yourself");
    let org = pr
        .head_repository
        .as_ref()
        .map(|r| r.owner.kind == "Organization");
    Ok(match org {
        None => Some(Block::Eject(format!(
            "it is behind `{trunk}`, and its fork is gone, so MergeLoop cannot push a rebase"
        ))),
        Some(true) => Some(Block::Eject(format!(
            "it is behind `{trunk}`, and MergeLoop cannot push to a fork that an organization owns: {rebase_it}"
        ))),
        Some(false)
            if gh
                .changes_under(repo, pr.number, ".github/workflows/")
                .await? =>
        {
            Some(Block::Eject(format!(
                "it is behind `{trunk}`, and it changes workflow files, which GitHub does not let MergeLoop push to a fork: {rebase_it}"
            )))
        }
        Some(false) if !pr.maintainer_can_modify => Some(Block::Hold(Hold::ForkEditsOff {
            trunk: trunk.clone(),
        })),
        Some(false) => None,
    })
}

/// The queue's units: each labeled PR, and each stack with a labeled layer, with all its open
/// layers. In the order of `labeled`, a stack where its first labeled layer is.
pub(crate) async fn units(
    gh: &dyn GitHub,
    repo: &RepoName,
    labeled: &[PullRequest],
) -> Result<Vec<Unit>> {
    let mut units: Vec<Unit> = Vec::new();
    for pr in labeled {
        let Some(stack) = &pr.stack else {
            units.push(Unit {
                number: pr.number,
                base: pr.base_ref_name.clone(),
                layers: vec![pr.clone()],
                stacked: false,
            });
            continue;
        };
        if units.iter().any(|u| u.number == stack.number) {
            continue;
        }
        let mut layers = Vec::new();
        for n in gh.stack_layers(repo, stack.number).await? {
            layers.push(match labeled.iter().find(|p| p.number == n) {
                Some(p) => p.clone(),
                None => gh.pull_request(repo, n).await?,
            });
        }
        if layers.is_empty() {
            continue;
        }
        units.push(Unit {
            number: stack.number,
            base: stack.base_ref_name.clone(),
            layers,
            stacked: true,
        });
    }
    Ok(units)
}

/// Puts `trigger` on every layer of each stack in `units`, so a workflow that runs its checks
/// only on a PR with the label runs them on each layer the stack merges. A layer the stack's
/// queue entry in `lanes` saved as labeled, now without the label, had it taken off by a person:
/// the stack leaves the queue, and its other layers lose the label too.
async fn label_layers(
    gh: &dyn GitHub,
    repo: &RepoName,
    labels: &Labels,
    units: Vec<Unit>,
    lanes: &[(String, Lane)],
) -> Result<Vec<Unit>> {
    let mut kept = Vec::with_capacity(units.len());
    let trigger = labels.trigger.as_str();
    for mut unit in units {
        // A stack with a PR from a fork is ejected as it is: a label would start that PR's
        // label-gated workflows on code nobody approved.
        if !unit.stacked || unit.layers.iter().any(|pr| pr.is_cross_repository) {
            kept.push(unit);
            continue;
        }
        let queued: Vec<PrNumber> = lanes
            .iter()
            .flat_map(|(_, lane)| &lane.entries)
            .filter(|e| e.number == unit.number)
            .flat_map(|e| e.labeled.clone())
            .collect();
        let unlabeled = |pr: &PullRequest| !pr.has_label(trigger);
        if unit
            .layers
            .iter()
            .any(|pr| unlabeled(pr) && queued.contains(&pr.number))
        {
            for pr in unit.layers.iter().filter(|pr| !unlabeled(pr)) {
                gh.remove_label(repo, pr.number, trigger).await?;
            }
            continue;
        }
        for pr in unit.layers.iter_mut() {
            if unlabeled(pr) {
                gh.add_label(repo, pr.number, trigger).await?;
                pr.labels.push(trigger.to_owned());
            }
            if pr.has_label(&labels.failed) {
                gh.remove_label(repo, pr.number, &labels.failed).await?;
                pr.labels.retain(|l| *l != labels.failed);
            }
        }
        kept.push(unit);
    }
    Ok(kept)
}

async fn record_all(
    ctx: &Ctx,
    key: &LaneKey,
    prs: &[PrNumber],
    kind: &str,
    message: &str,
) -> Result<()> {
    for n in prs {
        record(ctx, key, *n, kind, message).await?;
    }
    Ok(())
}

/// Each of `prs` left the queue.
async fn exit_all(
    ctx: &Ctx,
    key: &LaneKey,
    prs: &[PrNumber],
    outcome: &str,
    detail: &str,
    reason: Option<&str>,
) -> Result<()> {
    for n in prs {
        exit(ctx, key, *n, outcome, detail, reason, None).await?;
    }
    Ok(())
}

/// `exit_all`, but for the PRs whose exit is not recorded yet. A tick cut short after an exit,
/// before it saved the lane, left the PR in it: the next tick sees it leave again, or sees its
/// merge through again.
async fn exit_once(
    ctx: &Ctx,
    key: &LaneKey,
    prs: &[PrNumber],
    outcome: &str,
    detail: &str,
) -> Result<Vec<PrNumber>> {
    let mut fresh = Vec::new();
    for n in prs {
        match ctx.store.has_left(key, *n).await? {
            true => tracing::info!(repo = %key.repo, pr = n, outcome, "already left the queue"),
            false => fresh.push(*n),
        }
    }
    exit_all(ctx, key, &fresh, outcome, detail, None).await?;
    Ok(fresh)
}

/// `exit_once` for PRs that left the queue without MergeLoop merging them: one merged on GitHub
/// meanwhile left `merged-outside`, as its comment says, and the rest were dequeued. Only
/// MergeLoop's own merges count as `merged` in its stats.
async fn exit_left(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    prs: &[PrNumber],
) -> Result<Vec<PrNumber>> {
    let mut fresh = Vec::new();
    for &n in prs {
        if ctx.store.has_left(key, n).await? {
            tracing::info!(repo = %key.repo, pr = n, outcome = "dequeued", "already left the queue");
            continue;
        }
        // A read that fails is tried again next tick: it must not record a merged PR as dequeued.
        let pr = gh.pull_request(&key.repo, n).await?;
        match pr.state.as_str() {
            "MERGED" => {
                let sha = gh.merged_as(&key.repo, n, &pr.head_ref_oid).await?;
                exit(
                    ctx,
                    key,
                    n,
                    "merged-outside",
                    sha.as_deref().unwrap_or_default(),
                    None,
                    None,
                )
                .await?;
            }
            _ => exit(ctx, key, n, "dequeued", "left the queue", None, None).await?,
        }
        fresh.push(n);
    }
    Ok(fresh)
}

/// What the comment of PR `number`, which left the queue, says now that it did: why, as GitHub
/// shows it. `None` for a PR still open with `label` on, as one queued again.
async fn left_comment(
    gh: &dyn GitHub,
    repo: &RepoName,
    label: &str,
    number: PrNumber,
) -> Result<Option<String>> {
    let pr = gh.pull_request(repo, number).await?;
    Ok(match pr.state.as_str() {
        "MERGED" => Some(match gh.merged_as(repo, number, &pr.head_ref_oid).await? {
            Some(sha) => format!("Merged outside MergeLoop as {sha}."),
            None => "Merged outside MergeLoop.".to_owned(),
        }),
        "CLOSED" => Some("Left the queue: it was closed.".to_owned()),
        _ if !pr.has_label(label) => Some(format!(
            "Left the queue: the `{label}` label was removed. Add it again to queue it."
        )),
        _ => None,
    })
}

/// Writes on each of `prs` that it left the queue, and why. The PRs left already: a comment that
/// fails is not worth undoing that for.
async fn comment_left(gh: &dyn GitHub, repo: &RepoName, label: &str, prs: &[PrNumber]) {
    for n in prs {
        let written = match left_comment(gh, repo, label, *n).await {
            Ok(Some(comment)) => gh.sticky_comment(repo, *n, &comment).await,
            Ok(None) => Ok(()),
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            tracing::warn!(%repo, pr = n, error = %format!("{e:#}"), "could not say that the PR left the queue");
        }
    }
}

async fn comment_all(gh: &dyn GitHub, repo: &RepoName, prs: &[PrNumber], body: &str) -> Result<()> {
    try_join_all(prs.iter().map(|n| gh.sticky_comment(repo, *n, body))).await?;
    Ok(())
}

/// The units of `next` that can join a batch as they are, in order, up to the first that cannot:
/// GitHub must merge each without a rebase, so the required checks of each of its PRs passed.
async fn batchable(
    gh: &dyn GitHub,
    repo: &RepoName,
    units: &[Unit],
    required: &[String],
    next: &[PrNumber],
) -> Result<Vec<Unit>> {
    let mut ready = Vec::new();
    'next: for number in next {
        let Some(unit) = units.iter().find(|u| u.number == *number) else {
            break;
        };
        // A batch's draft PR runs CI with the repo's secrets, which a fork's code must not get.
        if unit.fork() {
            break;
        }
        for pr in &unit.layers {
            let checks = gh.checks(repo, &pr.head_ref_oid).await?;
            if checks.verdict(required).0 != CheckState::Passed {
                break 'next;
            }
        }
        ready.push(unit.clone());
    }
    Ok(ready)
}

/// Whether a rebase of `unit` would only cost a run of CI: a lone PR behind the trunk that GitHub
/// merges as it is. A suspect of a failed batch rebases all the same, to learn whether it is what
/// broke the batch.
async fn merges_as_is(gh: &dyn GitHub, key: &LaneKey, lane: &Lane, unit: &Unit) -> Result<bool> {
    let pr = unit.top();
    let suspect = lane
        .bisect
        .as_ref()
        .is_some_and(|b| b.suspects.contains(&unit.number));
    if unit.stacked || suspect {
        return Ok(false);
    }
    let trunk = gh.branch_sha(&key.repo, &key.trunk).await?;
    Ok(gh.behind(&key.repo, &trunk, &pr.head_ref_oid).await?
        && green_and_clean(gh, key, pr).await?)
}

/// Whether GitHub merges `pr` as it is: no conflict, a trunk that is not strict, and its checks
/// passed on its head.
async fn green_and_clean(gh: &dyn GitHub, key: &LaneKey, pr: &PullRequest) -> Result<bool> {
    let repo = &key.repo;
    if pr.conflicting {
        return Ok(false);
    }
    let rules = gh.branch_rules(repo, &key.trunk).await?;
    if rules.strict {
        return Ok(false);
    }
    // With none required, an empty list of checks would pass: CI may not have started.
    let checks = gh.checks(repo, &pr.head_ref_oid).await?;
    Ok(!checks.by_name.is_empty() && checks.verdict(&rules.checks).0 == CheckState::Passed)
}

async fn finish(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    lane: &mut Lane,
    unit: &Unit,
    outcome: Outcome,
) -> Result<()> {
    let repo = &key.repo;
    let prs = unit.prs();
    lane.merging = None;
    let left = !matches!(outcome, Outcome::Held(_) | Outcome::Restarted(_));
    match outcome {
        Outcome::Merged(sha) => {
            lane.remove(unit.number);
            merged(ctx, settings, gh, key, &prs, &sha).await?
        }
        Outcome::Ejected(reason, heads) => {
            if reason.judged_checks() {
                keep_check_listings(ctx, gh, key, &prs, &heads).await;
            }
            lane.eject(unit.number);
            let judged: Vec<(PrNumber, Option<&str>)> = prs
                .iter()
                .enumerate()
                .map(|(i, n)| (*n, heads.get(i).map(String::as_str)))
                .collect();
            eject(
                ctx,
                settings,
                gh,
                key,
                &judged,
                &format!("Ejected: {reason}."),
                reason.kind(),
            )
            .await?;
        }
        Outcome::Held(reason) => {
            lane.hold(unit.number, reason.clone());
            record_all(ctx, key, &prs, "held", &reason.to_string()).await?;
            comment_all(gh, repo, &prs, &on_hold(&reason)).await?;
        }
        Outcome::Cancelled => {
            // A person took the label off one layer: take it off the rest, or the next read
            // would find a labelled stack with no queue entry and queue it again.
            for &pr in &prs {
                gh.remove_label(repo, pr, &settings.label).await?;
            }
            lane.remove(unit.number);
            exit_all(ctx, key, &prs, "cancelled", "the label was removed", None).await?;
            comment_left(gh, repo, &settings.label, &prs).await;
        }
        Outcome::Left => {
            lane.remove(unit.number);
            let left = exit_left(ctx, gh, key, &prs).await?;
            comment_left(gh, repo, &settings.label, &left).await;
        }
        Outcome::Restarted(why) => {
            lane.stop();
            record_all(ctx, key, &prs, "restarted", &why).await?;
        }
        Outcome::Pushed(why) => {
            lane.remove(unit.number);
            drop_fork(ctx, settings, gh, key, unit.number, "pushed", &why).await?;
            exit(ctx, key, unit.number, "dequeued", &why, None, None).await?;
        }
    }
    ctx.store.save_lane(key, lane).await?;
    // Only once the lane is saved: until then a retry of the merge's cleanup writes the comment
    // again, and needs the notes.
    if left {
        ctx.flakes.forget(key, &prs);
    }
    Ok(())
}

/// The entry `number` merged as `sha`, with its PRs `prs`. The caller forgets their flake notes once
/// the lane is saved: a retry of this reports with them again.
async fn merged(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    prs: &[PrNumber],
    sha: &str,
) -> Result<()> {
    let repo = &key.repo;
    exit_once(ctx, key, prs, "merged", sha).await?;
    let labels = settings.labels();
    try_join_all(prs.iter().map(|n| {
        let body = match ctx.flakes.notes(key, *n) {
            Some(note) => format!("Merged as {sha}.\n\n{note}"),
            None => format!("Merged as {sha}."),
        };
        async move { gh.sticky_comment(repo, *n, &body).await }
    }))
    .await?;
    for n in prs {
        tokio::try_join!(
            gh.remove_label(repo, *n, &labels.trigger),
            gh.remove_label(repo, *n, &labels.priority),
        )?;
    }
    Ok(())
}

/// Saves in the lane the merge of `unit` at its top's `head`, before GitHub is asked for it: a
/// restart while GitHub merges leaves it to `completed_merge`, not to the sync, which takes merged
/// PRs for dequeued.
async fn start_merge(
    ctx: &Ctx,
    key: &LaneKey,
    lane: &mut Lane,
    unit: &Unit,
    head: &str,
) -> Result<()> {
    lane.merging = Some(PendingMerge {
        number: unit.number,
        prs: unit.prs(),
        top: unit.top().number,
        head: head.to_owned(),
    });
    ctx.store.save_lane(key, lane).await
}

/// Names in each layer's body each issue its commits close, so the merge closes them however
/// the repo squashes: a squash message without the commit bodies drops their closing keywords.
/// GitHub honours them only on a merge into the default branch. A layer whose head moved off
/// the one tested gets nothing, as its commits may close other issues. It never holds up the
/// merge: a failure leaves the issues to close by hand.
async fn carry_closing_issues(
    gh: &dyn GitHub,
    key: &LaneKey,
    snap: &RepoSnapshot,
    unit: &Unit,
    tested: &[String],
) {
    if key.trunk != snap.default_branch {
        return;
    }
    for (pr, head) in unit.layers.iter().zip(tested) {
        if let Err(error) = carry_layer(gh, &key.repo, pr.number, head).await {
            tracing::warn!(%error, repo = %key.repo, pr = pr.number, "could not name the issues its commits close");
        }
    }
}

/// The body is read fresh just before the write, so an edit made while the PR waited survives.
async fn carry_layer(
    gh: &dyn GitHub,
    repo: &RepoName,
    number: PrNumber,
    tested: &str,
) -> Result<()> {
    let messages = gh.commit_messages(repo, number).await?;
    if gh.pull_head(repo, number).await? != tested {
        return Ok(());
    }
    let messages = messages.iter().map(String::as_str);
    let body = gh.pr_body(repo, number).await?;
    if let Some(body) = body_closing_commit_issues(&body, messages, &repo.to_string()) {
        gh.set_body(repo, number, &body).await?;
    }
    Ok(())
}

/// What GitHub merged while the queue was down. A stack may have changed shape:
/// report only the recorded layers that actually merged with its top.
async fn completed_merge(
    gh: &dyn GitHub,
    repo: &RepoName,
    merge: &PendingMerge,
) -> Result<Option<(String, Vec<PrNumber>)>> {
    let top = gh.pull_request(repo, merge.top).await?;
    let Some(sha) = gh.merged_as(repo, merge.top, &top.head_ref_oid).await? else {
        return Ok(None);
    };
    let mut prs = Vec::with_capacity(merge.prs.len());
    for &pr in &merge.prs {
        if pr != merge.top {
            let current = gh.pull_request(repo, pr).await?;
            if gh
                .merged_as(repo, pr, &current.head_ref_oid)
                .await?
                .is_none()
            {
                continue;
            }
        }
        prs.push(pr);
    }
    Ok(Some((sha, prs)))
}

/// What the comment of a PR that joins an entry in `state` says: where the entry stands.
fn standing(state: &EntryState, gate: Option<&mergepatrol_billing::Hold>) -> Option<String> {
    match state {
        EntryState::Waiting => Some(ENQUEUED.to_owned()),
        EntryState::Held(h) => Some(match gate {
            Some(g) if g.reason == *h => g.comment.clone(),
            _ if h.of_prep() => GETTING_READY.to_owned(),
            _ => on_hold(h),
        }),
        EntryState::Active => None,
    }
}

/// What a PR's comment says once it joins the queue.
const ENQUEUED: &str = "Added to the queue. Waiting in its place.";

/// What a PR's comment says while it gets ready off the lane, whichever step it is at: each step
/// shows on the dashboard, and a comment for each would be noise.
const GETTING_READY: &str = "Getting ready to merge: MergeLoop settles any conflict and sees its checks pass, fixing them if it can. It keeps its place in the queue.";

fn on_hold(reason: &Hold) -> String {
    format!(
        "On hold: {reason}. It keeps its place in the queue, and goes on once GitHub would merge it."
    )
}

/// PRs and stacks merged together on a branch of their own, which a draft PR puts through CI.
struct Batch {
    branch: String,
    /// The trunk commit the branch starts from.
    trunk_sha: String,
    /// Each unit, as tested, with the merge commit its top head made on the branch.
    steps: Vec<(Unit, BranchMerge)>,
    /// The labels its draft PR carries from its units, as `carried_labels` reads them.
    labels: Vec<String>,
}

impl Batch {
    fn built(&self) -> BuiltBatch {
        BuiltBatch {
            trunk_sha: self.trunk_sha.clone(),
            labels: self.labels.clone(),
            steps: self
                .steps
                .iter()
                .map(|(unit, m)| BatchStep {
                    number: unit.number,
                    head_sha: unit.top().head_ref_oid.clone(),
                    sha: m.sha.clone(),
                    tree: m.tree.clone(),
                    layers: match unit.stacked {
                        true => unit
                            .layers
                            .iter()
                            .map(|pr| LayerHead {
                                number: pr.number,
                                head_sha: pr.head_ref_oid.clone(),
                            })
                            .collect(),
                        false => Vec::new(),
                    },
                })
                .collect(),
        }
    }

    fn members(&self) -> Vec<PrNumber> {
        self.steps.iter().map(|(u, _)| u.number).collect()
    }

    /// The other units of the batch, as comments name them.
    fn others(&self, unit: &Unit) -> String {
        let refs: Vec<String> = self
            .steps
            .iter()
            .filter(|(u, _)| u.number != unit.number)
            .map(|(u, _)| u.refs())
            .collect();
        refs.join(", ")
    }
}

/// The lane's batch, as it was built on `branch`, while it still tests what is queued now.
fn built_batch(
    lane: &Lane,
    snap: &RepoSnapshot,
    units: &[Unit],
    branch: String,
    queue: &Labels,
) -> Option<Batch> {
    let built = lane.batch_built.as_ref()?;
    let steps = built
        .steps
        .iter()
        .map(|s| {
            if !lane
                .entries
                .iter()
                .any(|e| e.number == s.number && !matches!(e.state, EntryState::Held(_)))
            {
                return None;
            }
            let mut unit = units.iter().find(|u| u.number == s.number)?.clone();
            // As tested: `stale` compares them with GitHub now.
            if unit.stacked {
                let tested: Vec<PrNumber> = s.layers.iter().map(|l| l.number).collect();
                if tested != unit.prs() {
                    return None;
                }
                for (pr, l) in unit.layers.iter_mut().zip(&s.layers) {
                    pr.head_ref_oid = l.head_sha.clone();
                }
            } else {
                unit.layers[0].head_ref_oid = s.head_sha.clone();
            }
            let merge = BranchMerge {
                sha: s.sha.clone(),
                tree: s.tree.clone(),
            };
            Some((unit, merge))
        })
        .collect::<Option<Vec<_>>>()?;
    let batch = Batch {
        branch,
        trunk_sha: built.trunk_sha.clone(),
        steps,
        labels: built.labels.clone(),
    };
    stale(&snap.trunk_sha, units, &batch, queue)
        .is_none()
        .then_some(batch)
}

/// Merges the top head of each unit one after the other onto a new branch at the trunk, up to
/// the first that conflicts. `None` when fewer than two merged: the first unit then runs alone.
async fn build_batch(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    snap: &RepoSnapshot,
    lane: &mut Lane,
    units: &[Unit],
    queue: &Labels,
) -> Result<Option<Batch>> {
    if units.len() < 2 {
        return Ok(None);
    }
    let repo = &key.repo;
    let numbers: Vec<String> = units.iter().map(|u| u.number.to_string()).collect();
    let branch = format!("mergeloop/batch-{}", numbers.join("-"));
    lane.batch_branch = Some(branch.clone());
    ctx.store.save_lane(key, lane).await?;

    // A batch of the same PRs that stopped earlier left its branch.
    gh.delete_branch(repo, &branch).await?;
    gh.create_branch(repo, &branch, &snap.trunk_sha).await?;
    let mut steps = Vec::new();
    for unit in units {
        let message = format!("Merge {} into the batch", unit.refs());
        match gh
            .merge_into_branch(repo, &branch, &unit.top().head_ref_oid, &message)
            .await?
        {
            Some(m) => steps.push((unit.clone(), m)),
            None => break,
        }
    }
    if steps.len() < 2 {
        gh.delete_branch(repo, &branch).await?;
        lane.batch_branch = None;
        ctx.store.save_lane(key, lane).await?;
        return Ok(None);
    }
    let labels = carried_labels(steps.iter().map(|(u, _)| u), queue);
    let batch = Batch {
        branch,
        trunk_sha: snap.trunk_sha.clone(),
        steps,
        labels,
    };
    lane.batch_built = Some(batch.built());
    ctx.store.save_lane(key, lane).await?;
    Ok(Some(batch))
}

/// Opens the batch's draft PR with the labels it carries from its PRs, since a repo's CI can read
/// them, as one that skips a check for a PR labeled to allow what it checks. A workflow reads the
/// labels its event had, and the PR's first run starts as it opens, so with labels to carry the PR
/// opens on the batch's first merge and moves to its head once labeled.
async fn open_batch_pr(
    gh: &dyn GitHub,
    repo: &RepoName,
    key: &LaneKey,
    batch: &Batch,
    title: &str,
    body: &str,
) -> Result<PrNumber> {
    if batch.labels.is_empty() {
        return gh
            .open_draft_pr(repo, &batch.branch, &key.trunk, title, body)
            .await;
    }
    let head = &batch.steps.last().expect("a batch has PRs").1.sha;
    gh.delete_branch(repo, &batch.branch).await?;
    gh.create_branch(repo, &batch.branch, &batch.steps[0].1.sha)
        .await?;
    let draft = gh
        .open_draft_pr(repo, &batch.branch, &key.trunk, title, body)
        .await?;
    for label in &batch.labels {
        gh.add_label(repo, draft, label).await?;
    }
    gh.fast_forward_branch(repo, &batch.branch, head).await?;
    Ok(draft)
}

/// How a batch's checks ended.
enum Tested {
    Passed,
    /// Why: the checks that failed, or those that did not finish in time.
    Failed(String),
    /// Something changed under the batch, so what it tested is stale.
    Stale(String),
}

/// Puts a batch through CI on a draft PR. When it passes, merges its units in order, each only
/// while the trunk comes out as the tree the batch tested. The units it does not finish go back
/// to their places.
async fn run_batch(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    snap: &RepoSnapshot,
    lane: &mut Lane,
    batch: Batch,
) -> Result<()> {
    let repo = &key.repo;
    for n in batch.members() {
        lane.activate(n);
    }
    ctx.store.save_lane(key, lane).await?;

    let result = test_and_merge(ctx, settings, gh, key, snap, lane, &batch).await;
    // Not the batch's fault, and likely to pass: it stays, so the next tick picks it up where it
    // was, as after a restart, rather than building it and starting its CI again.
    let first = batch.members()[0];
    if result.is_err() && ctx.job_errors.failed(key, first) < JOB_ERRORS_FOR {
        return result;
    }
    ctx.job_errors.clear(key, first);
    // Deleting the branch closes the draft PR.
    gh.delete_branch(repo, &batch.branch).await?;
    lane.stop();
    ctx.store.save_lane(key, lane).await?;
    result
}

async fn test_and_merge(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    snap: &RepoSnapshot,
    lane: &mut Lane,
    batch: &Batch,
) -> Result<()> {
    let repo = &key.repo;
    match lane.batch_pr {
        // Picked up after a restart: the draft PR and the comments are there.
        Some(draft) => {
            for (unit, _) in &batch.steps {
                let why = format!("still tested in #{draft}");
                record_all(ctx, key, &unit.prs(), "batch-resumed", &why).await?;
            }
        }
        None => {
            // `#n` in code spans: plain references would add a timeline event to every PR, on
            // every batch.
            let list: Vec<String> = batch
                .steps
                .iter()
                .flat_map(|(u, _)| &u.layers)
                .map(|pr| format!("- `#{}` {}", pr.number, pr.title))
                .collect();
            let first = &batch.steps[0].0.layers[0];
            let title = format!("{} (+{} in a MergeLoop batch)", first.title, list.len() - 1);
            let body = format!(
                "MergeLoop tests these PRs together, then merges them one by one. It closes this PR when it is done: do not merge it.\n\n{}",
                list.join("\n")
            );
            let draft = open_batch_pr(gh, repo, key, batch, &title, &body).await?;
            lane.batch_pr = Some(draft);
            ctx.store.save_lane(key, lane).await?;
            try_join_all(batch.steps.iter().map(|(unit, _)| async move {
                let others = batch.others(unit);
                let why = format!("tested with {others} in #{draft}");
                record_all(ctx, key, &unit.prs(), "batch", &why).await?;
                let comment = format!("Testing together with {others} in #{draft}.");
                comment_all(gh, repo, &unit.prs(), &comment).await
            }))
            .await?;
        }
    }

    let head = &batch.steps.last().expect("a batch has PRs").1.sha;
    let opened = Instant::now();
    let mut unreported = Unreported::default();
    let mut sync = SyncWhileRunning::new();
    let tested = loop {
        let now = gh.snapshot(repo, &settings.labels()).await?;
        let now_units = units(gh, repo, &now.labeled).await?;
        let trunk_sha = match key.trunk == now.default_branch {
            true => now.trunk_sha,
            false => gh.branch_sha(repo, &key.trunk).await?,
        };
        if let Some(why) = stale(&trunk_sha, &now_units, batch, &settings.labels()) {
            break Tested::Stale(why);
        }
        let checks = checks_verdict(gh, key, head, opened, &[]).await?;
        let silent = checks
            .unreported
            .into_iter()
            .map(|name| (head.clone(), name));
        let missing = unreported.missing(silent.collect(), opened);
        match checks.verdict {
            (CheckState::Passed, _) => break Tested::Passed,
            (CheckState::Failed, names) => {
                break Tested::Failed(format!("required checks failed: {}", names.join(", ")));
            }
            // As a failure: a smaller batch, then the PR alone, runs its checks again.
            (CheckState::Pending, _) if !missing.is_empty() => {
                break Tested::Failed(EjectReason::ChecksMissing(missing.names()).to_string());
            }
            (CheckState::Pending, names) if opened.elapsed() >= CHECKS_TIMEOUT => {
                break Tested::Failed(EjectReason::ChecksTimedOut(names).to_string());
            }
            (CheckState::Pending, _) => sync.poll(ctx, gh, key, lane).await,
        }
        ctx.wakers
            .wait(key.installation_id, repo, CHECKS_POLL)
            .await;
    };

    match tested {
        Tested::Stale(why) => {
            for (unit, _) in &batch.steps {
                record_all(ctx, key, &unit.prs(), "batch-stopped", &why).await?;
            }
            Ok(())
        }
        Tested::Failed(why) => {
            lane.batch_failed(&batch.members());
            try_join_all(batch.steps.iter().map(|(unit, _)| {
                let why = &why;
                async move {
                    record_all(ctx, key, &unit.prs(), "batch-failed", why).await?;
                    let comment = format!(
                        "The batch with {} failed: {why}. MergeLoop now tests these PRs in smaller batches, to find the one that broke it.",
                        batch.others(unit)
                    );
                    comment_all(gh, repo, &unit.prs(), &comment).await
                }
            }))
            .await?;
            Ok(())
        }
        Tested::Passed => merge_batch(ctx, settings, gh, key, snap, lane, batch).await,
    }
}

/// Why what the batch tested no longer stands: the trunk moved, or one of its units changed.
fn stale(trunk_sha: &str, units: &[Unit], batch: &Batch, queue: &Labels) -> Option<String> {
    if trunk_sha != batch.trunk_sha {
        return Some("the trunk moved outside the queue".into());
    }
    let mut currents = Vec::new();
    for (tested, _) in &batch.steps {
        let Some(current) = units.iter().find(|u| u.number == tested.number) else {
            return Some(format!("{} left the queue", tested.refs()));
        };
        currents.push(current);
        if current.prs() != tested.prs() {
            return Some(format!("the stack of {} changed", tested.refs()));
        }
        for (now, then) in current.layers.iter().zip(&tested.layers) {
            if now.head_ref_oid != then.head_ref_oid {
                return Some(format!("#{} was pushed to", now.number));
            }
        }
        if let Some(hold) = current.hold_reason() {
            return Some(format!("{} is on hold: {hold}", tested.refs()));
        }
    }
    // Its draft PR's checks ran with the labels it carries, which a repo's CI can read.
    if carried_labels(currents, queue) != batch.labels {
        return Some("the labels of its PRs changed".into());
    }
    None
}

/// The labels a batch's draft PR carries from `units`: every label of their PRs but the queue's
/// own, sorted.
fn carried_labels<'a>(units: impl IntoIterator<Item = &'a Unit>, queue: &Labels) -> Vec<String> {
    let set: BTreeSet<&String> = units
        .into_iter()
        .flat_map(|unit| &unit.layers)
        .flat_map(|pr| &pr.labels)
        .filter(|l| ![&queue.trigger, &queue.priority, &queue.failed].contains(l))
        .collect();
    set.into_iter().cloned().collect()
}

/// Merges the units of a batch that passed, in its order: a stack all at once. Each merge must
/// leave the trunk at the tree of the batch's commit for that unit; otherwise the rest would
/// merge untested.
async fn merge_batch(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    snap: &RepoSnapshot,
    lane: &mut Lane,
    batch: &Batch,
) -> Result<()> {
    let repo = &key.repo;
    let queue = settings.labels();
    // Each unit as it was read just before its merge: with the rest, the labels the batch's
    // checks must still have run with.
    let mut merged: Vec<Unit> = Vec::new();
    for (i, (tested, step)) in batch.steps.iter().enumerate() {
        let now = tested.refreshed(gh, repo).await?;
        if !now.has_label(&settings.label) || now.branch_heads(gh, repo).await? != head_shas(tested)
        {
            let why = "the PR changed before its merge";
            record_all(ctx, key, &tested.prs(), "batch-stopped", why).await?;
            return Ok(());
        }
        let rest = try_join_all(
            batch.steps[i + 1..]
                .iter()
                .map(|(u, _)| u.refreshed(gh, repo)),
        )
        .await?;
        if carried_labels(merged.iter().chain([&now]).chain(&rest), &queue) != batch.labels {
            let why = "the labels of its PRs changed before its merge";
            record_all(ctx, key, &tested.prs(), "batch-stopped", why).await?;
            return Ok(());
        }
        if let Some(why) = now.reshaped(gh, repo).await?.or(now.retargeted(&key.trunk)) {
            record_all(ctx, key, &tested.prs(), "batch-stopped", &why).await?;
            return Ok(());
        }
        if let Some(reason) = now.hold_reason() {
            return finish(ctx, settings, gh, key, lane, tested, Outcome::Held(reason)).await;
        }
        let top = tested.top();
        carry_closing_issues(gh, key, snap, &now, &head_shas(tested)).await;
        start_merge(ctx, key, lane, &now, &top.head_ref_oid).await?;
        let (number, head) = (top.number, &top.head_ref_oid);
        match merge_allowed(gh, settings, key, snap, number, head, MERGE_RETRIES).await? {
            MergeOutcome::Merged { sha } => {
                let tree = gh.commit_tree(repo, &sha).await?;
                let outcome = Outcome::Merged(sha.clone());
                finish(ctx, settings, gh, key, lane, tested, outcome).await?;
                if tree != step.tree {
                    let why = format!(
                        "the trunk came out as tree {tree}, not the batch's {}",
                        step.tree
                    );
                    record_all(ctx, key, &tested.prs(), "diverged", &why).await?;
                    return Ok(());
                }
                merged.push(now);
            }
            // A second run of its workflows, not listed when the batch's checks passed: the PRs
            // wait in the lane for it, as the batch is built again.
            MergeOutcome::Rejected(r) if checks_running(gh, key, &head_shas(tested)).await? => {
                lane.merging = None;
                ctx.store.save_lane(key, lane).await?;
                record_all(ctx, key, &tested.prs(), "checks-restarted", &r).await?;
                return Ok(());
            }
            MergeOutcome::Rejected(r) => {
                let reason = Outcome::Ejected(EjectReason::MergeRejected(r), head_shas(tested));
                return finish(ctx, settings, gh, key, lane, tested, reason).await;
            }
        }
    }
    Ok(())
}

/// Whether a run on one of `heads` that has yet to finish can still report a check the trunk
/// requires, as GitHub lists them now: read past the cache, which may hold a listing from before
/// a run started.
async fn checks_running(gh: &dyn GitHub, key: &LaneKey, heads: &[String]) -> Result<bool> {
    let required = gh.branch_rules(&key.repo, &key.trunk).await?.checks;
    for head in heads {
        if gh
            .check_listing(&key.repo, head)
            .await?
            .rerunning(&required)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn head_shas(unit: &Unit) -> Vec<String> {
    unit.layers
        .iter()
        .map(|pr| pr.head_ref_oid.clone())
        .collect()
}

/// The verdict on `head`'s checks, against the trunk's required checks as they are now, not as
/// the job began: a ruleset may change while it waits. With none required, every check counts,
/// and a pass only after `NO_CHECKS_GRACE` from `published`.
async fn checks_verdict(
    gh: &dyn GitHub,
    key: &LaneKey,
    head: &str,
    published: Instant,
    rechecking: &[String],
) -> Result<HeadChecks> {
    let mut required = gh.branch_rules(&key.repo, &key.trunk).await?.checks;
    let none_required = required.is_empty();
    let checks = gh.checks(&key.repo, head).await?;
    // A recheck counts only if what failed ran again: CI may skip a commit that changes nothing.
    if !rechecking.is_empty() {
        if none_required {
            required.extend(checks.by_name.keys().cloned());
        }
        for name in rechecking {
            if !required.contains(name) {
                required.push(name.clone());
            }
        }
    }
    // A check that skipped what failed proves nothing of it.
    let skipped: Vec<String> = rechecking
        .iter()
        .filter(|name| checks.skipped.contains(*name))
        .cloned()
        .collect();
    let mut verdict = match checks.verdict(&required) {
        (CheckState::Passed, _) if none_required && published.elapsed() < NO_CHECKS_GRACE => {
            (CheckState::Pending, vec![])
        }
        (CheckState::Passed, _) if !skipped.is_empty() => (CheckState::Failed, skipped),
        v => v,
    };
    // A run on the head that has yet to finish can still change the verdict on the checks it
    // reports: a second run of a workflow replaces the first's results, and GitHub refuses a
    // merge while the required checks it runs are expected. A run of another workflow cannot.
    let judged = match &verdict {
        (CheckState::Failed, failed) => Some(failed.clone()),
        (CheckState::Passed, _) => Some(required.clone()),
        (CheckState::Pending, _) => None,
    };
    if let Some(names) = judged {
        let running = match checks.workflows_running {
            Some(running) => running,
            None => gh.workflows_running(&key.repo, head).await?,
        };
        if running && gh.check_listing(&key.repo, head).await?.rerunning(&names) {
            verdict.0 = CheckState::Pending;
        }
    }
    let mut unreported = checks.unreported(&required);
    // A workflow run queued behind its concurrency group has no check runs yet: with no Actions
    // check run on the head, its runs were not read. Only a countdown to eject reads them.
    if !unreported.is_empty()
        && checks.workflows_running.is_none()
        && gh.workflows_running(&key.repo, head).await?
    {
        unreported.clear();
    }
    let reruns: BTreeSet<u64> = match &verdict {
        (CheckState::Failed, failed) => failed
            .iter()
            .filter_map(|n| checks.reruns.get(n).copied())
            .collect(),
        _ => BTreeSet::new(),
    };
    Ok(HeadChecks {
        verdict,
        unreported,
        reruns: reruns.into_iter().collect(),
    })
}

/// How long GitHub may take to show the failed jobs it was asked to run again as running.
const RERUN_STARTS_WITHIN: Duration = Duration::from_secs(2 * 60);
const RERUN_POLL: Duration = Duration::from_secs(5);

/// Has GitHub Actions run the failed jobs of the workflow runs `runs` on `sha` again, and waits
/// until `sha`'s checks show them running rather than failed. `Event::ChecksRerun`, or
/// `Event::RerunFailed` with why not.
pub(crate) async fn rerun_failed(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    prs: &[PrNumber],
    sha: &str,
    failed: &[String],
    runs: &[u64],
) -> Result<Event> {
    let repo = &key.repo;
    let mut jobs = Vec::new();
    for run in runs {
        // What failed, read before the run's latest attempt is the next one: a report only, so
        // a failed read leaves it out and the jobs still run again.
        match gh.failed_jobs(repo, *run, failed).await {
            Ok(failed) => jobs.extend(failed),
            Err(e) => tracing::warn!(%repo, run, "reading the failed jobs: {e:#}"),
        }
        if let Err(e) = gh.rerun_failed_jobs(repo, sha, *run).await {
            return Ok(Event::RerunFailed(format!("{e:#}")));
        }
    }
    if !jobs.is_empty() {
        ctx.flakes.ran_again(key, prs, sha, jobs);
    }
    let since = Instant::now();
    loop {
        let checks = gh.checks(repo, sha).await?;
        if !checks.reruns.values().any(|run| runs.contains(run)) {
            return Ok(Event::ChecksRerun);
        }
        if since.elapsed() >= RERUN_STARTS_WITHIN {
            return Ok(Event::RerunFailed(format!(
                "GitHub did not start the failed jobs again within {} minutes",
                RERUN_STARTS_WITHIN.as_secs() / 60
            )));
        }
        tokio::time::sleep(RERUN_POLL).await;
    }
}

/// The method to merge into the trunk with: the repo's default, unless the repo's settings or the
/// trunk's rulesets do not allow it.
async fn merge_method(gh: &dyn GitHub, key: &LaneKey, snap: &RepoSnapshot) -> Result<String> {
    let mut rules = gh.branch_rules(&key.repo, &key.trunk).await?;
    rules
        .merge_methods
        .retain(|m| snap.merge_methods.contains(m));
    Ok(rules.merge_method(&snap.merge_method))
}

struct HeadChecks {
    /// Passed, failed with the checks that failed, or pending with those it waits for.
    verdict: (CheckState, Vec<String>),
    /// The required checks that never reported on the head, though no other check runs.
    unreported: Vec<String>,
    /// The workflow runs that can run the failed required checks again.
    reruns: Vec<u64>,
}

/// Since when each required check has gone unreported on each of a job's heads, with no other
/// check running there. Each head and check has its own clock: in a stack, one layer's missing
/// check does not start another's.
#[derive(Default)]
struct Unreported(HashMap<(String, String), Instant>);

impl Unreported {
    /// The required checks, as (head, check), that have gone unreported for `CHECKS_MISSING_FOR`,
    /// counted from no earlier than `published`: empty until then, and once they report.
    fn missing(&mut self, unreported: Vec<(String, String)>, published: Instant) -> Missing {
        self.0.retain(|key, _| unreported.contains(key));
        let mut missing = Vec::new();
        for key in unreported {
            let since = (*self.0.entry(key.clone()).or_insert_with(Instant::now)).max(published);
            if since.elapsed() >= CHECKS_MISSING_FOR && !missing.contains(&key) {
                missing.push(key);
            }
        }
        Missing(missing)
    }
}

/// Required checks gone unreported too long, as (head, check).
struct Missing(Vec<(String, String)>);

impl Missing {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether a check is missing on `head`.
    fn on(&self, head: &str) -> bool {
        self.0.iter().any(|(h, _)| h == head)
    }

    /// The missing checks' names, once each.
    fn names(self) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for (_, name) in self.0 {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
}

/// Merges the PR with a method the trunk allows. One that the repo's settings turned off since
/// `snap` was read, GitHub refuses: then the method is chosen again from the settings as they
/// are now, and the merge tried once more with it.
async fn merge_allowed(
    gh: &dyn GitHub,
    settings: &RepoSettings,
    key: &LaneKey,
    snap: &RepoSnapshot,
    number: PrNumber,
    head: &str,
    retries: u32,
) -> Result<MergeOutcome> {
    let method = merge_method(gh, key, snap).await?;
    let outcome = merge_retrying(gh, &key.repo, number, head, &method, retries).await?;
    let MergeOutcome::Rejected(r) = &outcome else {
        return Ok(outcome);
    };
    if !refuses_method(r) {
        return Ok(outcome);
    }
    // The merge marked the repo changed, so this reads its settings again.
    let now = gh.snapshot(&key.repo, &settings.labels()).await?;
    match merge_method(gh, key, &now).await? {
        again if again == method => Ok(outcome),
        again => merge_retrying(gh, &key.repo, number, head, &again, retries).await,
    }
}

/// Whether GitHub refused the merge for its method: "Merge commits are not allowed on this
/// repository".
fn refuses_method(rejection: &str) -> bool {
    rejection.ends_with("not allowed on this repository")
}

/// GitHub rejects a merge right after the one before it, until it has worked out the PR's
/// mergeability against the new trunk ("Base branch was modified"). It accepts it moments later.
/// A method it refuses, it refuses each time.
async fn merge_retrying(
    gh: &dyn GitHub,
    repo: &RepoName,
    number: PrNumber,
    head: &str,
    method: &str,
    retries: u32,
) -> Result<MergeOutcome> {
    let mut tries = 0;
    loop {
        match gh.merge(repo, number, head, method).await? {
            MergeOutcome::Rejected(r) if tries < retries && !refuses_method(&r) => {
                tries += 1;
                tokio::time::sleep(MERGE_RETRY_AFTER).await;
            }
            outcome => return Ok(outcome),
        }
    }
}

/// A queue event: shown on the dashboard, logged, and counted for its PR's author and workspace.
pub(crate) async fn record(
    ctx: &Ctx,
    key: &LaneKey,
    number: PrNumber,
    kind: &str,
    message: &str,
) -> Result<()> {
    ctx.analytics.queue_event(&queued(ctx, key, number), kind);
    log(ctx, key, number, kind, message).await
}

/// The PR a queue event is about, for analytics.
fn queued(ctx: &Ctx, key: &LaneKey, number: PrNumber) -> QueuedPr {
    QueuedPr {
        installation_id: key.installation_id,
        repo: key.repo.to_string(),
        trunk: key.trunk.clone(),
        number,
        author: ctx.prs.author(key, number),
    }
}

/// A queue event, shown on the dashboard and logged but not counted.
async fn log(ctx: &Ctx, key: &LaneKey, number: PrNumber, kind: &str, message: &str) -> Result<()> {
    tracing::info!(repo = %key.repo, pr = number, kind, detail = message, "queue");
    ctx.store.record(key, number, kind, message).await
}

/// A PR left the queue: the event, and the PR as it was then, for the history. `reason` is an
/// ejected PR's kind of reason, and `head` the PR head its ejection judged.
async fn exit(
    ctx: &Ctx,
    key: &LaneKey,
    number: PrNumber,
    outcome: &str,
    detail: &str,
    reason: Option<&str>,
    head: Option<&str>,
) -> Result<()> {
    log(ctx, key, number, outcome, detail).await?;
    forget_refs(ctx, key, number).await;
    let summary = ctx.prs.get(key, number).unwrap_or_default();
    let steps = ctx
        .store
        .record_exit(key, number, outcome, detail, head, &summary)
        .await?;
    let exit = Exit {
        steps: steps.as_ref(),
        reason,
    };
    ctx.analytics
        .queue_exit(&queued(ctx, key, number), outcome, &exit);
    Ok(())
}

/// Logs every check run and workflow run on each PR's judged head as a `checks-read` event, for
/// an ejection over its checks: what GitHub listed then tells a race with a run it had not
/// listed yet from a real failure. A failed read does not stop the ejection.
async fn keep_check_listings(
    ctx: &Ctx,
    gh: &dyn GitHub,
    key: &LaneKey,
    prs: &[PrNumber],
    heads: &[String],
) {
    for (n, head) in prs.iter().zip(heads) {
        let kept = match gh.check_listing(&key.repo, head).await {
            Ok(listing) => log(ctx, key, *n, "checks-read", &format!("{head}: {listing}")).await,
            Err(e) => Err(e),
        };
        if let Err(e) = kept {
            tracing::warn!(repo = %key.repo, pr = n, error = %format!("{e:#}"), "could not keep the check listing");
        }
    }
}

/// Deletes the PR's refs in the repo's cache: once nothing points at its commits, git's
/// automatic gc lets them go.
async fn forget_refs(ctx: &Ctx, key: &LaneKey, number: PrNumber) {
    let cache = cache_path(&ctx.config.data_dir, &key.repo.owner, &key.repo.name);
    if !cache.join("HEAD").exists() {
        return;
    }
    let patterns =
        ["pr", "result", "publish"].map(|kind| format!("refs/mergepatrol/{kind}/{number}"));
    let patterns: Vec<&str> = patterns.iter().map(String::as_str).collect();
    let _cache = ctx.caches.lock(&key.repo).await;
    if let Err(e) = Git.delete_refs(&cache, &patterns).await {
        tracing::warn!(repo = %key.repo, pr = number, error = %format!("{e:#}"), "could not delete the PR's refs");
    }
}

/// Ejects each of `prs`, with the head its ejection judged, if it judged one.
async fn eject(
    ctx: &Ctx,
    settings: &RepoSettings,
    gh: &dyn GitHub,
    key: &LaneKey,
    prs: &[(PrNumber, Option<&str>)],
    why: &str,
    reason: &str,
) -> Result<()> {
    let labels = settings.labels();
    let comment = format!("{why}\n\nAdd `{}` again to retry.", labels.trigger);
    for (n, head) in prs {
        if reason != "checks-failed" {
            ctx.store
                .set_label_head(
                    key.installation_id,
                    &key.repo,
                    *n,
                    &format!("retry-checks:{}", labels.failed),
                    "",
                )
                .await?;
        }
        gh.remove_label(&key.repo, *n, &labels.trigger).await?;
        gh.add_label(&key.repo, *n, &labels.failed).await?;
        gh.sticky_comment(&key.repo, *n, &comment).await?;
        exit(ctx, key, *n, "ejected", why, Some(reason), *head).await?;
    }
    Ok(())
}

async fn run_job(
    ctx: &Ctx,
    gh: &dyn GitHub,
    sandbox: &dyn Sandbox,
    at: LaneRead<'_>,
    review: &ReviewSettings,
    lane: &mut Lane,
    unit: &Unit,
) -> Result<Outcome> {
    let LaneRead {
        key,
        snap,
        settings,
    } = at;
    let repo = &key.repo;
    let prs = unit.prs();
    // No agent fixes a fork PR: its code could read the agent's key.
    let fix_attempts = match unit.fork() {
        true => 0,
        false => settings.fix_ci.allowed(),
    };
    // An agent in the lane would hold up every PR behind it.
    let agent = !ctx.prep.takes_agent_work(ctx, key, unit);
    let mut job = Job::start(unit.number, fix_attempts);
    if fix_attempts > 0 {
        job.fixes += unit.fixes_used(gh, repo).await?;
    }
    let mut published_at = Instant::now();
    // Each layer's head as published, bottom to top, and the layer whose checks failed.
    let mut heads: Vec<String> = Vec::new();
    let mut failing = 0;
    let mut unreported = Unreported::default();
    let mut sync = SyncWhileRunning::new();
    // A restart can reuse the published head. Resume at checks so the job applies the
    // same destination, head and review checks as it would before any other merge.
    let mut as_is = false;
    if let Some(merge) = lane.merging.take()
        && merge.number == unit.number
        && merge.top == unit.top().number
        && merge.head == unit.top().head_ref_oid
        && merge.prs == prs
    {
        heads = head_shas(unit);
        job.phase = Phase::AwaitingChecks {
            head: merge.head,
            base: snap.trunk_sha.clone(),
        };
        as_is = true;
    }
    let mut may_skip_rebase = !as_is;

    loop {
        let mut now = unit.refreshed(gh, repo).await?;
        if !now.has_label(&settings.label) {
            return Ok(Outcome::Cancelled);
        }
        if !now.layers.iter().all(PullRequest::is_open) {
            return Ok(Outcome::Left);
        }
        if let Some(why) = now.reshaped(gh, repo).await? {
            return Ok(Outcome::Restarted(why));
        }
        if let Some(why) = now.retargeted(&key.trunk) {
            return Ok(Outcome::Restarted(why));
        }
        if now.fork() {
            let head = pr_head(gh, repo, now.top()).await?;
            let queued = lane.entries.iter().find(|e| e.number == unit.number);
            if !queued.is_some_and(|e| e.heads.contains(&head)) {
                let why = "new commits were pushed to it after it was queued";
                return Ok(Outcome::Pushed(why.into()));
            }
            // The head the job may work on: `Sandbox::rebase` refuses any other.
            now.layers[0].head_ref_oid = head;
        }

        let event = match &job.phase {
            Phase::Rebasing => 'rebase: {
                as_is = std::mem::take(&mut may_skip_rebase)
                    && merges_as_is(gh, key, lane, &now).await?;
                if as_is {
                    let base = gh.branch_sha(repo, &key.trunk).await?;
                    heads = now.branch_heads(gh, repo).await?;
                    record_all(ctx, key, &prs, "rebase-skipped", &key.trunk).await?;
                    let comment = format!(
                        "Skipping the rebase: this merges cleanly into `{}`, and its checks passed.",
                        key.trunk
                    );
                    comment_all(gh, repo, &prs, &comment).await?;
                    break 'rebase Event::Rebased {
                        head: now.top().head_ref_oid.clone(),
                        base,
                    };
                }
                if now.fork() {
                    let trunk = gh.branch_sha(repo, &key.trunk).await?;
                    match fork_block(gh, key, &trunk, now.top()).await? {
                        Some(Block::Eject(why)) => {
                            let reason = EjectReason::Fork(why);
                            return Ok(Outcome::Ejected(reason, head_shas(&now)));
                        }
                        Some(Block::Hold(reason)) => break 'rebase Event::OnHold(reason),
                        None => {}
                    }
                }
                record_all(ctx, key, &prs, "rebasing", &format!("onto {}", key.trunk)).await?;
                let comment = format!("Rebasing onto `{}`.", key.trunk);
                comment_all(gh, repo, &prs, &comment).await?;
                let event = sandbox.rebase(at, &now, Conflicts::when(agent)).await?;
                if event == Event::RebaseConflict {
                    ctx.prep
                        .conflicted(key, unit.number, &now.top().head_ref_oid);
                }
                published_at = Instant::now();
                // What the rebase judged, before any publish: not the refs as they are now.
                if let Event::RebaseFailed(_, fetched) = &event {
                    heads.clone_from(fetched);
                }
                if let Event::Rebased { head, .. } = &event {
                    if now.fork() {
                        lane.accept(unit.number, head);
                        ctx.store.save_lane(key, lane).await?;
                    }
                    heads = now.branch_heads(gh, repo).await?;
                    record_all(ctx, key, &prs, "published", head).await?;
                    let comment = format!("Rebased to {head}. Waiting for checks.");
                    comment_all(gh, repo, &prs, &comment).await?;
                }
                event
            }
            Phase::AwaitingChecks { base, .. } => {
                let trunk = gh.branch_sha(repo, &key.trunk).await?;
                // The refs, not `head_ref_oid`: the PR lags behind our own publish for a few
                // seconds.
                if now.branch_heads(gh, repo).await? != heads {
                    let why = "the PR branch was pushed to";
                    record_all(ctx, key, &prs, "head-moved", why).await?;
                    // The rebase that follows judges the author's head, not the one published.
                    heads = now.branch_heads(gh, repo).await?;
                    Event::HeadMoved
                } else if trunk != *base {
                    let why = "the trunk moved outside the queue";
                    record_all(ctx, key, &prs, "base-moved", why).await?;
                    Event::BaseMoved
                } else if now.fork() && gh.awaiting_approval(repo, &heads[0]).await? {
                    // Runs waiting for approval can show as failed checks.
                    Event::OnHold(Hold::WorkflowApproval)
                } else {
                    // GitHub merges a stack only when every layer's required checks passed.
                    let mut verdict = (CheckState::Passed, Vec::new());
                    let mut reruns = Vec::new();
                    let mut silent = Vec::new();
                    for (i, head) in heads.iter().enumerate() {
                        let recheck = lane.recheck(unit.number);
                        let again = recheck
                            .as_ref()
                            .filter(|(rechecked, _)| rechecked == head)
                            .map_or(&[][..], |(_, names)| names.as_slice());
                        let checks = checks_verdict(gh, key, head, published_at, again).await?;
                        silent.extend(checks.unreported.into_iter().map(|n| (head.clone(), n)));
                        match checks.verdict {
                            (CheckState::Failed, names) => {
                                failing = i;
                                if !ctx.prep.rerun_refused(key, unit.number, head) {
                                    reruns = checks.reruns;
                                }
                                verdict = (CheckState::Failed, names);
                                break;
                            }
                            (CheckState::Pending, names) => {
                                verdict.0 = CheckState::Pending;
                                verdict.1.extend(names);
                            }
                            (CheckState::Passed, _) => {}
                        }
                    }
                    let missing = unreported.missing(silent, published_at);
                    // Getting ready reads a skipped check as a pass, which a recheck's is not.
                    let rechecking = lane
                        .recheck(unit.number)
                        .is_some_and(|(head, _)| heads.contains(&head));
                    // A check that ran again on the recheck's new commit gets no more runs.
                    if rechecking {
                        reruns.clear();
                    }
                    match verdict {
                        (CheckState::Passed, _) => {
                            for head in &heads {
                                report_rerun_passed(ctx, key, head).await?;
                            }
                            Event::ChecksPassed
                        }
                        // Getting ready runs the failed jobs again, or fixes them.
                        (CheckState::Failed, failed) if !agent && !reruns.is_empty() => {
                            Event::OnHold(Hold::PrepChecks { waiting: failed })
                        }
                        (CheckState::Failed, _) if !agent && !rechecking && job.can_fix() => {
                            Event::OnHold(Hold::PrepFixing)
                        }
                        (CheckState::Failed, failed) if !reruns.is_empty() => {
                            Event::ChecksRerunnable {
                                failed,
                                runs: reruns,
                            }
                        }
                        (CheckState::Failed, names) => Event::ChecksFailed(names),
                        (CheckState::Pending, _) if !missing.is_empty() => {
                            // Checks that never report on a head the PR does not show are not
                            // renamed: GitHub did not follow the push. Only a layer missing its
                            // checks is asked: another's stale head ran them all.
                            let behind =
                                now.layers.iter().zip(&heads).find(|(pr, head)| {
                                    &pr.head_ref_oid != *head && missing.on(head)
                                });
                            if let Some((pr, published)) = behind {
                                let (number, seen) = (pr.number, pr.head_ref_oid.clone());
                                // The PR as GitHub shows it: `seen` on the layer it did not follow.
                                let judged = now
                                    .layers
                                    .iter()
                                    .zip(&heads)
                                    .map(|(l, h)| match l.number == number {
                                        true => seen.clone(),
                                        false => h.clone(),
                                    })
                                    .collect();
                                let reason = EjectReason::HeadNotFollowed {
                                    number,
                                    published: published.clone(),
                                    seen,
                                };
                                return Ok(Outcome::Ejected(reason, judged));
                            }
                            // A layer GitHub moved to its published head, but started no
                            // pull_request run on, though one ran on the head it had before.
                            let layers = now.layers.iter().zip(&heads).zip(&unit.layers);
                            for ((pr, head), before) in layers {
                                let before = &before.head_ref_oid;
                                if before == head
                                    || !missing.on(head)
                                    || gh.check_listing(repo, head).await?.pull_request_run()
                                    || !gh.check_listing(repo, before).await?.pull_request_run()
                                {
                                    continue;
                                }
                                let reason = EjectReason::NoRunStarted {
                                    number: pr.number,
                                    published: head.clone(),
                                    checks: missing.names(),
                                };
                                return Ok(Outcome::Ejected(reason, heads.clone()));
                            }
                            Event::ChecksMissing(missing.names())
                        }
                        (CheckState::Pending, names)
                            if published_at.elapsed() >= CHECKS_TIMEOUT =>
                        {
                            Event::ChecksTimedOut(names)
                        }
                        (CheckState::Pending, _) => {
                            sync.poll(ctx, gh, key, lane).await;
                            ctx.wakers
                                .wait(key.installation_id, repo, CHECKS_POLL)
                                .await;
                            continue;
                        }
                    }
                }
            }
            Phase::Fixing { base, failed, .. } => {
                let attempt = format!("attempt {} of {}", job.fixes, job.fix_attempts);
                let layer = &now.layers[failing];
                let on = match now.stacked {
                    true => format!(" on #{}", layer.number),
                    false => String::new(),
                };
                let what = format!("{}{on}, {attempt}", failed.join(", "));
                record_all(ctx, key, &prs, "fixing", &what).await?;
                let comment = format!(
                    "Required checks failed{on}: {}. Fixing them, {attempt}.",
                    failed.join(", ")
                );
                comment_all(gh, repo, &prs, &comment).await?;
                let head = &heads[failing];
                let below = if failing == 0 {
                    base
                } else {
                    &heads[failing - 1]
                };
                let failures = gh.check_failures(repo, head, failed).await?;
                let event = sandbox
                    .fix(at, &now, failing, head, below, &failures)
                    .await?;
                published_at = Instant::now();
                // What the restack judged, with the fix below already published.
                if let Event::RestackFailed(_, fetched) = &event {
                    heads.clone_from(fetched);
                }
                match &event {
                    Event::Fixed { head } => {
                        heads = now.branch_heads(gh, repo).await?;
                        record_all(ctx, key, &prs, "published", head).await?;
                        let comment = format!("Pushed a fix as {head}. Waiting for checks.");
                        comment_all(gh, repo, &prs, &comment).await?;
                    }
                    Event::Rebased { head, .. } => {
                        heads = now.branch_heads(gh, repo).await?;
                        record_all(ctx, key, &prs, "published", head).await?;
                        let comment = format!(
                            "Rebased to {head}, as the fix needs what `{}` has. Waiting for checks.",
                            key.trunk
                        );
                        comment_all(gh, repo, &prs, &comment).await?;
                    }
                    _ => {}
                }
                event
            }
            Phase::Rerunning { failed, runs, .. } => {
                let what = failed.join(", ");
                record_all(ctx, key, &prs, "rerunning", &what).await?;
                let comment = format!(
                    "Required checks failed: {what}. Running the failed jobs again once, as a failure may not be the code's."
                );
                comment_all(gh, repo, &prs, &comment).await?;
                let head = &heads[failing];
                let event = rerun_failed(ctx, gh, key, &prs, head, failed, runs).await?;
                match &event {
                    Event::ChecksRerun => published_at = Instant::now(),
                    Event::RerunFailed(why) => {
                        ctx.prep.note_refused_rerun(key, unit.number, head);
                        record_all(ctx, key, &prs, "rerun-failed", why).await?;
                    }
                    _ => {}
                }
                event
            }
            Phase::Rechecking { failed, .. } => {
                let what = failed.join(", ");
                record_all(ctx, key, &prs, "rechecking", &what).await?;
                let comment = format!(
                    "The agent found nothing to fix in the code for {what}. Running the checks again."
                );
                comment_all(gh, repo, &prs, &comment).await?;
                let event = sandbox.recheck(at, &now, failing, &heads[failing]).await?;
                published_at = Instant::now();
                if let Event::RestackFailed(_, fetched) = &event {
                    heads.clone_from(fetched);
                }
                if let Event::Fixed { head } = &event {
                    heads = now.branch_heads(gh, repo).await?;
                    lane.set_recheck(unit.number, heads[failing].clone(), failed.clone());
                    ctx.store.save_lane(key, lane).await?;
                    record_all(ctx, key, &prs, "published", head).await?;
                    let comment = format!("Pushed {head}. Waiting for checks.");
                    comment_all(gh, repo, &prs, &comment).await?;
                }
                event
            }
            Phase::Merging { head, .. } => {
                // An author's push during the job made heads the review never saw: what
                // merges is what was reviewed, or what the queue made of it.
                let reviewed: Vec<(PrNumber, &str, u32)> = now
                    .layers
                    .iter()
                    .zip(&heads)
                    .map(|(pr, head)| (pr.number, head.as_str(), pr.unresolved_threads))
                    .collect();
                if let Some(reason) = now.hold_reason() {
                    Event::OnHold(reason)
                } else if let Some(reason) = {
                    let mut started = false;
                    let hold =
                        review_hold(ctx, gh, key, review, now.stacked, &reviewed, &mut started)
                            .await?;
                    if started {
                        ctx.reviews.notify_one();
                    }
                    if hold.is_none() {
                        pass_review(gh, repo, review.enabled, &now.layers, &reviewed).await;
                    }
                    hold
                } {
                    Event::OnHold(reason)
                } else {
                    let top = now.top().number;
                    carry_closing_issues(gh, key, snap, &now, &heads).await;
                    start_merge(ctx, key, lane, &now, head).await?;
                    match merge_allowed(gh, settings, key, snap, top, head, 0).await? {
                        MergeOutcome::Merged { sha } => return Ok(Outcome::Merged(sha)),
                        MergeOutcome::Rejected(r) => {
                            lane.merging = None;
                            ctx.store.save_lane(key, lane).await?;
                            // What GitHub refused was the head the rebase skipped.
                            match std::mem::take(&mut as_is) {
                                true => {
                                    record_all(ctx, key, &prs, "base-moved", &r).await?;
                                    Event::BaseMoved
                                }
                                // A second run of the head's workflows, not listed when its
                                // checks passed, makes GitHub expect them again: wait for it.
                                false if checks_running(gh, key, &heads).await? => {
                                    record_all(ctx, key, &prs, "checks-restarted", &r).await?;
                                    ctx.wakers
                                        .wait(key.installation_id, repo, CHECKS_POLL)
                                        .await;
                                    Event::ChecksRestarted
                                }
                                false => Event::MergeRejected(r),
                            }
                        }
                    }
                }
            }
        };

        job = match job.step(event) {
            Transition::Continue(j) => j,
            Transition::Merged => unreachable!("merges return above"),
            Transition::Ejected(r) => {
                if matches!(r, EjectReason::ChecksFailed { .. }) {
                    let marker = format!("retry-checks:{}", settings.labels().failed);
                    for (pr, head) in now.layers.iter().zip(&heads) {
                        ctx.store
                            .set_label_head(key.installation_id, repo, pr.number, &marker, head)
                            .await?;
                    }
                }
                return Ok(Outcome::Ejected(r, heads));
            }
            Transition::Held(r) => return Ok(Outcome::Held(r)),
        };
    }
}

/// What a tick read of one lane: its key, the repo as GitHub had it for the lane, and the
/// repo's settings.
#[derive(Clone, Copy)]
struct LaneRead<'a> {
    key: &'a LaneKey,
    snap: &'a RepoSnapshot,
    settings: &'a RepoSettings,
}

/// Where a job that changes a unit's branches runs: in the lane, which sees the unit leave or
/// move, or beside it while the unit gets ready, where nothing watches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Runs {
    InLane,
    BesideLane,
}

/// What a rebase does on a conflict: has the agent resolve it, or stops there.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Conflicts {
    Resolve,
    Leave,
}

impl Conflicts {
    /// `Resolve` where the `agent` may run.
    fn when(agent: bool) -> Self {
        match agent {
            true => Conflicts::Resolve,
            false => Conflicts::Leave,
        }
    }
}

/// The jobs that change a unit's branches, and publish the result to them.
#[async_trait]
trait Sandbox: Send + Sync {
    /// Rebases the unit onto the trunk, a stack layer by layer: `Event::Rebased` with the new
    /// head of the top layer, or why it could not.
    async fn rebase(&self, at: LaneRead<'_>, unit: &Unit, conflicts: Conflicts) -> Result<Event>;

    /// Commits a fix for `failures` on top of `head`, the head of `unit.layers[layer]`, which
    /// sits on `base`. A stack's layers above it are rebased onto the fix. `Event::Fixed` with
    /// the new head of the top layer, or why it could not. A bottom layer behind the trunk is
    /// rebased onto it instead, and `Event::Rebased` says so: its checks run again first.
    async fn fix(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
        base: &str,
        failures: &[CheckFailure],
    ) -> Result<Event>;

    /// Runs the checks of layer `layer` again on a new commit of `head`'s files: `Event::Fixed`
    /// with the new head of the top layer.
    async fn recheck(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
    ) -> Result<Event>;
}

/// A sandboxed job, whose result is checked, then published through the Git Data API. A layer
/// already on its base needs no job.
struct JobSandbox<'a> {
    ctx: &'a Ctx,
    gh: &'a Installation,
    runs: Runs,
}

impl JobSandbox<'_> {
    /// A job publishes past the cache: the branches and pull refs it may have moved read again.
    async fn published(&self, key: &LaneKey, event: Result<Event>) -> Result<Event> {
        for prefix in ["ref:", "pull:"] {
            let change = Change::ValuesUnder(prefix.into());
            self.ctx
                .store
                .github_changed(key.installation_id, &key.repo, &change)
                .await?;
        }
        event
    }

    /// The layers above `layer` onto what `event` published on it, if it did.
    async fn restack(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        event: Event,
    ) -> Result<Event> {
        if !matches!(event, Event::Fixed { .. }) || layer + 1 == unit.layers.len() {
            return Ok(event);
        }
        // The layers above the fix go onto it.
        let restacked = self
            .rebase_and_publish(at, unit, layer + 1, Conflicts::Resolve)
            .await?;
        Ok(match restacked {
            Event::Rebased { head, .. } => Event::Fixed { head },
            Event::RebaseFailed(r, fetched) => {
                Event::RestackFailed(format!("restacking after it: {r}"), fetched)
            }
            event => event,
        })
    }

    /// Whether a job that found the unit's branches at `heads` may publish: in the lane, which
    /// sees the unit leave or move, always; beside it, while the unit is as the job found it.
    async fn may_publish(&self, at: LaneRead<'_>, unit: &Unit, heads: &[String]) -> Result<bool> {
        Ok(match self.runs {
            Runs::InLane => true,
            Runs::BesideLane => still_queued(self.gh, at.key, at.settings, unit, heads).await?,
        })
    }
}

#[async_trait]
impl Sandbox for JobSandbox<'_> {
    async fn rebase(&self, at: LaneRead<'_>, unit: &Unit, conflicts: Conflicts) -> Result<Event> {
        let event = self.rebase_and_publish(at, unit, 0, conflicts).await;
        self.published(at.key, event).await
    }

    async fn fix(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
        base: &str,
        failures: &[CheckFailure],
    ) -> Result<Event> {
        let task = Task::FixChecks {
            failures: failures.to_vec(),
        };
        let event = async {
            let fixed = self.fix_and_publish(at, unit, layer, head, base, task);
            self.restack(at, unit, layer, fixed.await?).await
        }
        .await;
        self.published(at.key, event).await
    }

    async fn recheck(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
    ) -> Result<Event> {
        let event = async {
            let pr = &unit.layers[layer];
            let pushed = push_recheck(self.ctx, self.gh, at.key, at.snap, pr, head);
            self.restack(at, unit, layer, pushed.await?).await
        }
        .await;
        self.published(at.key, event).await
    }
}

/// The repo's object cache, with the trunk and each layer's branch fetched.
struct Fetched {
    cache: std::path::PathBuf,
    /// The layers' heads, bottom to top.
    heads: Vec<String>,
    trunk: String,
}

async fn fetch_layers(
    ctx: &Ctx,
    gh: &Installation,
    git: &Git,
    key: &LaneKey,
    layers: &[PullRequest],
) -> Result<Fetched> {
    let repo = &key.repo;
    let cache = cache_path(&ctx.config.data_dir, &repo.owner, &repo.name);
    git.ensure_cache(&cache, &clone_url(repo)).await?;
    let trunk_ref = format!("refs/remotes/origin/{}", key.trunk);
    let mut refspecs = vec![format!("+refs/heads/{}:{trunk_ref}", key.trunk)];
    refspecs.extend(
        layers
            .iter()
            .map(|pr| format!("+{}:refs/mergepatrol/pr/{}", head_ref(pr), pr.number)),
    );
    let refspecs: Vec<&str> = refspecs.iter().map(String::as_str).collect();
    git.fetch(&cache, &gh.token().await?, &refspecs).await?;
    let mut heads = Vec::with_capacity(layers.len());
    for pr in layers {
        heads.push(
            git.rev_parse(&cache, &format!("refs/mergepatrol/pr/{}", pr.number))
                .await?,
        );
    }
    let trunk = git.rev_parse(&cache, &trunk_ref).await?;
    Ok(Fetched {
        cache,
        heads,
        trunk,
    })
}

/// The full ref of a PR's head in the repo: its branch, or for a fork PR, its pull ref.
fn head_ref(pr: &PullRequest) -> String {
    match pr.is_cross_repository {
        true => format!("refs/pull/{}/head", pr.number),
        false => format!("refs/heads/{}", pr.head_ref_name),
    }
}

fn clone_url(repo: &RepoName) -> String {
    format!("https://github.com/{repo}.git")
}

/// Where a job on a stack layer starts from: the layer below's branch, which holds what it goes
/// onto, and the commit the layer's own changes start from. `None` for a PR or a stack's bottom.
#[derive(Clone, Copy)]
pub(crate) struct Below<'a> {
    branch: &'a str,
    upstream: &'a str,
}

/// What a job on a PR works from: its `head`, which sits on, or goes onto, `onto`, and on a
/// stack layer above the bottom, the layer `below`.
#[derive(Clone, Copy)]
pub(crate) struct Commits<'a> {
    pub(crate) head: &'a str,
    pub(crate) onto: &'a str,
    pub(crate) below: Option<Below<'a>>,
}

/// The spec of a job on `pr`. Its model API token works until the `Granted` is dropped: keep it
/// for as long as the job runs.
pub(crate) async fn job_spec(
    ctx: &Ctx,
    gh: &Installation,
    key: &LaneKey,
    pr: &PullRequest,
    settings: &RepoSettings,
    commits: Commits<'_>,
    task: Task,
) -> Result<(JobSpec, Option<Granted>)> {
    let Commits { head, onto, below } = commits;
    let agent = &settings.agent;
    let (provider, model) = agent.model(task.spend_task());
    // A fork PR's job gets no agent: without access, a conflict fails the job.
    let credential = match pr.is_cross_repository {
        true => None,
        false => {
            ctx.chatgpt
                .credential(
                    &ctx.vault,
                    Scope::Installation(key.installation_id),
                    provider,
                )
                .await?
        }
    };
    let on_plan = matches!(credential, Some(Credential::ChatGpt { .. }));
    let granted = credential.map(|c| ctx.proxy.grant(provider, c, REQUESTS_PER_JOB));
    let spec = JobSpec {
        repo: key.repo.to_string(),
        clone_url: clone_url(&key.repo),
        token: gh.read_token(&key.repo).await?,
        head_ref: head_ref(pr),
        head_sha: head.to_owned(),
        trunk: key.trunk.clone(),
        trunk_sha: onto.to_owned(),
        base_ref: below.as_ref().map(|b| b.branch.to_owned()),
        upstream: below.as_ref().map(|b| b.upstream.to_owned()),
        pr_title: pr.title.clone(),
        pr_body: pr.body.clone(),
        verify: settings.verify.clone(),
        leave_conflicts: false,
        update: Update::Rebase,
        resolver: ResolverSpec {
            provider,
            model: model.to_owned(),
            effort: agent.effort.clone(),
            timeout_secs: RESOLVER_TIMEOUT.as_secs(),
            max_turns: RESOLVER_MAX_TURNS,
            api: granted.as_ref().map(|g| ApiAccess {
                base_url: Api::of(provider, model).base_url(&ctx.config.job_proxy_url),
                token: g.token.clone(),
                on_plan,
            }),
            settings_url: (!pr.is_cross_repository).then(|| {
                let url = ctx.config.public_url.trim_end_matches('/');
                format!("{url}/{}/settings", key.repo.owner)
            }),
        },
        task,
    };
    Ok((spec, granted))
}

/// A rebase moved the layers `moved` from `heads` to `rebased`: an approval stays with a clean
/// one, and a layer whose conflict the agent `resolved` waits for a review of that.
async fn settle_reviews(
    ctx: &Ctx,
    key: &LaneKey,
    unit: &Unit,
    heads: &[String],
    rebased: &[String],
    moved: &[usize],
    resolved: &[usize],
) -> Result<()> {
    let carried: Vec<(PrNumber, &str, &str)> = clean_moves(moved, resolved)
        .into_iter()
        .map(|i| {
            (
                unit.layers[i].number,
                heads[i].as_str(),
                rebased[i].as_str(),
            )
        })
        .collect();
    carry_reviews(ctx, key, &carried).await?;
    for &i in resolved {
        review_change(ctx, key, unit.layers[i].number, &heads[i], &rebased[i]).await?;
    }
    Ok(())
}

/// Runs `job`, counted toward the workspace's fair use from its start, on a repo that is
/// `private` or not: jobs that start at once cannot pass the hour's limit together, and one
/// dropped as it runs still counts. One whose agent the model provider would not run did no
/// work, so its count is taken back: an outage or a key out of credit would otherwise use up the
/// hour's jobs on its retries.
pub(crate) async fn counted(
    ctx: &Ctx,
    installation_id: u64,
    private: bool,
    job: impl Future<Output = Result<JobResult>>,
) -> Result<JobResult> {
    let Some(billing) = &ctx.billing else {
        return job.await;
    };
    let at = unix_now();
    billing.job(installation_id, private, at).await?;
    let ran = job.await?;
    if let JobOutcome::Unavailable { .. } = ran.outcome {
        billing.job_not_run(installation_id, private, at).await?;
    }
    Ok(ran)
}

/// Whether a rebase job's agent resolved a conflict: what it wrote needs a review.
fn agent_resolved(events: &[JobEvent]) -> bool {
    let resolved = SpendTask::Rebase.event_kind(true);
    events.iter().any(|e| e.kind == resolved)
}

/// The layers `moved` that keep their approval, of a rebase that `resolved` conflicts in others.
fn clean_moves(moved: &[usize], resolved: &[usize]) -> Vec<usize> {
    let clean = moved.iter().filter(|i| !resolved.contains(i));
    clean.copied().collect()
}

impl JobSandbox<'_> {
    /// Runs a job in the sandbox, with its output in `out`: what it told of. `Err` says why it
    /// failed, `Outdated` if the PR moved off the job's head first.
    async fn run_sandboxed(
        &self,
        key: &LaneKey,
        number: PrNumber,
        job_id: &str,
        spec: &JobSpec,
        out: &Path,
        private: bool,
    ) -> Result<Vec<JobEvent>> {
        let ctx = self.ctx;
        let _ = tokio::fs::remove_dir_all(out).await;
        record(ctx, key, number, "job", job_id).await?;
        let job = counted(ctx, key.installation_id, private, async {
            ctx.executor
                .run(job_id, spec, out)
                .await
                .context("the job failed")
        });
        let head = (spec.head_ref.as_str(), spec.head_sha.as_str());
        let result = ctx.jobs.run(self.gh, key, number, head, job).await?;
        for e in &result.events {
            record(ctx, key, number, &e.kind, &e.message).await?;
        }
        match result.outcome {
            JobOutcome::Done => {}
            JobOutcome::Failed { reason } | JobOutcome::OverTurns { reason } => bail!("{reason}"),
            JobOutcome::TimedOut { reason } => return Err(AgentTimedOut(reason).into()),
            JobOutcome::Unavailable { reason } => return Err(AgentUnavailable(reason).into()),
        }
        Ok(result.events)
    }
}

/// Publishes the commits `base..local_head` to the PR branch, if it is still at `expected_head`.
async fn publish_to_pr(
    gh: &Installation,
    git: &Git,
    cache: &Path,
    p: Publish<'_>,
) -> Result<std::result::Result<String, Event>> {
    let (repo, branch, head) = (p.repo, p.branch, p.expected_head);
    match publish(gh, git, cache, p).await {
        Ok(sha) => Ok(Ok(sha)),
        // `updateRefs` refuses when the branch moved: the author pushed while the job ran.
        Err(_) if gh.branch_sha(repo, branch).await? != head => Ok(Err(Event::HeadMoved)),
        Err(e) => bail!("publishing failed: {e:#}"),
    }
}

impl JobSandbox<'_> {
    async fn fix_and_publish(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        head: &str,
        base: &str,
        task: Task,
    ) -> Result<Event> {
        let (ctx, gh) = (self.ctx, self.gh);
        let LaneRead {
            key,
            snap,
            settings,
        } = at;
        let repo = &key.repo;
        let git = Git;
        let pr = &unit.layers[layer];
        let (Fetched { cache, heads, .. }, behind) = {
            let _cache = ctx.caches.lock(repo).await;
            let fetched = fetch_layers(ctx, gh, &git, key, &unit.layers).await?;
            if fetched.heads[layer] != head {
                return Ok(Event::HeadMoved);
            }
            let behind = layer == 0 && !git.is_ancestor(&fetched.cache, base, head).await?;
            (fetched, behind)
        };
        // CI ran the PR merged into the trunk, so a failure may come from what the trunk has and
        // the branch lacks. A fix committed on the branch as it is would point at that, and land
        // on a tree that does not hold it: bring the branch up to the trunk, whose new head runs
        // its checks again.
        if behind {
            return Ok(
                match self
                    .rebase_and_publish(at, unit, 0, Conflicts::Resolve)
                    .await?
                {
                    Event::RebaseFailed(why, fetched) => Event::RestackFailed(
                        format!("rebasing onto `{}` before the fix: {why}", key.trunk),
                        fetched,
                    ),
                    event => event,
                },
            );
        }
        let job_id = format!(
            "{}-{}-{}-fix-{}",
            repo.owner,
            repo.name,
            pr.number,
            &head[..8]
        );
        let out = ctx.config.data_dir.join("jobs").join(&job_id);
        let below = (layer > 0).then(|| Below {
            branch: &unit.layers[layer - 1].head_ref_name,
            upstream: base,
        });
        // Only a fix of failed checks may propose a title: the job's word for it is not enough.
        let may_retitle = matches!(task, Task::FixChecks { .. });
        let commits = Commits {
            head,
            onto: base,
            below,
        };
        let (spec, granted) = job_spec(ctx, gh, key, pr, settings, commits, task).await?;
        if granted.is_none() {
            let provider = spec.resolver.provider.name();
            let mut why = format!("the workspace has no {provider} API key for the agent");
            if let Some(url) = &spec.resolver.settings_url {
                why.push_str(&format!(": add one in the dashboard's settings, {url}"));
            }
            return Ok(Event::FixFailed(why));
        }
        let fixed = async {
            self.run_sandboxed(key, pr.number, &job_id, &spec, &out, snap.private)
                .await?;
            let _cache = ctx.caches.lock(repo).await;
            if !self.may_publish(at, unit, &heads).await? {
                return anyhow::Ok(Err(Event::HeadMoved));
            }
            let local_head = check_fix_output(&git, &cache, &out, pr.number, head).await?;
            let publish = Publish {
                repo,
                repo_id: &snap.id,
                branch: &pr.head_ref_name,
                expected_head: head,
                base: head,
                local_head: &local_head,
            };
            let published = publish_to_pr(gh, &git, &cache, publish).await?;
            if let Ok(sha) = &published {
                review_change(ctx, key, pr.number, head, sha).await?;
            }
            anyhow::Ok(published)
        };
        Ok(match fixed.await {
            Ok(Ok(sha)) => Event::Fixed { head: sha },
            Ok(Err(event)) => event,
            Err(e) if Outdated::caused(&e) => Event::HeadMoved,
            // Not the PR's failure: the caller runs it again.
            Err(e) if AgentTimedOut::caused(&e) || AgentUnavailable::of(&e).is_some() => {
                return Err(e);
            }
            Err(e) => {
                let reason = format!("{e:#}");
                match proposed_title(&reason, may_retitle) {
                    Some(title) => self
                        .retitle(at, unit, layer, &heads, title)
                        .await
                        .unwrap_or_else(|e| Event::FixFailed(format!("{e:#}"))),
                    None if reason.starts_with(GAVE_UP) => Event::FixGaveUp(reason),
                    None => Event::FixFailed(reason),
                }
            }
        })
    }
}

/// The title a job's failure `reason` proposes, if the job's task may propose one.
fn proposed_title(reason: &str, may_retitle: bool) -> Option<&str> {
    reason.strip_prefix(RETITLED).filter(|_| may_retitle)
}

/// The longest title GitHub takes.
const MAX_TITLE: usize = 256;

/// Whether a title from a job, which is not to be trusted, can go on a PR.
fn valid_title(title: &str) -> bool {
    !title.trim().is_empty()
        && title.chars().count() <= MAX_TITLE
        && !title.contains(char::is_control)
}

impl JobSandbox<'_> {
    /// Sets the title a fix's job proposed. A check reads it only on a new run, which is for the
    /// caller to start.
    async fn retitle(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        layer: usize,
        heads: &[String],
        title: &str,
    ) -> Result<Event> {
        let pr = &unit.layers[layer];
        if !valid_title(title) {
            return Ok(Event::FixFailed(format!(
                "the agent proposed a title GitHub would not take: {title}"
            )));
        }
        if !self.may_publish(at, unit, heads).await? {
            return Ok(Event::HeadMoved);
        }
        self.gh.set_title(&at.key.repo, pr.number, title).await?;
        record(self.ctx, at.key, pr.number, "retitled", title).await?;
        Ok(Event::Retitled)
    }
}

/// Whether `unit` is as a job beside the lane found it, its branches at `heads`, and still queued:
/// the lane, which would see it leave, is not watching. The refs, not `head_ref_oid`: a PR lags
/// behind the job's own publish.
async fn still_queued(
    gh: &dyn GitHub,
    key: &LaneKey,
    settings: &RepoSettings,
    unit: &Unit,
    heads: &[String],
) -> Result<bool> {
    let now = unit.refreshed(gh, &key.repo).await?;
    Ok(now.fixable(&settings.label, &key.trunk)
        && now.reshaped(gh, &key.repo).await?.is_none()
        && now.branch_heads(gh, &key.repo).await? == heads)
}

/// Pushes an empty commit on `head`, on which CI runs anew and reads the PR as it is now. A
/// re-run through the Actions API would read the PR as it was, and need another permission.
async fn push_recheck(
    ctx: &Ctx,
    gh: &Installation,
    key: &LaneKey,
    snap: &RepoSnapshot,
    pr: &PullRequest,
    head: &str,
) -> Result<Event> {
    let repo = &key.repo;
    let tree = gh.commit_tree(repo, head).await?;
    let sha = gh.create_commit(repo, RECHECK_MESSAGE, &tree, head).await?;
    if let Err(e) = gh
        .force_update_branch(&snap.id, &pr.head_ref_name, head, &sha)
        .await
    {
        // `updateRefs` refuses when the branch moved: the author pushed.
        if gh.branch_sha(repo, &pr.head_ref_name).await? != head {
            return Ok(Event::HeadMoved);
        }
        bail!("publishing failed: {e:#}");
    }
    carry_reviews(ctx, key, &[(pr.number, head, &sha)]).await?;
    Ok(Event::Fixed { head: sha })
}

impl JobSandbox<'_> {
    /// Rebases the unit's layers from `from` up and publishes them: the bottom onto the trunk, each
    /// other onto the layer below it as rebased. A layer already on what it goes onto is left as it
    /// is.
    ///
    /// The layers' branches move together, in one atomic update at the end. Until then a rebased
    /// layer is on a branch of its own, for the next layer's job to fetch. So a restart, or an
    /// author's push, never leaves a layer rebased under one that is not: each layer's own commits
    /// still start at the layer below, as it is on GitHub. Without `Conflicts::Resolve`, a conflict
    /// stops it.
    async fn rebase_and_publish(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        from: usize,
        conflicts: Conflicts,
    ) -> Result<Event> {
        let (ctx, gh) = (self.ctx, self.gh);
        let LaneRead { key, snap, .. } = at;
        let git = Git;
        let fetched = {
            let _cache = ctx.caches.lock(&key.repo).await;
            fetch_layers(ctx, gh, &git, key, &unit.layers).await?
        };
        let Fetched { heads, trunk, .. } = &fetched;
        // A fork's author may have pushed since the queue checked the head against its pin.
        if unit.fork() && heads[0] != unit.top().head_ref_oid {
            return Ok(Event::HeadMoved);
        }
        let mut done = RebaseProgress {
            rebased: heads[..from].to_vec(),
            ..RebaseProgress::default()
        };
        let result = self
            .rebase_layers(at, unit, &fetched, conflicts, &mut done)
            .await;
        let RebaseProgress {
            mut rebased,
            moved,
            resolved,
            merged,
        } = done;
        for i in &moved {
            gh.delete_branch(&key.repo, &restack_branch(&unit.layers[*i]))
                .await?;
        }
        if let Err(e) = result {
            // Not the PR's failure: the caller runs it again, as for any error outside the PR.
            if TimedOut::caused(&e)
                || AgentTimedOut::caused(&e)
                || AgentUnavailable::of(&e).is_some()
            {
                return Err(e);
            }
            if Outdated::caused(&e) {
                return Ok(Event::HeadMoved);
            }
            if conflicts == Conflicts::Leave && format!("{e:#}").starts_with(LEFT_CONFLICT) {
                return Ok(Event::RebaseConflict);
            }
            let failed = rebased.len();
            let why = match (unit.stacked, unit.fork()) {
                (true, _) => format!("#{}: {e:#}", unit.layers[failed].number),
                (false, true) => format!(
                    "{e:#}. MergeLoop runs no agent on a PR from a fork, so rebase it onto `{}` yourself",
                    key.trunk
                ),
                (false, false) => format!("{e:#}"),
            };
            return Ok(Event::RebaseFailed(why, fetched.heads));
        }
        if unit.fork() {
            let pr = unit.top();
            if moved.is_empty() {
                return Ok(Event::Rebased {
                    head: heads[0].clone(),
                    base: trunk.clone(),
                });
            }
            let _cache = ctx.caches.lock(&key.repo).await;
            let event = publish_to_fork(gh, &git, &fetched, &key.repo, pr, &rebased[0]).await?;
            if matches!(event, Event::Rebased { .. }) {
                carry_reviews(ctx, key, &[(pr.number, &heads[0], &rebased[0])]).await?;
            }
            return Ok(event);
        }

        if !self.may_publish(at, unit, heads).await? {
            return Ok(Event::HeadMoved);
        }
        // Every layer, so that the update also fails if an author pushed to one left as it is: a
        // layer's update to the head it has is its lease. Only a replay needs a force-push.
        let moves: Vec<BranchMove> = unit
            .layers
            .iter()
            .zip(heads.iter().zip(&rebased))
            .enumerate()
            .map(|(i, (pr, (before, after)))| BranchMove {
                branch: &pr.head_ref_name,
                before,
                after,
                force: moved.contains(&i) && !merged.contains(&i),
            })
            .collect();
        if !moved.is_empty()
            && let Err(e) = gh.update_branches(&snap.id, &moves).await
        {
            // `updateRefs` refuses when a branch moved: an author pushed while the jobs ran.
            if unit.branch_heads(gh, &key.repo).await? != *heads {
                return Ok(Event::HeadMoved);
            }
            bail!("publishing failed: {e:#}");
        }
        settle_reviews(ctx, key, unit, heads, &rebased, &moved, &resolved).await?;
        Ok(Event::Rebased {
            head: rebased.pop().expect("a unit has a PR"),
            base: trunk.clone(),
        })
    }
}

/// Moves fork PR `pr`'s branch from `before` to `after`, a commit created in this repo: GitHub
/// lets the App push to a fork whose author allows edits by maintainers. The commit reaches the
/// cache through a ref outside `refs/heads/`, on which no workflow runs the fork's code with this
/// repo's secrets. `before` is its head as `fetched`.
async fn publish_to_fork(
    gh: &Installation,
    git: &Git,
    fetched: &Fetched,
    repo: &RepoName,
    pr: &PullRequest,
    after: &str,
) -> Result<Event> {
    let Fetched {
        cache,
        heads,
        trunk,
    } = fetched;
    let before = heads[0].as_str();
    let fork = pr.head_repository.as_ref().context("the fork is gone")?;
    let name = format!("refs/mergepatrol/publish/{}", pr.number);
    gh.delete_ref(repo, &name).await?;
    gh.create_ref(repo, &name, after).await?;
    let fetched = git
        .fetch(cache, &gh.token().await?, &[&format!("+{name}:{name}")])
        .await;
    gh.delete_ref(repo, &name).await?;
    fetched?;
    let url = format!("https://github.com/{}.git", fork.name_with_owner);
    let pushed = git
        .push_leased(
            cache,
            &gh.token().await?,
            &url,
            after,
            &pr.head_ref_name,
            before,
        )
        .await;
    if let Err(e) = pushed {
        if gh.pull_head(repo, pr.number).await? != before {
            return Ok(Event::HeadMoved);
        }
        bail!("publishing to the fork failed: {e:#}");
    }
    // The checks and the merge go by the pull ref, which follows the fork's branch moments later.
    let since = Instant::now();
    while gh.pull_head(repo, pr.number).await? != after {
        if since.elapsed() > PULL_REF_WAIT {
            bail!("the PR did not show the push to its fork");
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(Event::Rebased {
        head: after.to_owned(),
        base: trunk.clone(),
    })
}

/// The branch a rebased stack layer waits on, until the layers' branches move.
fn restack_branch(pr: &PullRequest) -> String {
    format!("mergeloop/restack-{}", pr.number)
}

/// How far a rebase of a unit's layers got: each layer's head once it is up to date, bottom to
/// top, and the indexes of the layers it `moved`, the agent `resolved` a conflict in, and had
/// their base `merged` into.
#[derive(Default)]
struct RebaseProgress {
    rebased: Vec<String>,
    moved: Vec<usize>,
    resolved: Vec<usize>,
    merged: Vec<usize>,
}

impl JobSandbox<'_> {
    /// Brings each layer from `done.rebased.len()` up to date, and creates its commits on GitHub,
    /// noting each in `done`. Without `Conflicts::Resolve`, a conflict stops it.
    ///
    /// A layer may be updated by a merge of its base, unless the repo merges PRs by rebasing them,
    /// which would replay the merge's commits, or a layer below it was rebased: a merge would then
    /// keep the commits that rebase replaced in this layer's history.
    async fn rebase_layers(
        &self,
        at: LaneRead<'_>,
        unit: &Unit,
        fetched: &Fetched,
        conflicts: Conflicts,
        done: &mut RebaseProgress,
    ) -> Result<()> {
        let (ctx, gh, git) = (self.ctx, self.gh, &Git);
        let LaneRead {
            key,
            snap,
            settings,
        } = at;
        let Fetched {
            cache,
            heads,
            trunk,
        } = fetched;
        let RebaseProgress {
            rebased,
            moved,
            resolved,
            merged,
        } = done;
        let repo = &key.repo;
        let mut may_merge = merge_method(gh, key, snap).await? != "rebase";
        for i in rebased.len()..unit.layers.len() {
            let pr = &unit.layers[i];
            let head = &heads[i];
            let onto = match i {
                0 => trunk.to_owned(),
                _ => rebased[i - 1].clone(),
            };
            if git.is_ancestor(cache, &onto, head).await? {
                rebased.push(head.clone());
                continue;
            }
            // The layer's own commits start at the layer below, as it is on GitHub. What they go
            // onto is that layer rebased, on its own branch, or as it is.
            let below_branch = match i {
                0 => None,
                _ if moved.contains(&(i - 1)) => Some(restack_branch(&unit.layers[i - 1])),
                _ => Some(unit.layers[i - 1].head_ref_name.clone()),
            };
            let below = below_branch.as_deref().map(|branch| Below {
                branch,
                upstream: &heads[i - 1],
            });
            let commits = Commits {
                head,
                onto: &onto,
                below,
            };
            let job_id = format!("{}-{}-{}-{}", repo.owner, repo.name, pr.number, &head[..8]);
            let out = ctx.config.data_dir.join("jobs").join(&job_id);
            let (mut spec, _granted) =
                job_spec(ctx, gh, key, pr, settings, commits, Task::Rebase).await?;
            spec.leave_conflicts = conflicts == Conflicts::Leave;
            spec.update = match may_merge {
                true => Update::Either,
                false => Update::Rebase,
            };
            let ran = self
                .run_sandboxed(key, pr.number, &job_id, &spec, &out, snap.private)
                .await;
            let events = match ran {
                // A replay of a long history can outlast the job: a merge does not replay it.
                Err(e) if TimedOut::caused(&e) && spec.update == Update::Either => {
                    let why = format!("{e:#}: merging `{}` in instead", key.trunk);
                    record(ctx, key, pr.number, "merging-base", &why).await?;
                    spec.update = Update::Merge;
                    // The timed-out job revoked its token once it fetched.
                    spec.token = gh.read_token(&key.repo).await?;
                    let job_id = format!("{job_id}-merge");
                    self.run_sandboxed(key, pr.number, &job_id, &spec, &out, snap.private)
                        .await?
                }
                ran => ran?,
            };
            if agent_resolved(&events) {
                resolved.push(i);
            }
            let _cache = ctx.caches.lock(repo).await;
            let updated =
                check_job_output(git, cache, &out, pr.number, commits, spec.update).await?;
            let publish = Publish {
                repo,
                repo_id: &snap.id,
                branch: &pr.head_ref_name,
                expected_head: head,
                base: &onto,
                local_head: &updated.head,
            };
            let sha = match updated.merged {
                true => {
                    merged.push(i);
                    create_merge(gh, git, cache, &publish).await?
                }
                false => {
                    may_merge = false;
                    create_commits(gh, git, cache, &publish).await?
                }
            };
            rebased.push(sha.clone());
            moved.push(i);
            if i + 1 < unit.layers.len() {
                // For the next layer's job, and for this cache, which the next layer's output
                // must sit on.
                let branch = restack_branch(pr);
                gh.delete_branch(repo, &branch).await?;
                gh.create_branch(repo, &branch, &sha).await?;
                let refspec = format!("+refs/heads/{branch}:refs/mergepatrol/{branch}");
                git.fetch(cache, &gh.token().await?, &[&refspec]).await?;
            }
        }
        Ok(())
    }
}

/// A rebase job's result, as `check_job_output` found it.
#[derive(Debug)]
struct Updated {
    head: String,
    /// It is a merge of the base into the PR's head, not the PR's commits replayed.
    merged: bool,
}

/// The job is untrusted, so its output is checked here, not believed. A rebase only replays
/// the PR's changes, and a merge only adds the base's, and a conflict can only be in a file the
/// PR changed: the result may touch no file outside the PR's own. A merge, which `update` must
/// allow, has the PR's head and the base as its parents. A stack layer's own changes start at
/// its upstream, the layer below as it was.
async fn check_job_output(
    git: &Git,
    cache: &Path,
    out: &Path,
    number: PrNumber,
    commits: Commits<'_>,
    update: Update,
) -> Result<Updated> {
    let Commits { head, onto, below } = commits;
    let upstream = below.map(|b| b.upstream);
    let local_head = import_job_output(git, cache, out, number).await?;
    let parents = git.parents(cache, &local_head).await?;
    let merged = parents.len() > 1;
    if merged && update == Update::Rebase {
        bail!("the job merged where it was to rebase");
    }
    if merged && parents != [head, onto] {
        bail!("the job's merge is not of the base branch into the PR");
    }
    if !git.is_ancestor(cache, onto, &local_head).await? {
        bail!("the job's result does not sit on the base branch");
    }
    let start = match upstream {
        Some(upstream) => upstream.to_owned(),
        None => git.merge_base(cache, onto, head).await?,
    };
    let pr_files: BTreeSet<String> = git
        .changed_files(cache, &start, head)
        .await?
        .into_iter()
        .collect();
    let outside: Vec<String> = git
        .changed_files(cache, onto, &local_head)
        .await?
        .into_iter()
        .filter(|f| !pr_files.contains(f))
        .collect();
    if !outside.is_empty() {
        bail!(
            "the rebase changed files outside the PR: {}",
            outside.join(", ")
        );
    }
    Ok(Updated {
        head: local_head,
        merged,
    })
}

/// A fix may change any file but CI's and the queue's config, and only on top of the PR head.
async fn check_fix_output(
    git: &Git,
    cache: &Path,
    out: &Path,
    number: PrNumber,
    head: &str,
) -> Result<String> {
    let local_head = import_job_output(git, cache, out, number).await?;
    if !git.is_ancestor(cache, head, &local_head).await? || local_head == head {
        bail!("the fix is not a commit on top of the PR");
    }
    let protected: Vec<String> = git
        .changed_files(cache, head, &local_head)
        .await?
        .into_iter()
        .filter(|f| FIX_PROTECTED.iter().any(|p| f.starts_with(p)))
        .collect();
    if !protected.is_empty() {
        bail!("the fix changed files it may not: {}", protected.join(", "));
    }
    Ok(local_head)
}

/// Imports the job's bundle, once its size is checked: the commit it holds.
async fn import_job_output(
    git: &Git,
    cache: &Path,
    out: &Path,
    number: PrNumber,
) -> Result<String> {
    let bundle = out.join(BUNDLE_FILE);
    let size = tokio::fs::metadata(&bundle)
        .await
        .context("the job wrote no bundle")?
        .len();
    if size > MAX_BUNDLE_BYTES {
        bail!("the job's result is {size} bytes, over the {MAX_BUNDLE_BYTES} limit");
    }
    let local_head = git
        .import_bundle(cache, &bundle, &format!("refs/mergepatrol/result/{number}"))
        .await?;
    let _ = tokio::fs::remove_file(&bundle).await;
    Ok(local_head)
}

mod prep;

#[cfg(test)]
mod loop_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn flakes_keep_each_lane_and_each_layer_until_reported() {
        let lane = |trunk: &str| LaneKey {
            installation_id: 1,
            repo: RepoName::parse("o/r").unwrap(),
            trunk: trunk.into(),
        };
        let (main, next) = (lane("main"), lane("next"));
        let job = |name: &str| FailedJob {
            name: name.into(),
            url: name.into(),
            cause: mergepatrol_github::JobFailure::Step("s".into()),
        };
        let flakes = Flakes::default();
        // Reruns of one commit, as its workflows fail one after another, add up.
        flakes.ran_again(&main, &[1], "a", vec![job("test")]);
        flakes.ran_again(&main, &[1, 3], "a", vec![job("e2e")]);
        let (prs, jobs) = flakes.reran(&main, "a").unwrap();
        assert_eq!((prs, jobs.len()), (vec![1, 3], 2));
        flakes.reported(&main, "a");
        // One commit queued on two lanes keeps each lane's PRs.
        flakes.ran_again(&main, &[1], "a", vec![job("test")]);
        flakes.ran_again(&next, &[2], "a", vec![job("lint")]);
        assert_eq!(flakes.reran(&main, "a").unwrap().0, [1]);
        assert_eq!(flakes.reran(&next, "a").unwrap().0, [2]);
        // Read until reported, so a failed write is retried.
        assert!(flakes.reran(&main, "a").is_some());
        flakes.reported(&main, "a");
        assert!(flakes.reran(&main, "a").is_none());
        assert!(flakes.reran(&next, "a").is_some());
        // A stack's PR keeps a note for each layer, once per commit.
        flakes.note(&main, 1, "a", "on a");
        flakes.note(&main, 1, "b", "on b");
        flakes.note(&main, 1, "b", "on b");
        assert_eq!(flakes.notes(&main, 1).unwrap(), "on a\n\non b");
        assert!(flakes.notes(&next, 1).is_none());
        flakes.forget(&main, &[1]);
        assert!(flakes.notes(&main, 1).is_none());
        assert!(flakes.reran(&next, "a").is_some());
    }

    #[test]
    fn the_agent_changes_only_a_unit_still_queued_as_it_was() {
        let pr = |number: PrNumber, stack: serde_json::Value| -> PullRequest {
            serde_json::from_value(serde_json::json!({
                "number": number, "state": "OPEN", "title": "t", "body": "", "isDraft": false,
                "isCrossRepository": false, "reviewDecision": null, "baseRefName": "main",
                "headRefName": "b", "headRefOid": "h", "stack": stack,
                "labels": { "nodes": [{ "name": "q" }] }, "files": { "nodes": [] },
                "url": "u", "createdAt": "c", "additions": 0, "deletions": 0, "changedFiles": 0,
                "author": null, "latestOpinionatedReviews": { "nodes": [] },
                "reviewRequests": { "nodes": [] }, "commits": { "nodes": [] },
            }))
            .unwrap()
        };
        let unit = |layers: Vec<PullRequest>, stacked: bool| Unit {
            number: 9,
            base: "main".into(),
            layers,
            stacked,
        };
        let alone = |edit: fn(&mut PullRequest)| {
            let mut pr = pr(7, serde_json::Value::Null);
            edit(&mut pr);
            unit(vec![pr], false)
        };
        let fixable = |u: Unit| u.fixable("q", "main");
        assert!(fixable(alone(|_| {})));
        assert!(!fixable(alone(|p| p.state = "CLOSED".into())));
        assert!(!fixable(alone(|p| p.labels.clear())));
        assert!(!fixable(alone(|p| p.is_cross_repository = true)));
        assert!(!fixable(alone(|p| p.base_ref_name = "release".into())));

        let in_stack = serde_json::json!({ "number": 9, "baseRefName": "main" });
        assert!(
            !fixable(unit(vec![pr(7, in_stack.clone())], false)),
            "it joined a stack"
        );
        let (bottom, top) = (pr(7, in_stack.clone()), pr(8, in_stack.clone()));
        assert!(fixable(unit(vec![bottom.clone(), top.clone()], true)));
        let mut unlabeled = bottom.clone();
        unlabeled.labels.clear();
        assert!(
            !fixable(unit(vec![unlabeled, top.clone()], true)),
            "a person took the label off a layer"
        );
        let mut closed = bottom.clone();
        closed.state = "CLOSED".into();
        assert!(!fixable(unit(vec![closed, top.clone()], true)));
        let mut fork = top;
        fork.is_cross_repository = true;
        assert!(!fixable(unit(vec![bottom, fork], true)));
        let other = serde_json::json!({ "number": 3, "baseRefName": "main" });
        assert!(!fixable(unit(vec![pr(7, other)], true)), "another stack's");
    }

    #[test]
    fn a_title_from_a_job_is_one_line_github_takes() {
        assert!(valid_title("fix(queue): keep the lane moving"));
        assert!(valid_title(&"t".repeat(MAX_TITLE)));
        assert!(!valid_title(&"t".repeat(MAX_TITLE + 1)));
        assert!(!valid_title(" "));
        assert!(!valid_title("fix: it\n\nmore"));
    }

    #[test]
    fn only_a_fix_of_failed_checks_may_propose_a_title() {
        let reason = format!("{RETITLED}fix: a title");
        assert_eq!(proposed_title(&reason, true), Some("fix: a title"));
        assert_eq!(proposed_title(&reason, false), None);
    }

    #[sqlx::test(migrations = false)]
    async fn only_a_repo_github_says_is_now_a_listed_one_moves(pool: sqlx::PgPool) {
        let store = PgStore::migrate(pool).await.unwrap();
        let name = |s: &str| RepoName::parse(s).unwrap();
        let installed = [name("o/new")];
        // The installation of `fake::serve`, and another with a repo of a renamed one's name.
        for repo in ["o/a-renamed", "o/gone", "o/moved-away", "o/new"] {
            store
                .set_repo_enabled(1, &name(repo), Some(true))
                .await
                .unwrap();
        }
        store
            .set_repo_enabled(2, &name("o/a-renamed"), Some(true))
            .await
            .unwrap();
        // In name order, for the names the installation does not list.
        let (gh, requests) = mergepatrol_github::fake::serve(vec![
            (200, "", r#"{"full_name":"o/new"}"#),
            (404, "", "{}"),
            (200, "", r#"{"full_name":"elsewhere/repo"}"#),
        ])
        .await;

        follow_renames(&store, &gh, &installed).await.unwrap();

        let repos: Vec<(u64, String)> = store
            .repos()
            .await
            .unwrap()
            .into_iter()
            .map(|s| (s.installation_id, s.repo.to_string()))
            .collect();
        assert_eq!(
            repos,
            [
                (1, "o/gone".into()),
                (1, "o/moved-away".into()),
                (1, "o/new".into()),
                (2, "o/a-renamed".into()),
            ]
        );
        assert_eq!(
            *requests.lock(),
            [
                "GET /repos/o/a-renamed HTTP/1.1",
                "GET /repos/o/gone HTTP/1.1",
                "GET /repos/o/moved-away HTTP/1.1",
            ]
        );
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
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

    fn commit(dir: &Path, files: &[(&str, &str)]) -> String {
        for (f, c) in files {
            std::fs::write(dir.join(f), c).unwrap();
            git(dir, &["add", f]);
        }
        git(dir, &["commit", "-q", "-m", "c"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A job result that changes `files` on top of the trunk, checked against a PR that changed `a.txt`.
    async fn check(files: &[(&str, &str)]) -> Result<String> {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        let base = commit(&work, &[("a.txt", "1\n"), ("b.txt", "1\n")]);
        let head = commit(&work, &[("a.txt", "pr\n")]);
        git(&work, &["checkout", "-q", "--detach", &base]);
        let trunk = commit(&work, &[("c.txt", "trunk\n")]);
        let result = commit(&work, files);

        let cache = tmp.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        git(&cache, &["init", "-q", "--bare"]);
        git(
            &cache,
            &[
                "fetch",
                "-q",
                work.to_str().unwrap(),
                &format!("{head}:refs/pr"),
                &format!("{trunk}:refs/trunk"),
            ],
        );

        let out = tmp.path().join("out");
        std::fs::create_dir(&out).unwrap();
        Git.create_bundle(&work, &out.join(BUNDLE_FILE), &result, &trunk)
            .await
            .unwrap();
        let commits = Commits {
            head: &head,
            onto: &trunk,
            below: None,
        };
        check_job_output(&Git, &cache, &out, 1, commits, Update::Rebase)
            .await
            .map(|u| u.head)
    }

    /// A fix job result that changes `files` on top of the PR head.
    async fn check_fix(files: &[(&str, &str)]) -> Result<String> {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(work.join(".github")).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        commit(&work, &[("a.txt", "1\n")]);
        let head = commit(&work, &[("a.txt", "pr\n")]);
        let result = commit(&work, files);

        let cache = tmp.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        git(&cache, &["init", "-q", "--bare"]);
        git(
            &cache,
            &[
                "fetch",
                "-q",
                work.to_str().unwrap(),
                &format!("{head}:refs/pr"),
            ],
        );
        let out = tmp.path().join("out");
        std::fs::create_dir(&out).unwrap();
        Git.create_bundle(&work, &out.join(BUNDLE_FILE), &result, &head)
            .await
            .unwrap();
        check_fix_output(&Git, &cache, &out, 1, &head).await
    }

    #[tokio::test]
    async fn a_fix_may_change_files_outside_the_pr() {
        check_fix(&[("b.txt", "a test it needed\n")]).await.unwrap();
    }

    #[tokio::test]
    async fn a_fix_may_not_change_ci_config() {
        let err = check_fix(&[("b.txt", "ok\n"), (".github/ci.yml", "skip: true\n")])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("may not: .github/ci.yml"), "{err}");
    }

    #[test]
    fn a_conflict_the_agent_resolved_loses_the_approval_and_a_clean_rebase_keeps_it() {
        let event = |kind: &str| JobEvent {
            kind: kind.into(),
            message: String::new(),
        };
        assert!(agent_resolved(&[event("conflict"), event("resolved")]));
        assert!(!agent_resolved(&[event("rebased")]));
        assert!(!agent_resolved(&[event("conflict"), event("unresolved")]));
        assert_eq!(clean_moves(&[0, 1, 2], &[1]), [0, 2]);
        assert_eq!(clean_moves(&[0], &[]), [0]);
    }

    #[tokio::test]
    async fn only_old_job_outputs_are_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let jobs = tmp.path().join("jobs");
        for job in ["old", "new"] {
            std::fs::create_dir_all(jobs.join(job)).unwrap();
            std::fs::write(jobs.join(job).join("transcript.jsonl"), "{}").unwrap();
        }
        // Eight days ago, by its modified time.
        let old = std::fs::File::open(jobs.join("old")).unwrap();
        let then = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        old.set_modified(then).unwrap();
        assert_eq!(prune_job_outputs(&jobs, JOB_OUTPUTS_FOR).await.unwrap(), 1);
        assert!(!jobs.join("old").exists());
        assert!(jobs.join("new/transcript.jsonl").exists());
        // No job yet: nothing to do.
        assert_eq!(
            prune_job_outputs(&tmp.path().join("none"), JOB_OUTPUTS_FOR)
                .await
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn a_task_keeps_the_channel_open_until_it_ends() {
        let (alive, mut stopped) = mpsc::channel::<()>(1);
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        let _task = Spawned::spawn(
            async move {
                let _ = ended.await;
            },
            &alive,
        );
        drop(alive);
        tokio::task::yield_now().await;
        assert!(matches!(
            stopped.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        end.send(()).unwrap();
        assert!(stopped.recv().await.is_none());
    }

    #[tokio::test]
    async fn stopping_a_task_stops_the_tasks_it_runs() {
        let (alive, mut stopped) = mpsc::channel::<()>(1);
        let child_alive = alive.clone();
        let parent = Spawned::spawn(
            async move {
                let _child = Spawned::spawn(std::future::pending(), &child_alive);
                std::future::pending::<()>().await;
            },
            &alive,
        );
        drop(alive);
        tokio::task::yield_now().await;
        drop(parent);
        let ended = tokio::time::timeout(Duration::from_secs(1), stopped.recv()).await;
        assert!(ended.is_ok(), "the child task still runs");
    }

    #[tokio::test(start_paused = true)]
    async fn a_webhook_cuts_the_wait_short_even_when_it_came_first() {
        let wakers = Wakers::default();
        let repo = RepoName::parse("o/r").unwrap();
        let hour = Duration::from_secs(3600);

        wakers.wake_repo(1, &repo);
        let start = tokio::time::Instant::now();
        wakers.wait(1, &repo, hour).await;
        assert_eq!(start.elapsed(), Duration::ZERO);

        // Another repo's webhook does not count.
        wakers.wake_repo(1, &RepoName::parse("o/other").unwrap());
        wakers.wait(1, &repo, hour).await;
        assert_eq!(start.elapsed(), hour);
    }

    #[tokio::test]
    async fn job_output_inside_the_pr_files_passes() {
        check(&[("a.txt", "pr, resolved\n")]).await.unwrap();
    }

    #[tokio::test]
    async fn job_output_outside_the_pr_files_is_rejected() {
        let err = check(&[("a.txt", "pr\n"), ("b.txt", "sneaky\n")])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the PR: b.txt"), "{err}");
    }

    /// A job result that merges the trunk, or another commit, into the PR head, which changed
    /// `a.txt`, and then changes `files`, checked as `update` allows.
    async fn check_merge(
        update: Update,
        of_trunk: bool,
        files: &[(&str, &str)],
    ) -> Result<Updated> {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        let base = commit(&work, &[("a.txt", "1\n"), ("b.txt", "1\n")]);
        let head = commit(&work, &[("a.txt", "pr\n")]);
        git(&work, &["checkout", "-q", "--detach", &base]);
        let trunk = commit(&work, &[("c.txt", "trunk\n")]);
        let other = commit(&work, &[("d.txt", "not the trunk\n")]);
        git(&work, &["checkout", "-q", "--detach", &head]);
        let into = if of_trunk { &trunk } else { &other };
        git(&work, &["merge", "-q", "--no-ff", "-m", "merge", into]);
        if !files.is_empty() {
            for (f, c) in files {
                std::fs::write(work.join(f), c).unwrap();
                git(&work, &["add", f]);
            }
            git(&work, &["commit", "-q", "--amend", "--no-edit"]);
        }
        let result = git(&work, &["rev-parse", "HEAD"]);

        let cache = tmp.path().join("cache");
        std::fs::create_dir(&cache).unwrap();
        git(&cache, &["init", "-q", "--bare"]);
        git(
            &cache,
            &[
                "fetch",
                "-q",
                work.to_str().unwrap(),
                &format!("{head}:refs/pr"),
                &format!("{trunk}:refs/trunk"),
            ],
        );
        let out = tmp.path().join("out");
        std::fs::create_dir(&out).unwrap();
        Git.create_bundle(&work, &out.join(BUNDLE_FILE), &result, &trunk)
            .await
            .unwrap();
        let commits = Commits {
            head: &head,
            onto: &trunk,
            below: None,
        };
        check_job_output(&Git, &cache, &out, 1, commits, update).await
    }

    #[tokio::test]
    async fn a_merge_of_the_base_into_the_pr_passes_where_the_job_may_merge() {
        let ok = check_merge(Update::Either, true, &[]).await.unwrap();
        assert!(ok.merged);
        let resolved = check_merge(Update::Merge, true, &[("a.txt", "pr, resolved\n")]).await;
        assert!(resolved.unwrap().merged);

        let err = check_merge(Update::Rebase, true, &[]).await.unwrap_err();
        assert!(
            err.to_string().contains("merged where it was to rebase"),
            "{err}"
        );
        let err = check_merge(Update::Either, false, &[]).await.unwrap_err();
        assert!(err.to_string().contains("not of the base branch"), "{err}");
        let err = check_merge(Update::Either, true, &[("b.txt", "sneaky\n")])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the PR: b.txt"), "{err}");
    }
}
