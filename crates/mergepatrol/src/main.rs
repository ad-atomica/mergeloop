mod cached;
mod config;
mod credentials;
mod github;
mod job;
mod publish;
mod queue;
mod redeliver;
mod review;
mod slots;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use mergepatrol_analytics::Analytics;
use mergepatrol_billing::Billing;
use mergepatrol_executor::kelos::KelosLaunch;
use mergepatrol_executor::proxy::{ApiProxy, Upstreams};
use mergepatrol_executor::remote::{Mailbox, RemoteExecutor};
use mergepatrol_executor::sandbox::{KUBE_REQUEST_TIMEOUT, Kube, START_PORT, SandboxLaunch};
use mergepatrol_executor::{DockerExecutor, Executor, LocalExecutor};
use mergepatrol_github::App;
use mergepatrol_github::setup::random_token;
use mergepatrol_store::{BuildStore, GITHUB_APP, PgStore, Scope, Store, Vault};
use mergepatrol_web::WebConfig;
use tracing_subscriber::EnvFilter;

use crate::config::{Config, ExecutorConfig};
use crate::queue::Ctx;

/// Longer than the resolver's and the verify commands' own limits.
const JOB_TIMEOUT: Duration = Duration::from_secs(40 * 60);

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("job") {
        // `mergepatrol job --out <dir>`, `--remote <link>` or `--serve <port>`: runs inside the
        // sandbox, with no config.
        return match args.get(2..4) {
            Some([flag, dir]) if flag == "--out" => job::main(PathBuf::from(dir)).await,
            Some([flag, link]) if flag == "--remote" => job::main_remote(link).await,
            Some([flag, port]) if flag == "--serve" => job::main_serve(port.parse()?).await,
            _ => anyhow::bail!(
                "usage: mergepatrol job --out <dir> | --remote <link> | --serve <port>"
            ),
        };
    }
    if args.get(1).map(String::as_str) == Some("--version") {
        println!("MergeLoop {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let [_, cmd, url] = args.as_slice()
        && cmd == "hosted-manifest"
    {
        // For deploy/gcp/hosted-app.sh, which creates the hosted App once.
        println!("{}", mergepatrol_github::setup::hosted_manifest(url));
        return Ok(());
    }
    orchestrator().await
}

async fn orchestrator() -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let mut config = Config::from_env()?;
    tokio::fs::create_dir_all(&config.data_dir).await?;

    let pg = Arc::new(PgStore::connect(&config.database_url).await?);
    let store: Arc<dyn Store> = pg.clone();
    let builds: Arc<dyn BuildStore> = pg.clone();
    let vault = Arc::new(Vault::new(store.clone(), &config.secret_key)?);
    let rotated = vault.rotate().await?;
    if rotated > 0 {
        tracing::info!(
            rotated,
            "re-encrypted the stored secrets with the first MERGEPATROL_SECRET_KEY: keep the others until nothing that started with them is still running, as Rotate the secret key in the README says"
        );
    }

    let hosted_app = match &config.hosted_app {
        Some(h) => {
            let app = App::new(h.id, h.private_key.as_bytes())?;
            let creds = app
                .credentials(
                    h.private_key.clone(),
                    h.client_id.clone(),
                    h.client_secret.clone(),
                    h.webhook_secret.clone(),
                )
                .await?;
            tracing::info!(app = %creds.slug, "hosted GitHub App");
            Some(creds)
        }
        None => None,
    };

    // Self-hosted first run: whoever reads this log can set MergeLoop up from the dashboard.
    let setup_token = match (
        &hosted_app,
        vault.status(Scope::Instance, GITHUB_APP).await?,
    ) {
        (Some(_), _) | (None, Some(_)) => None,
        (None, None) => {
            let token = random_token(18);
            tracing::warn!(
                setup_token = %token,
                url = %config.public_url,
                "no GitHub App yet: open the dashboard and enter this setup token"
            );
            Some(token)
        }
    };

    let mailbox = Arc::new(Mailbox::default());
    let mut upstreams = Upstreams::default();
    if let Some(url) = &config.openai_upstream {
        tracing::info!(%url, "OpenAI API requests go to another API, ChatGPT logins still to ChatGPT");
        upstreams.openai = url.clone();
    }
    let proxy = Arc::new(ApiProxy::new(upstreams));
    let executor: Arc<dyn Executor> = match &config.executor {
        ExecutorConfig::Local => {
            tracing::warn!("jobs run as local processes, without a sandbox");
            Arc::new(LocalExecutor {
                program: std::env::current_exe().context("find the mergepatrol binary")?,
                args: Vec::new(),
                timeout: JOB_TIMEOUT,
            })
        }
        ExecutorConfig::Docker {
            image,
            runtime,
            network,
            resolv_conf,
            memory,
            cpus,
        } => {
            tracing::info!(%image, runtime = ?runtime, network = ?network, "jobs run in containers");
            Arc::new(DockerExecutor {
                image: image.clone(),
                runtime: runtime.clone(),
                network: network.clone(),
                resolv_conf: resolv_conf.clone(),
                memory: memory.clone(),
                cpus: cpus.clone(),
                timeout: JOB_TIMEOUT,
            })
        }
        ExecutorConfig::AgentSandbox {
            namespace,
            warm_pool,
        } => {
            tracing::info!(%namespace, %warm_pool, "jobs run in GKE sandboxes");
            Arc::new(RemoteExecutor {
                mailbox: mailbox.clone(),
                base_url: config.job_proxy_url.clone(),
                launch: Box::new(SandboxLaunch {
                    kube: Kube::in_cluster()?,
                    namespace: namespace.clone(),
                    warm_pool: warm_pool.clone(),
                    timeout: JOB_TIMEOUT,
                    start_port: START_PORT,
                }),
                timeout: JOB_TIMEOUT,
            })
        }
        ExecutorConfig::Kelos {
            namespace,
            webhook_url,
            rebase_source,
            fix_source,
        } => {
            tracing::info!(%namespace, %webhook_url, %rebase_source, %fix_source, "jobs run as Kelos Tasks");
            Arc::new(RemoteExecutor {
                mailbox: mailbox.clone(),
                base_url: config.job_proxy_url.clone(),
                launch: Box::new(KelosLaunch {
                    kube: Kube::in_cluster()?,
                    namespace: namespace.clone(),
                    webhook_url: webhook_url.clone(),
                    rebase_source: rebase_source.clone(),
                    fix_source: fix_source.clone(),
                    webhook: reqwest::Client::builder()
                        .timeout(KUBE_REQUEST_TIMEOUT)
                        .build()?,
                }),
                timeout: JOB_TIMEOUT,
            })
        }
    };

    let billing = config.stripe.take().map(|stripe| {
        tracing::info!("billing is on");
        Arc::new(Billing::new(pg.clone(), stripe, &config.public_url))
    });
    let bind = config.bind;
    let analytics = Analytics::new(config.posthog_key.clone(), &config.posthog_host);
    let ctx = Arc::new(Ctx {
        vault: vault.clone(),
        hosted_app: hosted_app.clone(),
        store: store.clone(),
        executor,
        proxy: proxy.clone(),
        chatgpt: Default::default(),
        jobs: slots::JobSlots::new(config.max_jobs),
        wakers: Arc::default(),
        analytics: analytics.clone(),
        prs: Default::default(),
        job_errors: Default::default(),
        unpinned: Default::default(),
        billing: billing.clone(),
        reviews: Default::default(),
        caches: Default::default(),
        prep: Default::default(),
        flakes: Default::default(),
        config,
    });

    match &ctx.config.allowed_org {
        Some(org) => tracing::info!(%org, "only members of this GitHub organization can sign in"),
        None => tracing::info!("anyone with a GitHub account can sign in"),
    }
    let web = WebConfig {
        hosted_app,
        public_url: ctx.config.public_url.clone(),
        setup_token,
        allowed_org: ctx.config.allowed_org.clone(),
        wake: ctx.clone(),
        repo_defaults: ctx.config.repo_defaults.clone(),
        analytics,
        billing,
        chatgpt: Default::default(),
        openai_upstream: ctx.config.openai_upstream.clone(),
    };
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let queues = tokio::spawn(queue::lead(ctx.clone(), pg, stopped));

    let dashboard = mergepatrol_web::router(store, builds, vault, web);
    let jobs = proxy.router().merge(mailbox.router());
    let (app, jobs) = split(dashboard, jobs, ctx.config.job_proxy_bind);
    if let Some((proxy_bind, jobs)) = jobs {
        let listener = tokio::net::TcpListener::bind(proxy_bind).await?;
        tracing::info!(bind = %proxy_bind, "model API proxy and links for jobs");
        tokio::spawn(axum::serve(listener, jobs).into_future());
    }
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, "dashboard");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            stopping().await;
            // Stops the queues and lets go of the queue lock first, so the instance that
            // replaces this one takes over the queues while this one finishes its requests.
            tracing::info!("stopping");
            let _ = stop.send(true);
            let _ = queues.await;
        })
        .await?;
    Ok(())
}

/// What the dashboard's listener serves, and what the jobs' own does, when they have one at
/// `jobs_bind`. Only there then: the dashboard's may be public, and a job's token spends the
/// model key.
fn split(
    dashboard: Router,
    jobs: Router,
    jobs_bind: Option<SocketAddr>,
) -> (Router, Option<(SocketAddr, Router)>) {
    match jobs_bind {
        Some(bind) => (dashboard, Some((bind, jobs))),
        None => (dashboard.merge(jobs), None),
    }
}

/// Resolves on SIGTERM, which a deploy sends, or on Ctrl-C. As PID 1 in a container, the
/// process would otherwise ignore SIGTERM, until the platform kills it.
async fn stopping() {
    let term = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
            }
            Err(e) => {
                tracing::error!(error = %e, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    tokio::select! {
        _ = term => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}

#[cfg(test)]
mod tests {
    use axum::routing::get;

    use super::*;

    /// The status of `GET path` at a server of `app`.
    async fn status(app: &Router, path: &str) -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}{path}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, app.clone()).into_future());
        reqwest::get(url).await.unwrap().status().as_u16()
    }

    #[tokio::test]
    async fn the_dashboard_serves_job_routes_only_without_a_listener_for_them() {
        let route = |path| Router::new().route(path, get(|| async {}));
        let routers = || (route("/dashboard"), route("/job"));

        let (dashboard, jobs) = routers();
        let bind = "127.0.0.1:8081".parse().unwrap();
        let (app, own) = split(dashboard, jobs, Some(bind));
        let (at, own) = own.unwrap();
        assert_eq!(at, bind);
        assert_eq!(status(&app, "/dashboard").await, 200);
        assert_eq!(status(&app, "/job").await, 404);
        assert_eq!(status(&own, "/job").await, 200);

        let (dashboard, jobs) = routers();
        let (app, own) = split(dashboard, jobs, None);
        assert_eq!(status(&app, "/job").await, 200);
        assert!(own.is_none());
    }
}
