//! Launches each rebase or fix job as a Kelos Task (kelos.dev). The orchestrator posts
//! `{id, link}` to Kelos's generic webhook, at the source of the TaskSpawner for the job's kind,
//! and the spawner creates the Task `mergeloop-<id>`, whose prompt is the link. The orchestrator
//! only reads the Task: its service account needs `get` on `tasks.kelos.dev`, nothing more.

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use mergepatrol_core::SpendTask;
use serde_json::json;

use crate::remote::{Launch, Launched, random_token, watch};
use crate::sandbox::Kube;

const TASKS: &str = "apis/kelos.dev/v1alpha2";
/// The spawners' `nameTemplate` is `mergeloop-{{.id}}`.
pub const TASK_PREFIX: &str = "mergeloop-";
/// Kelos cuts a Task's name to this many characters.
const MAX_TASK_NAME: usize = 63;
/// 48 random bits: a job's id may be cut to its end, so the nonce alone tells launches apart.
const NONCE_LEN: usize = 12;

/// Launches a rebase through the source `rebase_source`, and a fix through `fix_source`, of
/// Kelos's generic webhook at `webhook_url`. Each spawner owns its agent, so review has none.
pub struct KelosLaunch {
    pub kube: Kube,
    /// Where the spawners create their Tasks.
    pub namespace: String,
    /// The generic webhook server's root, without a trailing slash: posts go to
    /// `<webhook_url>/webhook/<source>`.
    pub webhook_url: String,
    pub rebase_source: String,
    pub fix_source: String,
    /// For the webhook: not `kube.http`, as the webhook is no Kubernetes API, and must never
    /// get the service account's token.
    pub webhook: reqwest::Client,
}

#[async_trait]
impl Launch for KelosLaunch {
    async fn launch(&self, job_id: &str, task: SpendTask, link: &str) -> Result<Box<dyn Launched>> {
        let source = match task {
            SpendTask::Rebase => &self.rebase_source,
            SpendTask::Fix => &self.fix_source,
            SpendTask::Review => bail!(
                "no Kelos spawner for review: turn MergeLoop's review off with the kelos executor"
            ),
        };
        // A new id each launch: Kelos skips a Task name it already has, and still answers 200.
        let id = task_id(job_id, &random_token()[..NONCE_LEN]);
        let res = self
            .webhook
            .post(format!("{}/webhook/{source}", self.webhook_url))
            .json(&json!({ "id": id, "link": link }))
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .with_context(|| format!("send {job_id} to Kelos's webhook source {source}"))?;
        if !res.status().is_success() {
            bail!(
                "Kelos's webhook source {source} refused {job_id}: {}",
                res.status()
            );
        }
        let job = KelosTask {
            kube: self.kube.clone(),
            namespace: self.namespace.clone(),
            name: format!("{TASK_PREFIX}{id}"),
        };
        // Kelos creates the Task before it answers, or not at all: it also answers 200 when no
        // spawner takes the source, or when the spawner is suspended, at its `maxConcurrency`, or
        // filters the post out.
        if self.kube.find(&job.path()).await?.is_none() {
            bail!(
                "Kelos made no Task {} in {}: check that a TaskSpawner there takes source {source}, is not suspended, and is under its maxConcurrency, and that {} is the spawners' namespace",
                job.name,
                self.namespace,
                self.namespace
            );
        }
        tracing::info!(job = job_id, task = %job.name, "job started as a Kelos Task");
        Ok(Box::new(job))
    }
}

/// The id for the Task `mergeloop-<id>`: the end of the job's id, which holds its PR and head,
/// then `nonce`. Kelos lowercases a Task's name, turns what is not a letter, digit, `-` or `.`
/// into `-`, and cuts it to 63 characters. The name is already all of that, so Kelos keeps it as
/// it is, nonce and all.
fn task_id(job_id: &str, nonce: &str) -> String {
    let room = MAX_TASK_NAME - TASK_PREFIX.len() - 1 - nonce.len();
    let job: Vec<char> = job_id
        .chars()
        .map(|c| match c.to_ascii_lowercase() {
            c @ ('a'..='z' | '0'..='9') => c,
            _ => '-',
        })
        .collect();
    let job: String = job[job.len().saturating_sub(room)..].iter().collect();
    match job.trim_matches('-') {
        "" => nonce.to_owned(),
        job => format!("{job}-{nonce}"),
    }
}

/// The job's Task. Dropping it stops nothing: the orchestrator may not delete Tasks. A Task cut
/// off runs on until its pod's `activeDeadlineSeconds`, but its link and model token stop working.
struct KelosTask {
    kube: Kube,
    namespace: String,
    name: String,
}

impl KelosTask {
    fn path(&self) -> String {
        format!("{TASKS}/namespaces/{}/tasks/{}", self.namespace, self.name)
    }

    /// `None` while the Task runs; then whether it succeeded.
    async fn poll(&self) -> Result<Option<Result<()>>> {
        // It was there at launch, so it was deleted, and with it its pod and why it ended: a
        // `ttlSecondsAfterFinished` under the poll, or a hand.
        let Some(task) = self.kube.find(&self.path()).await? else {
            return Ok(Some(Err(anyhow::anyhow!(
                "the Kelos Task {} was deleted before MergeLoop saw it end",
                self.name
            ))));
        };
        match task["status"]["phase"].as_str() {
            Some("Succeeded") => Ok(Some(Ok(()))),
            Some("Failed") => Ok(Some(Err(anyhow::anyhow!(
                "the Kelos Task {} failed: {}. See kubectl -n {} describe tasks.kelos.dev {}",
                self.name,
                task["status"]["message"]
                    .as_str()
                    .unwrap_or("Kelos gave no reason"),
                self.namespace,
                self.name,
            )))),
            _ => Ok(None),
        }
    }
}

#[async_trait]
impl Launched for KelosTask {
    async fn ended(&self) -> Result<()> {
        watch(|| self.poll()).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::{Path as UrlPath, State};
    use axum::http::StatusCode;
    use axum::routing::{get, post};
    use serde_json::Value;

    use super::*;

    /// Kelos: its generic webhook, which creates a Task as a spawner would, and the Kubernetes
    /// API's Tasks.
    struct Api {
        /// What the webhook answers.
        status: Mutex<StatusCode>,
        /// Whether a post makes a Task: a missing spawner makes none, and still answers 200.
        creates: Mutex<bool>,
        /// Each post: its source, and its body.
        posts: Mutex<Vec<(String, Value)>>,
        /// By name.
        tasks: Mutex<HashMap<String, Value>>,
    }

    impl Default for Api {
        fn default() -> Self {
            Self {
                status: Mutex::new(StatusCode::OK),
                creates: Mutex::new(true),
                posts: Mutex::default(),
                tasks: Mutex::default(),
            }
        }
    }

    async fn serve(api: Arc<Api>) -> String {
        let app = Router::new()
            .route(
                "/webhook/{source}",
                post(
                    |State(api): State<Arc<Api>>,
                     UrlPath(source): UrlPath<String>,
                     axum::Json(body): axum::Json<Value>| async move {
                        let status = *api.status.lock().unwrap();
                        if status.is_success() && *api.creates.lock().unwrap() {
                            let name = format!("mergeloop-{}", body["id"].as_str().unwrap());
                            let task = json!({ "status": { "phase": "Pending" } });
                            api.tasks.lock().unwrap().entry(name).or_insert(task);
                        }
                        api.posts.lock().unwrap().push((source, body));
                        status
                    },
                ),
            )
            .route(
                "/apis/kelos.dev/v1alpha2/namespaces/jobs/tasks/{name}",
                get(
                    |State(api): State<Arc<Api>>, UrlPath(name): UrlPath<String>| async move {
                        match api.tasks.lock().unwrap().get(&name) {
                            Some(task) => (StatusCode::OK, axum::Json(task.clone())),
                            None => (
                                StatusCode::NOT_FOUND,
                                axum::Json(json!({ "message": "not found" })),
                            ),
                        }
                    },
                ),
            )
            .with_state(api);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, app).into_future());
        format!("http://{addr}")
    }

    async fn launcher(api: &Arc<Api>) -> KelosLaunch {
        let base = serve(api.clone()).await;
        let token = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(token.path(), "t\n").unwrap();
        KelosLaunch {
            kube: Kube {
                base: base.clone(),
                token_file: token.into_temp_path().keep().unwrap(),
                http: reqwest::Client::new(),
            },
            namespace: "jobs".into(),
            webhook_url: base,
            rebase_source: "mergeloop-rebase".into(),
            fix_source: "mergeloop-fix".into(),
            webhook: reqwest::Client::new(),
        }
    }

    fn posts(api: &Api) -> Vec<(String, Value)> {
        api.posts.lock().unwrap().clone()
    }

    /// The Task a post made: `mergeloop-<id>`.
    fn task(api: &Api, post: &(String, Value)) -> String {
        let name = format!("mergeloop-{}", post.1["id"].as_str().unwrap());
        assert!(api.tasks.lock().unwrap().contains_key(&name), "{name}");
        name
    }

    #[tokio::test]
    async fn a_rebase_and_a_fix_go_to_their_own_sources_with_the_link() {
        let api = Arc::new(Api::default());
        let launch = launcher(&api).await;
        launch
            .launch("o-r-1-abc", SpendTask::Rebase, "http://orch/jobs/t1")
            .await
            .unwrap();
        launch
            .launch("o-r-1-fix-abc", SpendTask::Fix, "http://orch/jobs/t2")
            .await
            .unwrap();
        let posts = posts(&api);
        assert_eq!(posts[0].0, "mergeloop-rebase");
        assert_eq!(posts[0].1["link"], "http://orch/jobs/t1");
        assert!(posts[0].1["id"].as_str().unwrap().starts_with("o-r-1-abc-"));
        assert_eq!(posts[1].0, "mergeloop-fix");
        assert_eq!(posts[1].1["link"], "http://orch/jobs/t2");
        assert_eq!(posts[0].1.as_object().unwrap().len(), 2, "{:?}", posts[0].1);
        task(&api, &posts[0]);
        task(&api, &posts[1]);
    }

    #[tokio::test]
    async fn each_launch_of_a_job_gets_its_own_task() {
        let api = Arc::new(Api::default());
        let launch = launcher(&api).await;
        for _ in 0..2 {
            launch
                .launch("o-r-1-abc", SpendTask::Rebase, "http://orch/jobs/t")
                .await
                .unwrap();
        }
        let posts = posts(&api);
        assert_ne!(posts[0].1["id"], posts[1].1["id"]);
        assert_eq!(api.tasks.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_webhook_that_refuses_fails_the_launch() {
        let api = Arc::new(Api::default());
        *api.status.lock().unwrap() = StatusCode::INTERNAL_SERVER_ERROR;
        let err = launcher(&api)
            .await
            .launch("o-r-1-abc", SpendTask::Rebase, "http://orch/jobs/t")
            .await
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("refused o-r-1-abc: 500"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_task_that_never_appears_fails_the_launch() {
        let api = Arc::new(Api::default());
        *api.creates.lock().unwrap() = false;
        let err = launcher(&api)
            .await
            .launch("o-r-1-abc", SpendTask::Fix, "http://orch/jobs/t")
            .await
            .err()
            .unwrap();
        let err = format!("{err:#}");
        assert!(
            err.contains("Kelos made no Task mergeloop-o-r-1-abc-"),
            "{err}"
        );
        assert!(err.contains("in jobs"), "{err}");
        assert!(err.contains("takes source mergeloop-fix"), "{err}");
    }

    #[tokio::test]
    async fn a_review_has_no_spawner() {
        let api = Arc::new(Api::default());
        let launch = launcher(&api).await;
        let err = launch
            .launch("o-r-1-review-abc", SpendTask::Review, "http://orch/jobs/t")
            .await
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("no Kelos spawner for review"),
            "{err}"
        );
        assert!(posts(&api).is_empty(), "nothing went to Kelos");
    }

    #[tokio::test]
    async fn the_job_runs_until_its_task_ends() {
        let api = Arc::new(Api::default());
        let launch = launcher(&api).await;
        launch
            .launch("o-r-1-abc", SpendTask::Rebase, "http://orch/jobs/t")
            .await
            .unwrap();
        let job = KelosTask {
            kube: launch.kube.clone(),
            namespace: "jobs".into(),
            name: task(&api, &posts(&api)[0]),
        };
        let set = |status: Value| {
            api.tasks
                .lock()
                .unwrap()
                .insert(job.name.clone(), json!({ "status": status }));
        };
        assert!(job.poll().await.unwrap().is_none());
        set(json!({ "phase": "Running" }));
        assert!(job.poll().await.unwrap().is_none());
        set(json!({ "phase": "Succeeded" }));
        assert!(matches!(job.poll().await.unwrap(), Some(Ok(()))));
        set(json!({ "phase": "Failed", "message": "agent exited with code 2" }));
        let err = job.poll().await.unwrap().unwrap().unwrap_err().to_string();
        assert!(err.contains("failed: agent exited with code 2"), "{err}");
        assert!(
            err.contains(&format!(
                "kubectl -n jobs describe tasks.kelos.dev {}",
                job.name
            )),
            "{err}"
        );
        api.tasks.lock().unwrap().clear();
        let err = job.poll().await.unwrap().unwrap().unwrap_err().to_string();
        assert!(
            err.contains("was deleted before MergeLoop saw it end"),
            "{err}"
        );
    }

    /// Kelos's `sanitizeName` (internal/taskbuilder/builder.go, v0.65.0), which every Task name
    /// from a `nameTemplate` goes through.
    fn kelos_sanitize(s: &str) -> String {
        let name: String = s
            .to_lowercase()
            .chars()
            .map(|c| match c {
                'a'..='z' | '0'..='9' | '-' | '.' => c,
                _ => '-',
            })
            .collect();
        let name = &name[..name.len().min(63)];
        name.split('.')
            .map(|l| l.trim_matches('-'))
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(".")
    }

    #[test]
    fn kelos_keeps_the_task_name_as_it_is_nonce_and_all() {
        let long = "Some_Org.io-a.Very.Long_Repository_Name-With.Dots-12345-fix-0123abcd-merge";
        for job_id in [long, "o-r-1-abcdef12", "-_-", "ÄÖ-é"] {
            let id = task_id(job_id, "9f8e7d6c5b4a");
            let name = format!("{TASK_PREFIX}{id}");
            assert_eq!(kelos_sanitize(&name), name, "{job_id}");
            assert!(name.len() <= MAX_TASK_NAME, "{name}");
            assert!(id.ends_with("9f8e7d6c5b4a"), "{id}");
            assert!(!id.starts_with('-'), "{id}");
        }
        assert_eq!(task_id("O_r-1", "ab"), "o-r-1-ab");
        assert_eq!(task_id("-_-", "ab"), "ab");
        // The cut keeps the PR and the head.
        assert!(
            task_id(long, "9f8e7d6c5b4a").ends_with("-12345-fix-0123abcd-merge-9f8e7d6c5b4a"),
            "{}",
            task_id(long, "9f8e7d6c5b4a")
        );
    }
}
