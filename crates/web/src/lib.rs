//! The HTTP server: the JSON API under `/api`, sign-in and setup, and the dashboard (the built
//! `ui/`, embedded). The API types derive `TS`. `cargo test` writes them to `ui/src/api/`.

mod api;
mod auth;
mod blog;
mod builds;
mod changelog;
mod docs;
mod gate;
mod mcp;
mod need;
mod oauth;
mod pr_reply;
mod review;
mod review_stats;
mod routes;
mod ui;
mod v1;
mod webhook;

use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use mergepatrol_analytics::Analytics;
use mergepatrol_core::RepoSettings;
use mergepatrol_github::{AppCredentials, GitHub};
use mergepatrol_resolver::ChatGptAuth;
use mergepatrol_store::{BuildStore, GITHUB_APP, Scope, Store, Vault};
use parking_lot::Mutex;
use secrecy::ExposeSecret;

pub use api::*;
pub use auth::{
    AnalyticsView, AppView, ManifestForm, ManifestRequest, SessionStatus, SessionView, Unlock,
    UserView,
};
pub use builds::*;
pub use gate::merge_requested;
pub use review::*;
pub use webhook::Wake;

pub struct WebConfig {
    /// The hosted GitHub App, from the environment. `None` self-hosted: the App is created in
    /// the dashboard and kept in the vault.
    pub hosted_app: Option<AppCredentials>,
    /// Where users reach the dashboard, for example `http://localhost:8080`. GitHub redirects here.
    pub public_url: String,
    /// Unlocks the first-run setup. `None` once the GitHub App exists.
    pub setup_token: Option<String>,
    /// The GitHub organization whose members alone can use MergeLoop. `None`: any GitHub user.
    pub allowed_org: Option<String>,
    /// Webhooks wake the queue of the repo they name.
    pub wake: Arc<dyn Wake>,
    /// The settings of a repo whose config file leaves them out.
    pub repo_defaults: RepoSettings,
    /// Product analytics: off self-hosted.
    pub analytics: Analytics,
    /// OpenAI's sign-in, for ChatGPT logins.
    pub chatgpt: ChatGptAuth,
    /// Another API that serves OpenAI's, such as a LiteLLM proxy: the root, without `/v1`. An
    /// OpenAI key is checked there.
    pub openai_upstream: Option<String>,
}

#[derive(Clone)]
struct AppState {
    store: Arc<dyn Store>,
    builds: Arc<dyn BuildStore>,
    vault: Arc<Vault>,
    public_url: Arc<str>,
    hosted_app: Option<Arc<AppCredentials>>,
    setup_token: Arc<Mutex<Option<String>>>,
    allowed_org: Option<Arc<str>>,
    wake: Arc<dyn Wake>,
    repo_defaults: Arc<RepoSettings>,
    analytics: Analytics,
    chatgpt: ChatGptAuth,
    openai_upstream: Option<Arc<str>>,
    /// What GitHub said lately of the tokens MCP calls come with.
    seen: Arc<auth::Seen>,
    /// The `/api/v1` calls each caller has left.
    budgets: Arc<v1::Budgets>,
    /// Where GitHub is: a fake in tests.
    github: GitHub,
}

impl AppState {
    async fn app_credentials(&self) -> anyhow::Result<Option<AppCredentials>> {
        if let Some(app) = &self.hosted_app {
            return Ok(Some((**app).clone()));
        }
        match self.vault.get(Scope::Instance, GITHUB_APP).await? {
            Some(json) => Ok(Some(serde_json::from_str(json.expose_secret())?)),
            None => Ok(None),
        }
    }

    fn secure_cookies(&self) -> bool {
        self.public_url.starts_with("https://")
    }
}

pub fn router(
    store: Arc<dyn Store>,
    builds: Arc<dyn BuildStore>,
    vault: Arc<Vault>,
    config: WebConfig,
) -> Router {
    serve(state(store, builds, vault, config))
}

fn state(
    store: Arc<dyn Store>,
    builds: Arc<dyn BuildStore>,
    vault: Arc<Vault>,
    config: WebConfig,
) -> AppState {
    AppState {
        store,
        builds,
        vault,
        public_url: config.public_url.trim_end_matches('/').into(),
        hosted_app: config.hosted_app.map(Arc::new),
        setup_token: Arc::new(Mutex::new(config.setup_token)),
        allowed_org: config.allowed_org.map(Into::into),
        wake: config.wake,
        repo_defaults: Arc::new(config.repo_defaults),
        analytics: config.analytics,
        chatgpt: config.chatgpt,
        openai_upstream: config.openai_upstream.map(Into::into),
        seen: Arc::default(),
        budgets: Arc::default(),
        github: GitHub::default(),
    }
}

fn serve(state: AppState) -> Router {
    routes::router()
        .fallback(ui::serve)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            same_origin,
        ))
        .layer(axum::middleware::from_fn(no_store))
        .with_state(state)
}

/// Where callers that are no browser post, which read no cookie: GitHub's and Stripe's webhooks,
/// which they sign, and an MCP client's registration and its trade of a code for a token.
const NOT_FROM_BROWSERS: [&str; 3] = ["/webhooks/", "/oauth/register", "/oauth/token"];

/// A request a cookie authenticates must come from MergeLoop's own pages, but for a read. Its
/// cookies are `SameSite=Lax`, which a page on a sibling subdomain or another port of the same
/// site passes, so such a page could post as the signed-in user. A browser says where a request
/// comes from: its `Origin` must be the public URL's, or its `Sec-Fetch-Site` `same-origin`.
/// Anything else is refused before it is routed. A bearer token is no browser's, and wins over
/// the cookie: a page cannot send one to another origin, as this server answers no CORS.
async fn same_origin(
    axum::extract::State(state): axum::extract::State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let headers = req.headers();
    let read = matches!(
        *req.method(),
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    );
    let cookie = headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .any(|v| !v.as_bytes().trim_ascii().is_empty());
    let path = req.uri().path();
    if read
        || !cookie
        || auth::bearer(headers).is_some()
        || NOT_FROM_BROWSERS.iter().any(|p| path.starts_with(p))
    {
        return next.run(req).await;
    }
    let sent_from = headers
        .get(axum::http::header::ORIGIN)
        .map(|v| v.as_bytes());
    let from_here = sent_from
        .zip(origin(&state.public_url))
        .is_some_and(|(sent, ours)| sent.eq_ignore_ascii_case(ours.as_bytes()))
        || headers.get("sec-fetch-site").map(|v| v.as_bytes()) == Some(b"same-origin");
    if !from_here {
        return ApiError::Status(
            StatusCode::FORBIDDEN,
            "This request came from another site: send it from MergeLoop's own pages.".into(),
        )
        .into_response();
    }
    next.run(req).await
}

/// The origin of `url`, as a browser writes it in `Origin`: its scheme and host in lower case, and
/// its port unless it is the scheme's own.
fn origin(url: &str) -> Option<String> {
    let uri: axum::http::Uri = url.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let own = match scheme.as_str() {
        "https" => 443,
        "http" => 80,
        _ => 0,
    };
    Some(match uri.port_u16().filter(|p| *p != own) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// Where every answer is someone's own: their session, workspace, sign-in or setup.
const PRIVATE: [&str; 5] = [
    "/api/session",
    "/api/w/",
    "/api/setup/",
    "/auth/",
    "/setup/",
];

/// `Cache-Control: no-store` on every answer under `PRIVATE`, whichever route or refusal gave it.
async fn no_store(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let private = PRIVATE.iter().any(|p| req.uri().path().starts_with(p));
    let mut res = next.run(req).await;
    if private {
        res.headers_mut().insert(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        );
    }
    res
}

enum ApiError {
    /// A message for the user.
    Status(StatusCode, String),
    /// A message for the user, of a kind a client acts on: MCP names it beside the text.
    Refused(Refusal, String),
    /// GitHub's rate limit is used up, until this much later.
    GitHubLimited(std::time::Duration, String),
    Internal(anyhow::Error),
}

/// The refusals a daemon must tell apart, because each asks something different of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// The workspace's build lane is off: wait, and ask again later.
    LaneOff,
    /// The caller no longer holds the build: stop working on it.
    Lost,
    /// The build's issue stopped being a task before it had a PR: give it back.
    Cancelled,
    /// The build went unheard too long: heartbeat it, then ask again.
    Unheard,
    /// GitHub says the caller may not push to the repo: give the build back.
    MayNotPush,
    /// The build's PR merged: report it merged.
    Merged,
    /// A person closed the build's PR without merging it: release the build as stuck.
    Closed,
}

impl Refusal {
    fn status(self) -> StatusCode {
        match self {
            Self::MayNotPush => StatusCode::FORBIDDEN,
            Self::LaneOff
            | Self::Lost
            | Self::Cancelled
            | Self::Unheard
            | Self::Merged
            | Self::Closed => StatusCode::CONFLICT,
        }
    }

    /// Its name in MCP's answer.
    fn name(self) -> &'static str {
        match self {
            Self::LaneOff => "lane_off",
            Self::Lost => "lost",
            Self::Cancelled => "cancelled",
            Self::Unheard => "unheard",
            Self::MayNotPush => "may_not_push",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
}

impl ApiError {
    fn bad_request(m: &str) -> Self {
        Self::Status(StatusCode::BAD_REQUEST, m.to_owned())
    }

    /// For a log.
    fn message(&self) -> String {
        match self {
            Self::Status(code, m) => format!("{code}: {m}"),
            Self::Refused(r, m) => format!("{}: {m}", r.status()),
            Self::GitHubLimited(_, m) => m.clone(),
            Self::Internal(e) => format!("{e:#}"),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        match e.downcast_ref::<mergepatrol_github::RateLimited>() {
            Some(limited) => Self::GitHubLimited(limited.remaining(), format!("{limited}.")),
            None => Self::Internal(e),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Status(code, m) => (code, m).into_response(),
            // MCP reads the refusal back from the response's extensions.
            Self::Refused(r, m) => (r.status(), axum::Extension(r), m).into_response(),
            Self::GitHubLimited(wait, m) => {
                let secs = wait.as_secs().max(1).to_string();
                let retry = [(axum::http::header::RETRY_AFTER, secs)];
                (StatusCode::SERVICE_UNAVAILABLE, retry, m).into_response()
            }
            Self::Internal(e) => {
                tracing::error!(error = %format!("{e:#}"), "API error");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use mergepatrol_core::RepoName;
    use mergepatrol_github::fake;
    use mergepatrol_github::setup::{Pkce, UserToken};
    use mergepatrol_store::{LoginCode, PgStore, Session, SessionKind};
    use sqlx::PgPool;
    use tower::ServiceExt;

    mod allowed_org;
    mod build_lane;
    mod consent;
    mod cross_site;

    const KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";

    /// The public URL of `web_config`, as a browser on the dashboard sends it in `Origin`.
    const DASHBOARD: &str = "http://localhost:8080";

    fn now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    /// The repos woken, and the PRs told pushed, with their new heads.
    #[derive(Default)]
    struct Woken(Mutex<Vec<(u64, String)>>, Mutex<Vec<(u64, u64, String)>>);

    impl Wake for Woken {
        fn wake(&self, installation: u64, repo: mergepatrol_core::RepoName) {
            self.0.lock().push((installation, repo.to_string()));
        }

        fn pushed(
            &self,
            installation: u64,
            _: &mergepatrol_core::RepoName,
            number: u64,
            head: &str,
        ) {
            self.1.lock().push((installation, number, head.to_owned()));
        }
    }

    /// The repos of installation 1 that the GitHub tokens of the test sessions read.
    const READABLE: [&str; 3] = ["o/r", "o/y", "acme/app"];

    /// A router, and the cookie of a user who can access installation 1 only, and in it the
    /// `READABLE` repos only.
    async fn signed_in(pool: PgPool) -> (Router, String) {
        with_app(pool, None, Arc::default()).await
    }

    async fn with_app(
        pool: PgPool,
        hosted_app: Option<AppCredentials>,
        wake: Arc<Woken>,
    ) -> (Router, String) {
        with_config(pool, web_config(hosted_app, wake)).await
    }

    async fn with_config(pool: PgPool, config: WebConfig) -> (Router, String) {
        (
            serve(signed_in_state(pool, config).await),
            "mp_session=tok".into(),
        )
    }

    /// As `signed_in`, with the GitHub App set up, and GitHub answered by `github`.
    async fn with_github(pool: PgPool, github: GitHub) -> (Router, String) {
        let config = web_config(Some(app(None)), Arc::default());
        let mut state = signed_in_state(pool, config).await;
        state.github = github;
        (serve(state), "mp_session=tok".into())
    }

    async fn signed_in_state(pool: PgPool, config: WebConfig) -> AppState {
        let pg = Arc::new(PgStore::migrate(pool).await.unwrap());
        let store: Arc<dyn Store> = pg.clone();
        let vault = Arc::new(Vault::new(store.clone(), KEY).unwrap());
        let state = state(store, pg, vault, config);
        sign_in(&state, "tok", "ada", "ghu_tok").await;
        state.seen.assume_repos("ghu_x", 1, &READABLE);
        state
    }

    /// Signs `login` in with the session `token`, holding their GitHub token `github`, which
    /// reads the `READABLE` repos of installation 1, as GitHub said.
    async fn sign_in(state: &AppState, token: &str, login: &str, github: &str) {
        let user_token = UserToken {
            access_token: github.into(),
            expires_at: Some(now() + 3600),
            refresh_token: None,
        };
        let sealed = state
            .vault
            .seal(
                &format!("session/{}", auth::hash(token)),
                &serde_json::to_string(&user_token).unwrap(),
            )
            .unwrap();
        let session = Session {
            kind: SessionKind::User {
                login: login.into(),
                avatar_url: String::new(),
                installations: vec![1],
            },
            expires_at: now() + 600,
            checked_at: now(),
            github: Some(sealed),
        };
        state
            .store
            .create_session(&auth::hash(token), &session)
            .await
            .unwrap();
        state.seen.assume_repos(github, 1, &READABLE);
    }

    fn web_config(hosted_app: Option<AppCredentials>, wake: Arc<Woken>) -> WebConfig {
        WebConfig {
            hosted_app,
            public_url: "http://localhost:8080".into(),
            setup_token: None,
            allowed_org: None,
            wake,
            repo_defaults: RepoSettings {
                label: mergepatrol_core::DEFAULT_LABEL.into(),
                batch_size: 8,
                agent: mergepatrol_core::AgentSettings {
                    provider: Default::default(),
                    model: "m".into(),
                    effort: "medium".into(),
                    overrides: Default::default(),
                },
                verify: Vec::new(),
                fix_ci: Default::default(),
                branches: Vec::new(),
                review: Default::default(),
            },
            analytics: Analytics::default(),
            chatgpt: ChatGptAuth::default(),
            openai_upstream: None,
        }
    }

    /// Another process on the same database: as after a restart, or on another instance.
    async fn restarted(pool: PgPool, hosted_app: Option<AppCredentials>) -> Router {
        let pg = Arc::new(PgStore::migrate(pool).await.unwrap());
        let store: Arc<dyn Store> = pg.clone();
        let vault = Arc::new(Vault::new(store.clone(), KEY).unwrap());
        router(store, pg, vault, web_config(hosted_app, Arc::default()))
    }

    /// Where a redirect goes, and the cookies it sets.
    fn redirect(res: &Response) -> (String, Vec<String>) {
        let location = res.headers()["location"].to_str().unwrap().to_owned();
        let cookies = res
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_owned())
            .collect();
        (location, cookies)
    }

    fn query_param(url: &str, name: &str) -> String {
        url.split(['?', '&'])
            .find_map(|p| p.strip_prefix(&format!("{name}=")))
            .unwrap()
            .to_owned()
    }

    async fn send(router: &Router, req: Request<Body>) -> Response {
        router.clone().oneshot(req).await.unwrap()
    }

    #[sqlx::test(migrations = false)]
    async fn install_context_survives_sign_in_but_not_a_new_login(pool: PgPool) {
        let (router, _) = with_app(pool, Some(app(None)), Arc::default()).await;
        for (path, expected) in [
            ("/auth/login?installation_id=42", "mp_install=42"),
            ("/auth/login", "mp_install="),
        ] {
            let response = send(
                &router,
                Request::get(path)
                    .header("cookie", "mp_install=99")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
            let (location, cookies) = redirect(&response);
            assert!(location.starts_with("https://github.com/login/oauth/authorize?"));
            assert!(cookies.iter().any(|c| c == expected), "{cookies:?}");
        }
    }

    #[sqlx::test(migrations = false)]
    async fn a_sign_in_survives_a_restart(pool: PgPool) {
        let (before, _) = with_app(pool.clone(), Some(app(None)), Arc::default()).await;
        let res = send(
            &before,
            Request::get("/auth/login").body(Body::empty()).unwrap(),
        )
        .await;
        let (to_github, cookies) = redirect(&res);
        let state = query_param(&to_github, "state");
        let oauth = cookies.iter().find(|c| c.starts_with("mp_oauth=")).unwrap();

        let after = restarted(pool, Some(app(None))).await;
        let callback = |cookie: Option<&str>| {
            let mut req = Request::get(format!("/auth/callback?code=c&state={state}"));
            if let Some(c) = cookie {
                req = req.header("cookie", c);
            }
            req.body(Body::empty()).unwrap()
        };
        // Past the check of the state, up to GitHub's exchange of the code, which fails here.
        let (back, _) = redirect(&send(&after, callback(Some(oauth))).await);
        assert!(back.starts_with("/?error="), "{back}");
        assert!(
            !back.contains("expired") && !back.contains("another"),
            "{back}"
        );
        // Without the browser's cookie, refused.
        let (back, _) = redirect(&send(&after, callback(None)).await);
        assert!(back.contains("another%20browser"), "{back}");
    }

    #[sqlx::test(migrations = false)]
    async fn nothing_private_is_kept_by_a_cache(pool: PgPool) {
        let (router, cookie) = signed_in(pool).await;
        let get = |path: &str, cookie: Option<&str>| {
            let mut req = Request::get(path);
            if let Some(c) = cookie {
                req = req.header("cookie", c);
            }
            req.body(Body::empty()).unwrap()
        };
        // Answered, refused, and asked of no route: each is someone's own.
        for (path, cookie) in [
            ("/api/session", Some(cookie.as_str())),
            ("/api/w/1/repos", Some(cookie.as_str())),
            ("/api/w/1/repos", None),
            ("/auth/logout", None),
            ("/setup/nothing-here", None),
        ] {
            let res = send(&router, get(path, cookie)).await;
            assert_eq!(res.headers()["cache-control"], "no-store", "{path}");
        }
        let health = send(&router, get("/api/health", None)).await;
        assert!(health.headers().get("cache-control").is_none());
    }

    #[sqlx::test(migrations = false)]
    async fn a_callback_says_nothing_of_an_error_before_its_state_is_checked(pool: PgPool) {
        // Any page can send a browser here: its words must not reach MergeLoop's own page.
        let (router, _) = with_app(pool, Some(app(None)), Arc::default()).await;
        let res = send(
            &router,
            Request::get("/auth/callback?error=Call%20us%20at%20555")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let (back, _) = redirect(&res);
        assert!(back.starts_with("/?error="), "{back}");
        assert!(!back.contains("555"), "{back}");

        // A sign-in this browser started still says why GitHub ended it.
        let res = send(
            &router,
            Request::get("/auth/login").body(Body::empty()).unwrap(),
        )
        .await;
        let (to_github, cookies) = redirect(&res);
        let state = query_param(&to_github, "state");
        let oauth = cookies.iter().find(|c| c.starts_with("mp_oauth=")).unwrap();
        let res = send(
            &router,
            Request::get(format!("/auth/callback?error=access_denied&state={state}"))
                .header("cookie", oauth.as_str())
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        let (back, _) = redirect(&res);
        assert!(back.contains("access_denied"), "{back}");
    }

    /// A store and vault on the router's database, as the router sees them.
    async fn store_and_vault(pool: PgPool) -> (Arc<dyn Store>, Vault) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool).await.unwrap());
        let vault = Vault::new(store.clone(), KEY).unwrap();
        (store, vault)
    }

    /// The user session "old" for installation 1, as of `checked_at`, keeping `github`.
    async fn old_session(
        store: &dyn Store,
        vault: &Vault,
        checked_at: i64,
        github: Option<UserToken>,
    ) {
        let hash = auth::hash("old");
        let github = github.map(|g| {
            vault
                .seal(
                    &format!("session/{hash}"),
                    &serde_json::to_string(&g).unwrap(),
                )
                .unwrap()
        });
        let session = Session {
            kind: SessionKind::User {
                login: "ada".into(),
                avatar_url: String::new(),
                installations: vec![1],
            },
            expires_at: now() + 600,
            checked_at,
            github,
        };
        store.create_session(&hash, &session).await.unwrap();
    }

    fn expired_token() -> UserToken {
        UserToken {
            access_token: "ghu_x".into(),
            expires_at: Some(now() - 10),
            refresh_token: None,
        }
    }

    #[sqlx::test(migrations = false)]
    async fn a_session_ends_when_its_github_token_does(pool: PgPool) {
        let (router, _) = signed_in(pool.clone()).await;
        let (store, vault) = store_and_vault(pool).await;
        // Due a check, with an expired token and no refresh token: GitHub would refuse it, so
        // the session ends without asking.
        old_session(&*store, &vault, now() - 2 * 3600, Some(expired_token())).await;
        assert_eq!(
            get(&router, "/api/w/1/lanes", Some("mp_session=old")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(store.session(&auth::hash("old")).await.unwrap(), None);
    }

    #[sqlx::test(migrations = false)]
    async fn a_session_checked_lately_or_from_before_is_not_checked(pool: PgPool) {
        let (router, _) = signed_in(pool.clone()).await;
        let (store, vault) = store_and_vault(pool).await;
        // An hour has not passed: the session is not checked, though GitHub would refuse its
        // token. The token does not read the repos.
        old_session(&*store, &vault, now() - 60, Some(expired_token())).await;
        assert_eq!(
            get(&router, "/api/w/1/settings", Some("mp_session=old")).await,
            StatusCode::OK
        );
        assert_eq!(
            get(&router, "/api/w/1/lanes", Some("mp_session=old")).await,
            StatusCode::UNAUTHORIZED
        );
        // A session from before sessions kept the token lasts out its time as it is, but
        // signs in again to see which repos it can read.
        store.delete_session(&auth::hash("old")).await.unwrap();
        old_session(&*store, &vault, 0, None).await;
        assert_eq!(
            get(&router, "/api/w/1/settings", Some("mp_session=old")).await,
            StatusCode::OK
        );
        for path in ["/api/w/1/lanes", "/api/w/1/events?repo=o/r"] {
            assert_eq!(
                get(&router, path, Some("mp_session=old")).await,
                StatusCode::UNAUTHORIZED
            );
        }
    }

    #[sqlx::test(migrations = false)]
    async fn the_queue_changes_only_as_the_user(pool: PgPool) {
        let (router, _) = signed_in(pool.clone()).await;
        let (store, vault) = store_and_vault(pool).await;
        let status = |method: &str, workspace: u64, cookie: &str| {
            let req = Request::builder()
                .method(method)
                .uri(format!("/api/w/{workspace}/repos/acme/app/pulls/7/queue"))
                .header("cookie", cookie)
                .header("origin", DASHBOARD)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"priority":true}"#))
                .unwrap();
            let router = router.clone();
            async move { send(&router, req).await.status() }
        };
        assert_eq!(
            status("PUT", 2, "mp_session=tok").await,
            StatusCode::NOT_FOUND
        );
        // Without the user's GitHub token, nothing can act as them: not the App in their stead.
        old_session(&*store, &vault, now() - 60, None).await;
        for method in ["PUT", "DELETE"] {
            assert_eq!(
                status(method, 1, "mp_session=old").await,
                StatusCode::UNAUTHORIZED
            );
        }
        store.delete_session(&auth::hash("old")).await.unwrap();
        old_session(&*store, &vault, now() - 60, Some(expired_token())).await;
        assert_eq!(
            status("PUT", 1, "mp_session=old").await,
            StatusCode::UNAUTHORIZED
        );
        // With a live token, the change goes on to GitHub: here, to the App there is none of yet.
        store.delete_session(&auth::hash("old")).await.unwrap();
        let live = UserToken {
            expires_at: Some(now() + 3600),
            ..expired_token()
        };
        old_session(&*store, &vault, now() - 60, Some(live)).await;
        for method in ["PUT", "DELETE"] {
            assert_eq!(
                status(method, 1, "mp_session=old").await,
                StatusCode::CONFLICT
            );
        }
    }

    #[sqlx::test(migrations = false)]
    async fn a_session_reads_the_api_as_a_bearer_token(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        let req = |auth: &str| {
            Request::get("/api/w/1/lanes")
                .header("authorization", auth)
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            send(&router, req("Bearer tok")).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            send(&router, req("Bearer nope")).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    /// Posts one JSON-RPC message to `/mcp`.
    async fn mcp(router: &Router, auth: Option<&str>, message: serde_json::Value) -> Response {
        let mut req = Request::post("/mcp").header("content-type", "application/json");
        if let Some(auth) = auth {
            req = req.header("authorization", auth);
        }
        send(router, req.body(Body::from(message.to_string())).unwrap()).await
    }

    async fn json_of(res: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        serde_json::from_slice(&bytes.unwrap()).unwrap()
    }

    async fn text_of(res: Response) -> String {
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        String::from_utf8(bytes.unwrap().to_vec()).unwrap()
    }

    /// A router, with the session "old" holding a live GitHub token: a bearer for `/mcp` that
    /// GitHub need not check.
    async fn mcp_router(pool: PgPool) -> Router {
        let (router, _) = signed_in(pool.clone()).await;
        let (store, vault) = store_and_vault(pool).await;
        let live = UserToken {
            expires_at: Some(now() + 3600),
            ..expired_token()
        };
        old_session(&*store, &vault, now() - 60, Some(live)).await;
        router
    }

    #[sqlx::test(migrations = false)]
    async fn mcp_takes_a_github_token_or_a_session_that_holds_one(pool: PgPool) {
        let router = mcp_router(pool.clone()).await;
        let (store, _) = store_and_vault(pool).await;
        let bare = Session {
            kind: SessionKind::User {
                login: "ada".into(),
                avatar_url: String::new(),
                installations: vec![1],
            },
            expires_at: now() + 600,
            checked_at: now(),
            github: None,
        };
        store
            .create_session(&auth::hash("bare"), &bare)
            .await
            .unwrap();
        let ping = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": "ping" });
        let res = mcp(&router, None, ping.clone()).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        // Where an MCP client finds the sign-in.
        assert_eq!(
            res.headers()["www-authenticate"],
            r#"Bearer resource_metadata="http://localhost:8080/.well-known/oauth-protected-resource/mcp""#
        );
        // The dashboard's cookie is not enough.
        let req = Request::post("/mcp")
            .header("content-type", "application/json")
            .header("cookie", "mp_session=old")
            .header("origin", DASHBOARD)
            .body(Body::from(ping.to_string()))
            .unwrap();
        assert_eq!(send(&router, req).await.status(), StatusCode::UNAUTHORIZED);
        // A session without a GitHub token cannot act: the client signs in again.
        let res = mcp(&router, Some("Bearer bare"), ping.clone()).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        let res = mcp(&router, Some("Bearer old"), ping).await;
        assert_eq!(json_of(res).await["result"], serde_json::json!({}));
    }

    #[sqlx::test(migrations = false)]
    async fn mcp_speaks_the_protocol(pool: PgPool) {
        let router = mcp_router(pool).await;
        let auth = Some("Bearer old");
        let init = |version: &str| {
            serde_json::json!({
                "jsonrpc": "2.0", "id": "a", "method": "initialize",
                "params": { "protocolVersion": version, "capabilities": {}, "clientInfo": { "name": "t", "version": "1" } },
            })
        };
        let res = json_of(mcp(&router, auth, init("2025-03-26")).await).await;
        assert_eq!(res["id"], "a");
        assert_eq!(res["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(res["result"]["serverInfo"]["name"], "mergeloop");
        // A version it does not know gets the newest it does.
        let res = json_of(mcp(&router, auth, init("1999-01-01")).await).await;
        assert_eq!(res["result"]["protocolVersion"], "2025-06-18");

        let initialized =
            serde_json::json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(
            mcp(&router, auth, initialized).await.status(),
            StatusCode::ACCEPTED
        );

        let list = serde_json::json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" });
        let res = json_of(mcp(&router, auth, list).await).await;
        let tools = res["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), routes::tools().count());
        let tool = |name: &str| tools.iter().find(|t| t["name"] == name).unwrap().clone();
        // The repo names the workspace.
        let queue = tool("queue_pull");
        assert_eq!(
            queue["inputSchema"]["required"],
            serde_json::json!(["repo", "number"])
        );
        assert_eq!(queue["annotations"]["readOnlyHint"], false);
        assert_eq!(
            tool("list_repos")["inputSchema"]["required"],
            serde_json::json!(["workspace"])
        );
        assert_eq!(
            tool("delete_api_key")["annotations"]["destructiveHint"],
            true
        );

        let unknown = serde_json::json!({ "jsonrpc": "2.0", "id": 3, "method": "resources/list" });
        let res = json_of(mcp(&router, auth, unknown).await).await;
        assert_eq!(res["error"]["code"], -32601);

        let req = Request::get("/mcp").body(Body::empty()).unwrap();
        assert_eq!(
            send(&router, req).await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }

    #[sqlx::test(migrations = false)]
    async fn an_mcp_tool_tells_the_agent_what_went_wrong(pool: PgPool) {
        let router = mcp_router(pool).await;
        let call = |name: &str, arguments: serde_json::Value| {
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            })
        };
        let text = |res: serde_json::Value| {
            assert_eq!(res["result"]["isError"], true);
            res["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        let auth = Some("Bearer old");
        let res = mcp(&router, auth, call("merge_now", serde_json::json!({}))).await;
        assert_eq!(text(json_of(res).await), "No tool merge_now.");
        let res = mcp(
            &router,
            auth,
            call("queue_pull", serde_json::json!({ "repo": "acme/app" })),
        )
        .await;
        assert!(text(json_of(res).await).starts_with("Bad arguments: missing field `number`"));
        // A repo names the workspace: a call with neither says so.
        let res = mcp(&router, auth, call("list_queue", serde_json::json!({}))).await;
        let err = text(json_of(res).await);
        assert!(
            err.contains("`repo`") && err.contains("`workspace`"),
            "{err}"
        );
        let res = mcp(
            &router,
            auth,
            call("list_history", serde_json::json!({ "days": 7 })),
        )
        .await;
        let err = text(json_of(res).await);
        assert!(
            err.contains("`repo`") && err.contains("`workspace`"),
            "{err}"
        );
        let args = serde_json::json!({ "repo": "acme", "number": 7 });
        let res = mcp(&router, auth, call("queue_pull", args)).await;
        assert_eq!(text(json_of(res).await), "`repo` must be owner/name.");
        // Before it asks GitHub anything.
        let args = serde_json::json!({ "repo": "acme/app", "number": 7 });
        let res = mcp(&router, auth, call("pull_status", args)).await;
        assert_eq!(text(json_of(res).await), "No GitHub App yet.");
    }

    /// No tool's route answers anyone it does not know: the session status and the changelog
    /// alone are public.
    #[sqlx::test(migrations = false)]
    async fn every_tool_route_needs_a_caller(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        for (route, tool) in routes::tools() {
            if ["/api/session", "/api/changelog"].contains(&route.path) {
                continue;
            }
            let path = route
                .path
                .replace("{id}", "1")
                .replace("{owner}/{name}", "acme/app")
                .replace("{number}", "7")
                .replace("{provider}", "anthropic")
                .replace("{login}", "ada");
            for auth in [
                None,
                Some(("authorization", "Bearer nope")),
                Some(("cookie", "mp_session=nope")),
            ] {
                let mut req = Request::builder()
                    .method(route.method.clone())
                    .uri(&path)
                    .header("origin", DASHBOARD)
                    .header("content-type", "application/json");
                if let Some((name, value)) = auth {
                    req = req.header(name, value);
                }
                let res = send(&router, req.body(Body::from("{}")).unwrap()).await;
                assert_eq!(
                    res.status(),
                    StatusCode::UNAUTHORIZED,
                    "{} with {auth:?}",
                    tool.name
                );
            }
        }
    }

    /// A tool is its route, called as the agent.
    #[sqlx::test(migrations = false)]
    async fn an_mcp_tool_calls_its_route(pool: PgPool) {
        let router = mcp_router(pool).await;
        let call = |name: &str, arguments: serde_json::Value| {
            serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": name, "arguments": arguments },
            })
        };
        let result = |res: serde_json::Value| {
            let text = res["result"]["content"][0]["text"].as_str().unwrap();
            (res["result"]["isError"].as_bool().unwrap(), text.to_owned())
        };
        let auth = Some("Bearer old");
        let res = mcp(&router, auth, call("get_session", serde_json::json!({}))).await;
        let (error, text) = result(json_of(res).await);
        assert!(!error);
        let session: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(session["user"]["login"], "ada");
        let res = mcp(
            &router,
            auth,
            call("list_queue", serde_json::json!({ "workspace": 1 })),
        )
        .await;
        assert_eq!(result(json_of(res).await), (false, "[]".into()));
        // The route checks who may: not the tool.
        let res = mcp(
            &router,
            auth,
            call("list_repos", serde_json::json!({ "workspace": 2 })),
        )
        .await;
        assert_eq!(
            result(json_of(res).await),
            (true, "no such workspace".into())
        );
        let args = serde_json::json!({ "workspace": 1, "days": 400 });
        let res = mcp(&router, auth, call("list_history", args)).await;
        assert_eq!(
            result(json_of(res).await),
            (true, "days must be from 1 to 365".into())
        );
    }

    #[sqlx::test(migrations = false)]
    async fn an_mcp_client_finds_how_to_sign_in(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        let get = |path: &str| {
            let req = Request::get(path).body(Body::empty()).unwrap();
            let router = router.clone();
            async move { json_of(send(&router, req).await).await }
        };
        let resource = get("/.well-known/oauth-protected-resource/mcp").await;
        assert_eq!(resource["resource"], "http://localhost:8080/mcp");
        assert_eq!(
            resource["authorization_servers"],
            serde_json::json!(["http://localhost:8080"])
        );
        let server = get("/.well-known/oauth-authorization-server").await;
        assert_eq!(server["issuer"], "http://localhost:8080");
        assert_eq!(
            server["authorization_endpoint"],
            "http://localhost:8080/oauth/authorize"
        );
        assert_eq!(
            server["code_challenge_methods_supported"],
            serde_json::json!(["S256"])
        );

        let register = |uris: serde_json::Value| {
            let body = serde_json::json!({ "client_name": "Claude Code", "redirect_uris": uris });
            let req = Request::post("/oauth/register")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let router = router.clone();
            async move { send(&router, req).await }
        };
        let res = register(serde_json::json!(["http://localhost:9999/callback"])).await;
        assert_eq!(res.status(), StatusCode::CREATED);
        assert!(json_of(res).await["client_id"].is_string());
        // A site, over https: the consent page names it before any code goes there.
        let res = register(serde_json::json!([
            "https://api.nebula.gg/mcp-servers/oauth/callback"
        ]))
        .await;
        assert_eq!(res.status(), StatusCode::CREATED);
        // Plain http off this machine, where anyone on the way could read the code.
        let res = register(serde_json::json!(["http://evil.example/callback"])).await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
        assert_eq!(json_of(res).await["error"], "invalid_redirect_uri");
    }

    #[sqlx::test(migrations = false)]
    async fn an_mcp_sign_in_returns_to_the_client(pool: PgPool) {
        let (router, _) = with_app(pool, Some(app(None)), Arc::default()).await;
        let challenge = Pkce::new().challenge;
        let authorize = |query: String| {
            let req = Request::get(format!("/oauth/authorize?{query}"))
                .body(Body::empty())
                .unwrap();
            let router = router.clone();
            async move { send(&router, req).await }
        };
        let redirect_uri = "http%3A%2F%2F127.0.0.1%3A9999%2Fcallback";
        let res = authorize(format!(
            "response_type=code&client_id=c&redirect_uri={redirect_uri}&state=s%20t&code_challenge={challenge}&code_challenge_method=S256"
        ))
        .await;
        let (to_github, cookies) = redirect(&res);
        assert!(to_github.starts_with("https://github.com/"), "{to_github}");
        let state = query_param(&to_github, "state");
        assert!(
            cookies
                .iter()
                .any(|c| c.starts_with("mp_mcp=") && c.len() > 7)
        );

        // Up to GitHub's exchange of the code, which fails here: the error goes to the client.
        let callback = Request::get(format!("/auth/callback?code=c&state={state}"))
            .header("cookie", cookies.join("; "))
            .body(Body::empty())
            .unwrap();
        let (back, cookies) = redirect(&send(&router, callback).await);
        assert!(
            back.starts_with(
                "http://127.0.0.1:9999/callback?error=access_denied&error_description="
            ),
            "{back}"
        );
        assert!(back.ends_with("&state=s%20t"), "{back}");
        assert!(cookies.contains(&"mp_mcp=".to_owned()), "{cookies:?}");

        // A cookie planted to send the code over plain http is not followed.
        use base64::Engine;
        let planted = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            serde_json::json!({ "redirect_uri": "http://evil.example/cb", "state": null, "challenge": challenge })
                .to_string(),
        );
        let res = authorize(format!(
            "response_type=code&client_id=c&redirect_uri={redirect_uri}&code_challenge={challenge}&code_challenge_method=S256"
        ))
        .await;
        let (to_github, cookies) = redirect(&res);
        let oauth = cookies.iter().find(|c| c.starts_with("mp_oauth=")).unwrap();
        let callback = Request::get(format!(
            "/auth/callback?code=c&state={}",
            query_param(&to_github, "state")
        ))
        .header("cookie", format!("{oauth}; mp_mcp={planted}"))
        .body(Body::empty())
        .unwrap();
        let (back, _) = redirect(&send(&router, callback).await);
        assert!(back.starts_with("/?error="), "{back}");

        // Without PKCE, back to the client before GitHub.
        let res = authorize(format!(
            "response_type=code&client_id=c&redirect_uri={redirect_uri}&state=x"
        ))
        .await;
        let (back, _) = redirect(&res);
        assert!(
            back.starts_with("http://127.0.0.1:9999/callback?error=invalid_request"),
            "{back}"
        );
        assert!(back.ends_with("&state=x"), "{back}");
        // Without a loopback or https redirect, nowhere.
        let res = authorize(format!(
            "response_type=code&client_id=c&redirect_uri=http%3A%2F%2Fevil.example%2Fcb&code_challenge={challenge}&code_challenge_method=S256"
        ))
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    #[sqlx::test(migrations = false)]
    async fn an_mcp_client_trades_its_code_for_a_session(pool: PgPool) {
        let (router, _) = signed_in(pool.clone()).await;
        let (store, vault) = store_and_vault(pool).await;
        let pkce = Pkce::new();
        let code = LoginCode {
            token_hash: auth::hash("tok"),
            challenge: pkce.challenge.clone(),
            token: vault
                .seal(&format!("login-code/{}", auth::hash("c")), "tok")
                .unwrap(),
            expires_at: now() + 60,
        };
        store
            .create_login_code(&auth::hash("c"), &code)
            .await
            .unwrap();
        let trade = |form: String| {
            let req = Request::post("/oauth/token")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from(form))
                .unwrap();
            let router = router.clone();
            async move { send(&router, req).await }
        };
        let form = format!(
            "grant_type=authorization_code&code=c&code_verifier={}&client_id=x&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcallback",
            pkce.verifier
        );
        let res = trade(form.clone()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["cache-control"], "no-store");
        let body = json_of(res).await;
        assert_eq!(body["access_token"], "tok");
        assert_eq!(body["token_type"], "Bearer");
        // Once only.
        let res = trade(form).await;
        assert_eq!(json_of(res).await["error"], "invalid_grant");
        let res = trade("grant_type=refresh_token&refresh_token=r".into()).await;
        assert_eq!(json_of(res).await["error"], "unsupported_grant_type");

        // Without the verifier, the code fails, and the session it carried goes with it.
        let stolen = LoginCode {
            token: vault
                .seal(&format!("login-code/{}", auth::hash("d")), "tok")
                .unwrap(),
            ..code
        };
        store
            .create_login_code(&auth::hash("d"), &stolen)
            .await
            .unwrap();
        let form = format!(
            "grant_type=authorization_code&code=d&code_verifier={}&client_id=x&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcallback",
            Pkce::new().verifier
        );
        assert_eq!(json_of(trade(form).await).await["error"], "invalid_grant");
        assert_eq!(store.session(&auth::hash("tok")).await.unwrap(), None);
    }

    #[sqlx::test(migrations = false)]
    async fn creating_the_app_survives_a_restart(pool: PgPool) {
        let (before, _) = with_app(pool.clone(), None, Arc::default()).await;
        let store = PgStore::migrate(pool.clone()).await.unwrap();
        let expires_at = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600) as i64;
        let setup = Session {
            kind: SessionKind::Setup,
            expires_at,
            checked_at: 0,
            github: None,
        };
        store
            .create_session(&auth::hash("setup"), &setup)
            .await
            .unwrap();
        let start = Request::post("/api/setup/manifest")
            .header("cookie", "mp_session=setup")
            .header("origin", DASHBOARD)
            .header("content-type", "application/json")
            .body(Body::from(r#"{"owner":"acme","organization":true}"#))
            .unwrap();
        let res = send(&before, start).await;
        assert_eq!(res.status(), StatusCode::OK);
        let manifest = res
            .headers()
            .get_all("set-cookie")
            .iter()
            .map(|c| c.to_str().unwrap().split(';').next().unwrap().to_owned())
            .find(|c| c.starts_with("mp_manifest="))
            .unwrap();
        let state = manifest.strip_prefix("mp_manifest=").unwrap().to_owned();

        let after = restarted(pool, None).await;
        let callback = |cookie: Option<&str>| {
            let mut req = Request::get(format!("/setup/callback?code=c&state={state}"));
            if let Some(c) = cookie {
                req = req.header("cookie", c);
            }
            req.body(Body::empty()).unwrap()
        };
        // Past the checks, up to GitHub's conversion of the code, which fails here.
        let both = format!("mp_session=setup; {manifest}");
        let (back, _) = redirect(&send(&after, callback(Some(&both))).await);
        assert!(back.starts_with("/?error="), "{back}");
        assert!(
            !back.contains("expired") && !back.contains("setup%20token"),
            "{back}"
        );
        let (back, _) = redirect(&send(&after, callback(Some("mp_session=setup"))).await);
        assert!(back.contains("expired"), "{back}");
        // Anyone can set the cookie to match the state: without the setup session, refused.
        let forged = Request::get("/setup/callback?code=c&state=x")
            .header("cookie", "mp_manifest=x")
            .body(Body::empty())
            .unwrap();
        let (back, _) = redirect(&send(&after, forged).await);
        assert!(back.contains("setup%20token"), "{back}");
    }

    async fn get(router: &Router, path: &str, cookie: Option<&str>) -> StatusCode {
        let mut req = Request::get(path);
        if let Some(c) = cookie {
            req = req.header("cookie", c);
        }
        router
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    async fn body(router: &Router, path: &str, cookie: &str) -> String {
        let req = Request::get(path).header("cookie", cookie);
        let res = send(router, req.body(Body::empty()).unwrap()).await;
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await;
        String::from_utf8(bytes.unwrap().to_vec()).unwrap()
    }

    #[sqlx::test(migrations = false)]
    async fn a_user_reaches_only_the_repos_they_can_read(pool: PgPool) {
        use mergepatrol_core::{Entry, EntryState, Lane, PrSummary};
        use mergepatrol_store::LaneKey;
        let (router, cookie) = signed_in(pool.clone()).await;
        let (store, _) = store_and_vault(pool).await;
        // `o/r` the user reads; `o/secret`, in the same workspace, they do not.
        for (repo, number) in [("o/r", 1), ("o/secret", 2)] {
            let key = LaneKey {
                installation_id: 1,
                repo: RepoName::parse(repo).unwrap(),
                trunk: "main".into(),
            };
            let summary = PrSummary {
                title: format!("PR of {repo}"),
                ..PrSummary::default()
            };
            let lane = Lane {
                entries: vec![Entry {
                    number,
                    priority: false,
                    state: EntryState::Waiting,
                    summary: summary.clone(),
                    layers: Vec::new(),
                    heads: Vec::new(),
                    recheck: None,
                    labeled: Vec::new(),
                }],
                ..Lane::default()
            };
            store.save_lane(&key, &lane).await.unwrap();
            store.record(&key, number, "enqueued", "").await.unwrap();
            store
                .record_exit(&key, number + 10, "merged", "abc", None, &summary)
                .await
                .unwrap();
            store
                .start_review(1, &key.repo, number, "h", None, None)
                .await
                .unwrap();
        }
        let read = |path: &'static str| {
            let (router, cookie) = (router.clone(), cookie.clone());
            async move { json(&router, "GET", path, &cookie, None).await }
        };
        let repos_in = |list: &serde_json::Value, field: &str| -> Vec<String> {
            let list = list.as_array().unwrap().iter();
            list.filter_map(|v| v[field].as_str().map(str::to_owned))
                .collect()
        };

        let (status, lanes) = read("/api/w/1/lanes").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(repos_in(&lanes, "repo"), ["o/r"]);
        let (_, history) = read("/api/w/1/history?days=30").await;
        assert_eq!(repos_in(&history["exits"], "repo"), ["o/r"]);
        let (_, history) = read("/api/w/1/history?days=30&repo=o/secret").await;
        assert_eq!(history["exits"], serde_json::json!([]));
        let (_, stats) = read("/api/w/1/history/stats?days=30").await;
        assert_eq!(repos_in(&stats["current"], "repo"), ["o/r"]);
        let (status, review) = read("/api/w/1/history/review?days=30").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(review["prs"], 1, "o/secret's review is not counted");
        assert_eq!(review["rounds"]["not_passed"], 1);
        let (_, review) = read("/api/w/1/history/review?days=30&repo=o/secret").await;
        assert_eq!(review["prs"], 0);

        for (path, of_a) in [
            ("/api/w/1/lanes?repo=o/secret", "/api/w/1/lanes?repo=o/r"),
            ("/api/w/1/events?repo=o/secret", "/api/w/1/events?repo=o/r"),
            // GitHub's repo names ignore case.
            ("/api/w/1/events?repo=O/Secret", "/api/w/1/events?repo=O/R"),
        ] {
            assert_eq!(read(path).await.0, StatusCode::NOT_FOUND, "{path}");
            assert_eq!(read(of_a).await.0, StatusCode::OK, "{of_a}");
        }
        for path in [
            "/api/w/1/repos/o/secret/config",
            "/api/w/1/repos/o/secret/skill",
            "/api/w/1/repos/o/secret/pulls/2/status",
            "/api/w/1/repos/o/secret/pulls/2/agent-review",
        ] {
            assert_eq!(
                get(&router, path, Some(&cookie)).await,
                StatusCode::NOT_FOUND,
                "{path}"
            );
        }
        for path in [
            "/api/w/1/repos/o/secret/update",
            "/api/w/1/repos/o/secret/skill",
        ] {
            let req = Request::post(path)
                .header("cookie", &cookie)
                .header("origin", DASHBOARD);
            let res = send(&router, req.body(Body::empty()).unwrap()).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[sqlx::test(migrations = false)]
    async fn a_user_reaches_only_their_workspaces(pool: PgPool) {
        let (router, cookie) = signed_in(pool).await;
        assert_eq!(
            get(&router, "/api/w/1/lanes", Some(&cookie)).await,
            StatusCode::OK
        );
        assert_eq!(
            get(&router, "/api/w/1/settings", Some(&cookie)).await,
            StatusCode::OK
        );
        assert_eq!(
            get(&router, "/api/w/2/lanes", Some(&cookie)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/api/w/2/settings", Some(&cookie)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/api/w/2/events?repo=o/r", Some(&cookie)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/api/w/2/repos", Some(&cookie)).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            get(&router, "/api/w/2/repos/o/r/config", Some(&cookie)).await,
            StatusCode::NOT_FOUND
        );
    }

    /// A request with a JSON body, as the user: its status and its JSON.
    async fn json(
        router: &Router,
        method: &str,
        path: &str,
        cookie: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", cookie)
            .header("origin", DASHBOARD)
            .header("content-type", "application/json")
            .body(match body {
                Some(b) => Body::from(b.to_string()),
                None => Body::empty(),
            })
            .unwrap();
        let res = send(router, req).await;
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    #[sqlx::test(migrations = false)]
    async fn the_agents_review_shows_and_its_settings_save(pool: PgPool) {
        use mergepatrol_core::{Bar, Finding, Judged, Kind, Lean, ReviewStatus};
        use mergepatrol_store::{ReviewDone, ReviewStore};
        let store = PgStore::migrate(pool.clone()).await.unwrap();
        let github = fake::github(|call| match call.path {
            "/repos/o/r/git/ref/pull/7/head" => (
                200,
                serde_json::json!({"object":{"sha":"head"}}).to_string(),
            ),
            _ => (404, "{}".into()),
        })
        .await;
        let (router, cookie) = with_github(pool, github).await;
        let repo = RepoName::parse("o/r").unwrap();
        let path = "/api/w/1/repos/o/r/pulls/7/agent-review";

        let (status, body) = json(&router, "GET", path, &cookie, None).await;
        assert_eq!((status, body), (StatusCode::OK, serde_json::Value::Null));

        let r = store
            .start_review(1, &repo, 7, "head", None, None)
            .await
            .unwrap();
        let claim = store
            .claim_review(std::time::Duration::from_secs(60))
            .await
            .unwrap()
            .unwrap()
            .claim;
        let finding = |id: &str, confidence| Finding {
            id: id.into(),
            kind: Kind::Security,
            title: format!("about {id}"),
            file: Some("a.rs".into()),
            line: Some(3),
            confidence,
            lean: Lean::Fine,
            finding: String::new(),
            unsure: String::new(),
            checked: Vec::new(),
            would_clear: String::new(),
            suggestion: String::new(),
            evidence: None,
            needs_human: false,
            verified: None,
            settled: None,
            code: Vec::new(),
            related: Vec::new(),
            also_at: Vec::new(),
        };
        let done = ReviewDone {
            refused: false,
            ran_out: None,
            status: ReviewStatus::Asks,
            error: None,
            summary: "s".into(),
            findings: vec![
                Judged {
                    finding: finding("f1", 97),
                    asked: false,
                    sent_back: false,
                    withdrawn: false,
                    threaded: false,
                    bar: Bar::From(90),
                    outcome: None,
                },
                Judged {
                    finding: finding("f2", 52),
                    asked: true,
                    sent_back: false,
                    withdrawn: false,
                    threaded: false,
                    bar: Bar::From(90),
                    outcome: None,
                },
            ],
            asked: vec!["mona".into()],
        };
        store.finish_review(r.id, claim, &done).await.unwrap();
        let (status, body) = json(&router, "GET", path, &cookie, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "asks");
        // What it asks comes first.
        assert_eq!(body["findings"][0]["id"], "f2");
        assert_eq!(body["findings"][0]["bar"], 90);

        // What repos inherit: the instance's, then the workspace's.
        let path = "/api/w/1/settings/repo-defaults";
        let (status, d) = json(&router, "GET", path, &cookie, None).await;
        assert_eq!(status, StatusCode::OK);
        let mut defaults = d["defaults"].clone();
        defaults["batch_size"] = 0.into();
        let (status, _) = json(&router, "PUT", path, &cookie, Some(defaults.clone())).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        defaults["batch_size"] = 3.into();
        defaults["label"] = "queue".into();
        let (status, _) = json(&router, "PUT", path, &cookie, Some(defaults)).await;
        assert_eq!(status, StatusCode::OK);
        let (_, d) = json(&router, "GET", path, &cookie, None).await;
        assert_eq!(d["defaults"]["label"], "queue");
        assert_eq!(d["defaults"]["batch_size"], 3);

        // Settings: the defaults, then saved.
        let (status, s) = json(&router, "GET", "/api/w/1/settings/review", &cookie, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(s["enabled"], true, "on by default");
        assert!(
            s["bars"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!({ "kind": "migrations", "bar": "always_ask" }))
        );
        let security = &s["history"][0];
        assert_eq!(security["kind"], "security");
        assert_eq!(security["bands"][9]["findings"], 1);
        let set = serde_json::json!({ "enabled": true, "bars": [{ "kind": "other", "bar": 70 }] });
        let (status, s) = json(
            &router,
            "PUT",
            "/api/w/1/settings/review",
            &cookie,
            Some(set),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(s["enabled"], true);
        assert!(
            s["bars"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!({ "kind": "other", "bar": 70 }))
        );
        let bad = serde_json::json!({ "enabled": true, "bars": [{ "kind": "other", "bar": 20 }] });
        let (status, _) = json(
            &router,
            "PUT",
            "/api/w/1/settings/review",
            &cookie,
            Some(bad),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "under 50% is a guess"
        );
        let (status, _) = json(&router, "GET", "/api/w/2/settings/review", &cookie, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "another workspace's");
    }

    #[sqlx::test(migrations = false)]
    async fn a_repo_with_a_slash_in_its_owner_is_refused(pool: PgPool) {
        let state = signed_in_state(pool, web_config(None, Arc::default())).await;
        let admin = RepoName::parse("o/y").unwrap();
        state.seen.assume_admin("ghu_tok", &admin, true);
        let (router, cookie) = (serve(state), "mp_session=tok".to_owned());
        let put = |path: &str| {
            Request::put(path)
                .header("cookie", &cookie)
                .header("origin", DASHBOARD)
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap()
        };
        let status =
            |req: Request<Body>| async { router.clone().oneshot(req).await.unwrap().status() };
        assert_eq!(
            status(put("/api/w/1/repos/o%2Fx/y")).await,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status(put("/api/w/1/repos/o/y")).await,
            StatusCode::NO_CONTENT
        );
    }

    #[sqlx::test(migrations = false)]
    async fn a_post_no_route_takes_is_refused(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        for path in ["/webhooks", "/webhooks/", "/ada/queue"] {
            let res = send(&router, Request::post(path).body(Body::empty()).unwrap()).await;
            assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        }
    }

    #[sqlx::test(migrations = false)]
    async fn crawlers_see_the_servers_own_address(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        assert!(
            body(&router, "/robots.txt", "")
                .await
                .contains("Sitemap: http://localhost:8080/sitemap.xml")
        );
        assert!(
            body(&router, "/sitemap.xml", "")
                .await
                .contains("<loc>http://localhost:8080/</loc>")
        );
        assert!(
            body(&router, "/sitemap.xml", "")
                .await
                .contains("<loc>http://localhost:8080/changelog</loc>")
        );
        assert_eq!(get(&router, "/changelog", None).await, StatusCode::OK);
        assert!(
            body(&router, "/sitemap.xml", "")
                .await
                .contains("<loc>http://localhost:8080/compare/github-merge-queue</loc>")
        );
        assert!(
            body(&router, "/llms.txt", "")
                .await
                .contains("(http://localhost:8080/compare/github-merge-queue)")
        );
        assert_eq!(get(&router, "/compare", None).await, StatusCode::OK);
        assert_eq!(
            get(&router, "/api/w/1/billing", None).await,
            StatusCode::NOT_FOUND
        );
        if !body(&router, "/api/w/pull/1", "")
            .await
            .contains("not built")
        {
            assert_eq!(get(&router, "/api/w/pull/1", None).await, StatusCode::OK);
        }
        // A workspace named `compare` or `docs` keeps its dashboard: only pages that exist are
        // taken. The path is still a 404, so a crawler does not index a dead link as a page.
        for path in ["/compare/queue", "/docs/queue"] {
            assert_eq!(
                get(&router, path, None).await,
                StatusCode::NOT_FOUND,
                "{path}"
            );
            let app = body(&router, path, "").await;
            assert!(
                app.contains("id=\"root\"") || app.contains("not built"),
                "{path}: {app}"
            );
        }
        assert_eq!(
            get(&router, "/docs/configuration", None).await,
            StatusCode::OK
        );
        assert!(
            body(&router, "/llms.txt", "")
                .await
                .contains("(http://localhost:8080/docs/configuration)")
        );
        assert_eq!(get(&router, "/og.png", None).await, StatusCode::NOT_FOUND);
        let page = body(&router, "/ada/queue", "").await;
        // CI builds ui/ before the tests. Without the build there is no page to fill in.
        if !page.contains("not built") {
            assert!(page.contains(r#"<link rel="canonical" href="http://localhost:8080/""#));
            assert!(!page.contains("__PUBLIC_URL__"));
            // A link preview fetches og:image by its absolute URL; a 404 there is a blank card.
            let card = "/og/mergeloop-og-1200x630.png";
            assert!(page.contains(&format!(r#"content="http://localhost:8080{card}""#)));
            assert_eq!(get(&router, card, None).await, StatusCode::OK);
            // An entry's picture sits under its page's path, and is the dashboard's asset.
            let shot = "/changelog/you-tab/needs-you.png";
            assert_eq!(get(&router, shot, None).await, StatusCode::OK);
        }
    }

    #[sqlx::test(migrations = false)]
    async fn signed_out_gets_nothing(pool: PgPool) {
        let (router, _) = signed_in(pool).await;
        assert_eq!(
            get(&router, "/api/w/1/lanes", None).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get(&router, "/api/w/1/lanes", Some("mp_session=forged")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(get(&router, "/api/session", None).await, StatusCode::OK);
        // Public, as /changelog is.
        assert_eq!(get(&router, "/api/changelog", None).await, StatusCode::OK);
    }

    fn app(webhook_secret: Option<&str>) -> AppCredentials {
        AppCredentials {
            id: 1,
            slug: "mp".into(),
            client_id: "c".into(),
            client_secret: "s".into(),
            webhook_secret: webhook_secret.map(str::to_owned),
            pem: String::new(),
            owner: "o".into(),
            html_url: "https://github.com/apps/mp".into(),
        }
    }

    async fn deliver(router: &Router, body: &str, signature: &str) -> StatusCode {
        let req = Request::post("/webhooks/github")
            .header("x-github-event", "pull_request")
            .header("x-hub-signature-256", signature)
            .body(Body::from(body.to_owned()))
            .unwrap();
        router.clone().oneshot(req).await.unwrap().status()
    }

    const DELIVERY: &str =
        r#"{"action":"labeled","installation":{"id":7},"repository":{"full_name":"o/r"}}"#;

    #[sqlx::test(migrations = false)]
    async fn a_signed_webhook_wakes_its_repo(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), woken.clone()).await;
        let signature = webhook::sign("hush", DELIVERY.as_bytes());
        assert_eq!(
            deliver(&router, DELIVERY, &signature).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(*woken.0.lock(), [(7, "o/r".to_owned())]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_big_delivery_still_wakes_its_repo(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), woken.clone()).await;
        // A push with many commits: over axum's default 2 MB.
        let filler = "x".repeat(3 * 1024 * 1024);
        let body = format!(
            r#"{{"action":"labeled","installation":{{"id":7}},"repository":{{"full_name":"o/r"}},"filler":"{filler}"}}"#
        );
        let signature = webhook::sign("hush", body.as_bytes());
        assert_eq!(
            deliver(&router, &body, &signature).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(*woken.0.lock(), [(7, "o/r".to_owned())]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_delivery_whose_write_fails_still_wakes_its_repo(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool.clone(), Some(app(Some("hush"))), woken.clone()).await;
        // The write fails, as when the database is away.
        sqlx::query("DROP TABLE label_heads")
            .execute(&pool)
            .await
            .unwrap();
        let body = r#"{"action":"labeled","installation":{"id":7},"repository":{"full_name":"o/r"},"label":{"name":"mp"},"pull_request":{"number":1,"head":{"sha":"s1","repo":{"full_name":"fork/r"}}}}"#;
        let signature = webhook::sign("hush", body.as_bytes());
        assert_eq!(
            deliver(&router, body, &signature).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
        assert_eq!(*woken.0.lock(), [(7, "o/r".to_owned())]);
    }

    #[sqlx::test(migrations = false)]
    async fn labeling_a_fork_pr_keeps_its_head_then(pool: PgPool) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool.clone()).await.unwrap());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), Arc::default()).await;
        let labeled = |number: u32, head_repo: &str| {
            format!(
                r#"{{"action":"labeled","installation":{{"id":7}},"repository":{{"full_name":"o/r"}},"label":{{"name":"mp"}},"pull_request":{{"number":{number},"head":{{"sha":"s{number}","repo":{{"full_name":"{head_repo}"}}}}}}}}"#
            )
        };
        for body in [labeled(1, "fork/r"), labeled(2, "o/r")] {
            let signature = webhook::sign("hush", body.as_bytes());
            assert_eq!(
                deliver(&router, &body, &signature).await,
                StatusCode::NO_CONTENT
            );
        }
        let repo = mergepatrol_core::RepoName::parse("o/r").unwrap();
        let head = async |pr| store.label_head(7, &repo, pr, "mp").await.unwrap();
        assert_eq!(head(1).await.as_deref(), Some("s1"));
        // A PR from the repo itself needs no pin.
        assert_eq!(head(2).await, None);
    }

    #[sqlx::test(migrations = false)]
    async fn a_webhook_marks_what_it_changed_for_the_queue_to_read_again(pool: PgPool) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool.clone()).await.unwrap());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), Arc::default()).await;
        let repo = mergepatrol_core::RepoName::parse("o/r").unwrap();
        // The queue reads the repo.
        store.github_reads(7, &repo).await.unwrap();

        let edited = r#"{"action":"edited","installation":{"id":7},"repository":{"full_name":"o/r"},"pull_request":{"number":3,"head":{"sha":"s","repo":{"full_name":"o/r"}}}}"#;
        let signature = webhook::sign("hush", edited.as_bytes());
        deliver(&router, edited, &signature).await;
        deliver_push(&router, &push("refs/heads/topic", "")).await;
        let reads = store.github_reads(7, &repo).await.unwrap();
        assert_eq!(reads.changes, 0);
        assert_eq!(
            reads
                .prs
                .iter()
                .map(|p| (p.number, p.changes))
                .collect::<Vec<_>>(),
            [(3, 1)]
        );

        deliver_push(&router, &push("refs/heads/main", "")).await;
        assert_eq!(store.github_reads(7, &repo).await.unwrap().changes, 1);
    }

    #[sqlx::test(migrations = false)]
    async fn a_label_change_from_the_dashboard_marks_its_prs_for_the_queue(pool: PgPool) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool).await.unwrap());
        let woken = Woken::default();
        let repo = mergepatrol_core::RepoName::parse("o/r").unwrap();
        store.github_reads(7, &repo).await.unwrap();

        api::relabeled(&*store, &woken, 7, repo.clone(), &[3, 4]).await;
        let reads = store.github_reads(7, &repo).await.unwrap();
        assert_eq!(
            reads
                .prs
                .iter()
                .map(|p| (p.number, p.changes))
                .collect::<Vec<_>>(),
            [(3, 1), (4, 1)]
        );
        assert_eq!(*woken.0.lock(), [(7, "o/r".to_string())]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_webhook_marks_the_reads_it_changed(pool: PgPool) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool.clone()).await.unwrap());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), Arc::default()).await;
        let repo = mergepatrol_core::RepoName::parse("o/r").unwrap();
        let keys = ["checks:abc", "checks:def", "ref:topic", "stack:4", "pull:3"];
        for key in keys {
            store.github_value(7, &repo, key).await.unwrap();
        }
        let send = async |event: &str, body: &str| {
            let req = Request::post("/webhooks/github")
                .header("x-github-event", event)
                .header(
                    "x-hub-signature-256",
                    webhook::sign("hush", body.as_bytes()),
                )
                .body(Body::from(body.to_owned()))
                .unwrap();
            router.clone().oneshot(req).await.unwrap().status()
        };
        let base =
            r#""installation":{"id":7},"repository":{"full_name":"o/r","default_branch":"main"}"#;
        let check = format!(r#"{{"action":"completed",{base},"check_run":{{"head_sha":"abc"}}}}"#);
        assert_eq!(send("check_run", &check).await, StatusCode::NO_CONTENT);
        send(
            "push",
            &format!(r#"{{"ref":"refs/heads/topic",{base},"commits":[]}}"#),
        )
        .await;
        let pr = format!(
            r#"{{"action":"synchronize",{base},"pull_request":{{"number":3,"head":{{"sha":"s","repo":{{"full_name":"o/r"}}}}}}}}"#
        );
        send("pull_request", &pr).await;

        let mut changes = Vec::new();
        for key in keys {
            changes.push(store.github_value(7, &repo, key).await.unwrap().changes);
        }
        assert_eq!(changes, [1, 0, 1, 1, 1]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_push_to_a_pr_tells_the_queue_its_new_head(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), woken.clone()).await;
        let send = async |action: &str| {
            let body = format!(
                r#"{{"action":"{action}","installation":{{"id":7}},"repository":{{"full_name":"o/r"}},"pull_request":{{"number":3,"head":{{"sha":"new"}}}}}}"#
            );
            let req = Request::post("/webhooks/github")
                .header("x-github-event", "pull_request")
                .header(
                    "x-hub-signature-256",
                    webhook::sign("hush", body.as_bytes()),
                )
                .body(Body::from(body))
                .unwrap();
            router.clone().oneshot(req).await.unwrap().status()
        };
        assert_eq!(send("labeled").await, StatusCode::NO_CONTENT);
        assert_eq!(send("synchronize").await, StatusCode::NO_CONTENT);
        assert_eq!(*woken.1.lock(), [(7, 3, "new".to_owned())]);
    }

    async fn deliver_push(router: &Router, body: &str) -> StatusCode {
        let req = Request::post("/webhooks/github")
            .header("x-github-event", "push")
            .header(
                "x-hub-signature-256",
                webhook::sign("hush", body.as_bytes()),
            )
            .body(Body::from(body.to_owned()))
            .unwrap();
        router.clone().oneshot(req).await.unwrap().status()
    }

    fn push(r#ref: &str, commits: &str) -> String {
        format!(
            r#"{{"ref":"{}","installation":{{"id":7}},"repository":{{"full_name":"o/r","default_branch":"main"}},"commits":[{}]}}"#,
            r#ref, commits
        )
    }

    #[sqlx::test(migrations = false)]
    async fn a_push_of_the_config_file_turns_its_repo_on(pool: PgPool) {
        let store: Arc<dyn Store> = Arc::new(PgStore::migrate(pool.clone()).await.unwrap());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), Arc::default()).await;
        let on = async || -> Vec<bool> {
            store
                .repos()
                .await
                .unwrap()
                .iter()
                .map(|s| s.on())
                .collect()
        };
        let added = r#"{"added":[".mergeloop/mergeloop.yml"],"removed":[],"modified":[]}"#;
        let removed = r#"{"added":[],"removed":[".mergeloop/mergeloop.yml"],"modified":[]}"#;
        let other = r#"{"added":["a.txt"],"removed":[],"modified":[]}"#;

        // Another branch, or another file, changes nothing.
        deliver_push(&router, &push("refs/heads/topic", added)).await;
        deliver_push(&router, &push("refs/heads/main", other)).await;
        assert!(on().await.is_empty());

        deliver_push(
            &router,
            &push("refs/heads/main", &format!("{added},{other}")),
        )
        .await;
        assert_eq!(on().await, [true]);
        // The file moved from the old path to the new, in one commit or two.
        let legacy = r#"{"added":[],"removed":[".mergepatrol/mergepatrol.yml"],"modified":[]}"#;
        let moved = r#"{"added":[".mergeloop/mergeloop.yml"],"removed":[".mergepatrol/mergepatrol.yml"],"modified":[]}"#;
        deliver_push(&router, &push("refs/heads/main", moved)).await;
        assert_eq!(on().await, [true]);
        deliver_push(&router, &push("refs/heads/main", removed)).await;
        deliver_push(
            &router,
            &push("refs/heads/main", &format!("{added},{legacy}")),
        )
        .await;
        assert_eq!(on().await, [true]);
        // Removing one path says nothing of the other.
        deliver_push(&router, &push("refs/heads/main", legacy)).await;
        assert_eq!(on().await, [true]);
        deliver_push(
            &router,
            &push("refs/heads/main", &format!("{added},{removed}")),
        )
        .await;
        assert_eq!(on().await, [true]);
        // Removing both does.
        deliver_push(
            &router,
            &push("refs/heads/main", &format!("{removed},{legacy}")),
        )
        .await;
        assert_eq!(on().await, [false]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_badly_signed_webhook_wakes_nothing(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(Some("hush"))), woken.clone()).await;
        let forged = webhook::sign("guess", DELIVERY.as_bytes());
        assert_eq!(
            deliver(&router, DELIVERY, &forged).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            deliver(&router, DELIVERY, "").await,
            StatusCode::UNAUTHORIZED
        );
        assert!(woken.0.lock().is_empty());
    }

    #[sqlx::test(migrations = false)]
    async fn without_a_webhook_secret_webhooks_are_off(pool: PgPool) {
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(None)), woken.clone()).await;
        let signature = webhook::sign("", DELIVERY.as_bytes());
        assert_eq!(
            deliver(&router, DELIVERY, &signature).await,
            StatusCode::NOT_FOUND
        );
        assert!(woken.0.lock().is_empty());
    }

    #[sqlx::test(migrations = false)]
    async fn an_empty_webhook_secret_is_none(pool: PgPool) {
        // An HMAC under the empty key is one anybody can make.
        let woken = Arc::new(Woken::default());
        let (router, _) = with_app(pool, Some(app(Some(""))), woken.clone()).await;
        let signature = webhook::sign("", DELIVERY.as_bytes());
        assert_eq!(
            deliver(&router, DELIVERY, &signature).await,
            StatusCode::NOT_FOUND
        );
        assert!(woken.0.lock().is_empty());
    }

    #[sqlx::test(migrations = false)]
    async fn a_workspace_signs_in_to_chatgpt(pool: PgPool) {
        let issuer = mergepatrol_resolver::testing::issuer().await;
        let config = WebConfig {
            chatgpt: ChatGptAuth::new(&issuer.url),
            ..web_config(None, Arc::default())
        };
        let (router, cookie) = with_config(pool, config).await;
        let call = |method: &str, path: &str| {
            Request::builder()
                .method(method)
                .uri(format!("/api/w/1/settings/chatgpt{path}"))
                .header("cookie", &cookie)
                .header("origin", DASHBOARD)
                .body(Body::empty())
                .unwrap()
        };
        let settings = |res: Response| async move {
            assert_eq!(res.status(), StatusCode::OK);
            let body = axum::body::to_bytes(res.into_body(), usize::MAX)
                .await
                .unwrap();
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()["chatgpt"].clone()
        };

        let started = settings(send(&router, call("POST", "")).await).await;
        assert_eq!(started["sign_in"]["user_code"], "ABCD-1234");
        assert!(started["login"].is_null());
        // The user has yet to enter the code.
        let waiting = settings(send(&router, call("POST", "/poll")).await).await;
        assert_eq!(waiting["sign_in"]["user_code"], "ABCD-1234");

        let done = settings(send(&router, call("POST", "/poll")).await).await;
        assert!(done["sign_in"].is_null());
        assert_eq!(done["login"]["hint"], "me@example.com");
        let res = send(&router, call("POST", "/poll")).await;
        assert_eq!(res.status(), StatusCode::CONFLICT);

        let removed = settings(send(&router, call("DELETE", "")).await).await;
        assert!(removed["login"].is_null());
    }

    /// With another API in place of OpenAI's, such as LiteLLM, an OpenAI key is checked there:
    /// OpenAI does not know it.
    #[sqlx::test(migrations = false)]
    async fn an_openai_key_is_checked_with_the_api_that_serves_openais(pool: PgPool) {
        // Answers as LiteLLM does: 401 for a key it does not know.
        let upstream = Router::new().fallback(
            |uri: axum::http::Uri, headers: axum::http::HeaderMap| async move {
                let auth = headers["authorization"].to_str().unwrap();
                match (uri.path(), auth) {
                    ("/v1/models", "Bearer sk-litellm-1234") => StatusCode::OK,
                    ("/v1/models", _) => StatusCode::UNAUTHORIZED,
                    _ => StatusCode::NOT_FOUND,
                }
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(axum::serve(listener, upstream).into_future());
        let config = WebConfig {
            openai_upstream: Some(root.clone()),
            ..web_config(None, Arc::default())
        };
        let (router, cookie) = with_config(pool, config).await;
        let set = |key: &str| {
            Request::builder()
                .method("PUT")
                .uri("/api/w/1/settings/api-keys/openai")
                .header("cookie", &cookie)
                .header("origin", DASHBOARD)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::json!({ "value": key }).to_string()))
                .unwrap()
        };

        let res = send(&router, set("sk-litellm-typo")).await;
        assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&body);
        assert!(body.contains("the API that serves OpenAI's"), "{body}");
        assert!(!body.contains(&root), "{body}");

        let res = send(&router, set("sk-litellm-1234")).await;
        assert_eq!(res.status(), StatusCode::OK);
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let settings: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let openai = settings["api_keys"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["provider"]["id"] == "openai")
            .unwrap();
        assert_eq!(openai["key"]["hint"], "1234");
    }

    /// A router whose session "old" holds the GitHub token `ghu_x`, and GitHub as if it had
    /// said that token, and `ghp_y`, read `o/r` (installation 1) and `o/off` (no installation),
    /// and that `ghp_y`'s user administers `o/r`. `ghp_z` reads `o/r` too, without admin.
    async fn v1_router(pool: PgPool) -> (Router, Arc<dyn Store>) {
        let (state, store) = v1_state(pool).await;
        (serve(state), store)
    }

    /// The state `v1_router` serves.
    async fn v1_state(pool: PgPool) -> (AppState, Arc<dyn Store>) {
        let pg = Arc::new(PgStore::migrate(pool).await.unwrap());
        let store: Arc<dyn Store> = pg.clone();
        let vault = Vault::new(store.clone(), KEY).unwrap();
        let live = UserToken {
            expires_at: Some(now() + 3600),
            ..expired_token()
        };
        old_session(&*store, &vault, now() - 60, Some(live)).await;
        let config = web_config(Some(app(None)), Arc::default());
        let mut state = state(store.clone(), pg, Arc::new(vault), config);
        // `o/off` has no installation: the App asks, and GitHub says so.
        state.github = fake::github(|_| (404, "{}".into())).await;
        state.seen.assume_repos("ghu_x", 1, &READABLE);
        for token in ["ghu_x", "ghp_y"] {
            let r = |name: &str| RepoName::parse(name).unwrap();
            state.seen.assume(token, &r("o/r"), Some(1));
            state.seen.assume(token, &r("o/off"), None);
        }
        let r = RepoName::parse("o/r").unwrap();
        state.seen.assume_admin("ghp_y", &r, true);
        state.seen.assume("ghp_z", &r, Some(1));
        state.seen.assume_admin("ghp_z", &r, false);
        (state, store)
    }

    async fn v1_get(router: &Router, path: &str, headers: &[(&str, &str)]) -> Response {
        let mut req = Request::get(path);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        send(router, req.body(Body::empty()).unwrap()).await
    }

    const BEARER: (&str, &str) = ("authorization", "Bearer ghp_y");

    #[sqlx::test(migrations = false)]
    async fn the_lane_says_what_its_active_job_is_doing(pool: PgPool) {
        use mergepatrol_core::{Entry, EntryState, Lane, PendingMerge, PrSummary};
        use mergepatrol_store::LaneKey;
        let (router, store) = v1_router(pool).await;
        let key = LaneKey {
            installation_id: 1,
            repo: RepoName::parse("o/r").unwrap(),
            trunk: "main".into(),
        };
        let entry = |number, layers: Vec<u64>| Entry {
            number,
            priority: false,
            state: EntryState::Active,
            summary: PrSummary::default(),
            layers,
            heads: Vec::new(),
            recheck: None,
            labeled: Vec::new(),
        };
        let mut lane = Lane {
            entries: vec![entry(10, vec![2, 3])],
            ..Lane::default()
        };
        store.save_lane(&key, &lane).await.unwrap();
        let step = |router: Router| async move {
            let res = v1_get(&router, "/api/w/1/lanes?repo=o/r", &[BEARER]).await;
            assert_eq!(res.status(), StatusCode::OK);
            json_of(res).await[0]["entries"][0]["step"].clone()
        };

        // Before the job's first event.
        assert_eq!(step(router.clone()).await, serde_json::Value::Null);
        // A stack's events are its layers'.
        for (kind, shown) in [
            ("rebasing", "rebasing"),
            ("published", "checks"),
            ("fixing", "fixing"),
            ("rebase-skipped", "checks"),
        ] {
            for layer in [2, 3] {
                store.record(&key, layer, kind, "").await.unwrap();
            }
            assert_eq!(step(router.clone()).await, shown, "after {kind}");
        }
        lane.merging = Some(PendingMerge {
            number: 10,
            prs: vec![2, 3],
            top: 3,
            head: "h".into(),
        });
        store.save_lane(&key, &lane).await.unwrap();
        assert_eq!(step(router.clone()).await, "merging");
    }

    #[sqlx::test(migrations = false)]
    async fn v1_says_where_each_pr_is(pool: PgPool) {
        use mergepatrol_core::{Entry, EntryState, Hold, Lane, PrSummary};
        use mergepatrol_store::LaneKey;
        let (router, store) = v1_router(pool).await;
        let repo = RepoName::parse("o/r").unwrap();
        store.set_has_config(1, &repo, true).await.unwrap();
        let key = LaneKey {
            installation_id: 1,
            repo: repo.clone(),
            trunk: "main".into(),
        };
        let entry = |number, state, layers: Vec<u64>| Entry {
            number,
            priority: number == 5,
            state,
            summary: PrSummary::default(),
            layers,
            heads: Vec::new(),
            recheck: None,
            labeled: Vec::new(),
        };
        let held = Hold::Layer {
            number: 6,
            hold: Box::new(Hold::Draft),
        };
        let lane = Lane {
            entries: vec![
                entry(7, EntryState::Held(held), vec![6, 7]),
                entry(5, EntryState::Waiting, Vec::new()),
                entry(4, EntryState::Active, Vec::new()),
            ],
            batch_pr: Some(99),
            ..Lane::default()
        };
        store.save_lane(&key, &lane).await.unwrap();
        let summary = PrSummary::default();
        store
            .record_exit(&key, 8, "merged", "abc", None, &summary)
            .await
            .unwrap();
        store
            .record_exit(&key, 9, "ejected", "checks failed", None, &summary)
            .await
            .unwrap();
        // Ejected once, and queued again: the ejection is over.
        store
            .record_exit(&key, 5, "ejected", "old", None, &summary)
            .await
            .unwrap();

        let res = v1_get(&router, "/api/v1/repos/o/r/pulls/6", &[BEARER]).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()["x-ratelimit-limit"], "5000");
        assert_eq!(res.headers()["x-ratelimit-remaining"], "4999");
        let etag = res.headers()["etag"].to_str().unwrap().to_owned();
        assert_eq!(
            json_of(res).await,
            serde_json::json!({
                "repo": "o/r",
                "number": 6,
                "url": "http://localhost:8080/o/r/pull/6",
                "mergeloop": {
                    "state": "on",
                    "installed": true,
                    "has_config": true,
                    "override": null,
                    "config_error": null,
                    "hold": null,
                    "missing_key": null,
                },
                "queue": {
                    "trunk": "main",
                    "state": "held",
                    "hold": {
                        "reason": "draft",
                        "layer": 6,
                        "message": "#6 is not ready: the PR is a draft",
                    },
                    "priority": false,
                    "stage": null,
                    "position": 3,
                    "stack": { "id": 7, "layers": [6, 7] },
                    "batch_pr": null,
                },
                "merged": null,
                "ejected": null,
            })
        );
        // Unchanged: nothing to send again.
        let res = v1_get(
            &router,
            "/api/v1/repos/o/r/pulls/6",
            &[BEARER, ("if-none-match", &etag)],
        )
        .await;
        assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(res.headers()["etag"], etag.as_str());
        assert_eq!(res.headers()["x-ratelimit-remaining"], "4998");

        let res = v1_get(
            &router,
            "/api/v1/repos/o/r/pulls?numbers=4,5,8,9,10",
            &[BEARER],
        )
        .await;
        assert_eq!(res.status(), StatusCode::OK);
        let pulls = json_of(res).await["pulls"].clone();
        let at = |i: usize, field: &str| pulls[i][field].clone();
        assert_eq!(at(0, "number"), 4);
        assert_eq!(at(0, "queue")["state"], "running");
        assert_eq!(at(0, "queue")["position"], 1);
        assert_eq!(at(0, "queue")["batch_pr"], 99);
        assert_eq!(at(1, "queue")["state"], "waiting");
        assert_eq!(at(1, "queue")["priority"], true);
        assert_eq!(at(1, "ejected"), serde_json::Value::Null);
        assert_eq!(at(2, "queue"), serde_json::Value::Null);
        assert_eq!(at(2, "merged")["sha"], "abc");
        assert_eq!(at(3, "ejected")["reason"], "checks failed");
        assert_eq!(at(3, "merged"), serde_json::Value::Null);
        // Never queued.
        for field in ["queue", "merged", "ejected"] {
            assert_eq!(at(4, field), serde_json::Value::Null);
        }
    }

    #[sqlx::test(migrations = false)]
    async fn next_need_says_what_the_agent_does_and_waits_for_a_newer_one(pool: PgPool) {
        use mergepatrol_core::{Entry, EntryState, Hold, Lane, PrSummary};
        use mergepatrol_store::LaneKey;
        let (router, store) = v1_router(pool).await;
        let repo = RepoName::parse("o/r").unwrap();
        store.set_has_config(1, &repo, true).await.unwrap();
        let key = LaneKey {
            installation_id: 1,
            repo,
            trunk: "main".into(),
        };
        let lane = Lane {
            entries: vec![Entry {
                number: 6,
                priority: false,
                // Not the agent review's hold, which a review in the store would decide.
                state: EntryState::Held(Hold::ChangesRequested),
                summary: PrSummary::default(),
                layers: Vec::new(),
                heads: Vec::new(),
                recheck: None,
                labeled: Vec::new(),
            }],
            ..Lane::default()
        };
        store.save_lane(&key, &lane).await.unwrap();
        store
            .record(&key, 6, "held", "a reviewer requested changes")
            .await
            .unwrap();
        let next = |query: String| {
            let router = router.clone();
            async move {
                let path = format!("/api/w/1/repos/o/r/pulls/6/next{query}");
                let res = v1_get(&router, &path, &[BEARER]).await;
                assert_eq!(res.status(), StatusCode::OK);
                json_of(res).await
            }
        };

        let changes = next(String::new()).await;
        assert_eq!(changes["needs"], "changes");
        assert_eq!(changes["exit_code"], 0);
        assert_eq!(
            changes["status"]["queue"]["hold"]["reason"],
            "changes_requested"
        );
        let id = changes["id"].as_str().unwrap().to_owned();
        assert_eq!(changes["then"], format!("mergeloop o/r#6 --after {id}"));
        // Seen, and nothing newer: it waits.
        let seen = next(format!("?after={id}")).await;
        assert_eq!(
            (seen["needs"].clone(), seen["id"].clone()),
            ("wait".into(), id.clone().into())
        );

        // Ejected: the agent fixes it, and its next call queues it again.
        store.save_lane(&key, &Lane::default()).await.unwrap();
        store
            .record_exit(
                &key,
                6,
                "ejected",
                "checks failed",
                None,
                &PrSummary::default(),
            )
            .await
            .unwrap();
        let ejected = next(format!("?after={id}")).await;
        assert_eq!(ejected["needs"], "ejected");
        assert_eq!(ejected["exit_code"], 11);
        let again = next(format!("?after={}", ejected["id"].as_str().unwrap())).await;
        assert_eq!(again["needs"], "queue");
        // Queued, not yet in a lane: nothing newer.
        let queued = next(format!("?after={}", again["id"].as_str().unwrap())).await;
        assert_eq!(queued["needs"], "wait");
    }

    /// A GitHub on which the signed-in user reads `o/new`, whose App installation is there once
    /// `installed` is set; and how often the App asked whether it is, in any case.
    async fn installed_when(
        installed: Arc<std::sync::atomic::AtomicBool>,
    ) -> (GitHub, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        let asked = Arc::new(std::sync::atomic::AtomicUsize::default());
        let counted = asked.clone();
        let github = fake::github(move |call| match call.path.to_lowercase().as_str() {
            "/repos/o/new" => (200, "{}".into()),
            "/repos/o/new/installation" => {
                counted.fetch_add(1, Ordering::SeqCst);
                match installed.load(Ordering::SeqCst) {
                    true => (200, r#"{"id":1}"#.into()),
                    false => (404, "{}".into()),
                }
            }
            _ => (404, "{}".into()),
        })
        .await;
        (github, asked)
    }

    #[sqlx::test(migrations = false)]
    async fn a_repo_the_app_was_just_installed_on_is_not_refused_meanwhile(pool: PgPool) {
        use std::sync::atomic::Ordering;
        let installed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (github, _) = installed_when(installed.clone()).await;
        let (router, cookie) = with_github(pool, github).await;
        let installed_now = || async {
            let res = v1_get(
                &router,
                "/api/v1/repos/o/new/pulls/1",
                &[("cookie", &cookie)],
            )
            .await;
            assert_eq!(res.status(), StatusCode::OK);
            json_of(res).await["mergeloop"]["installed"].clone()
        };
        assert_eq!(installed_now().await, false);
        installed.store(true, Ordering::SeqCst);
        assert_eq!(installed_now().await, true);
    }

    #[sqlx::test(migrations = false)]
    async fn a_repo_named_in_another_case_is_asked_of_github_once(pool: PgPool) {
        use std::sync::atomic::Ordering;
        let installed = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (github, asked) = installed_when(installed).await;
        let (router, cookie) = with_github(pool, github).await;
        for path in ["/api/v1/repos/o/new/pulls/1", "/api/v1/repos/O/New/pulls/1"] {
            let res = v1_get(&router, path, &[("cookie", &cookie)]).await;
            assert_eq!(res.status(), StatusCode::OK);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[sqlx::test(migrations = false)]
    async fn v1_says_whether_a_repo_uses_mergeloop(pool: PgPool) {
        let (router, store) = v1_router(pool).await;
        let repo = RepoName::parse("o/r").unwrap();
        let status = |router: Router, path: &'static str| async move {
            let res = v1_get(&router, path, &[BEARER]).await;
            assert_eq!(res.status(), StatusCode::OK);
            json_of(res).await["mergeloop"].clone()
        };
        let off = status(router.clone(), "/api/v1/repos/o/off/pulls/1").await;
        assert_eq!(off["state"], "off");
        assert_eq!(off["installed"], false);
        // Installed, without a config file.
        let r = "/api/v1/repos/o/r/pulls/1";
        let no_file = status(router.clone(), r).await;
        assert_eq!(
            (&no_file["state"], &no_file["installed"]),
            (&"off".into(), &true.into())
        );
        store.set_repo_enabled(1, &repo, Some(true)).await.unwrap();
        let forced = status(router.clone(), r).await;
        assert_eq!(
            (&forced["state"], &forced["override"]),
            (&"on".into(), &"on".into())
        );
        store
            .set_config_error(1, &repo, Some("bad yaml"))
            .await
            .unwrap();
        let paused = status(router.clone(), r).await;
        assert_eq!(paused["state"], "paused");
        assert_eq!(paused["config_error"], "bad yaml");
        store.set_repo_enabled(1, &repo, Some(false)).await.unwrap();
        let turned_off = status(router.clone(), r).await;
        assert_eq!(
            (&turned_off["state"], &turned_off["override"]),
            (&"off".into(), &"off".into())
        );
    }

    #[sqlx::test(migrations = false)]
    async fn v1_names_missing_model_keys_before_a_pr_is_queued(pool: PgPool) {
        use mergepatrol_core::{Provider, SpendTask};
        use mergepatrol_store::{AgentTask, CHATGPT_LOGIN, api_key_secret};
        let (router, store) = v1_router(pool).await;
        let vault = Vault::new(store.clone(), KEY).unwrap();
        let repo = RepoName::parse("o/r").unwrap();
        let status = || async {
            let res = v1_get(&router, "/api/v1/repos/o/r/pulls/1", &[BEARER]).await;
            assert_eq!(res.status(), StatusCode::OK);
            json_of(res).await["mergeloop"].clone()
        };
        store.set_has_config(1, &repo, true).await.unwrap();
        // Before the queue first read the repo, nothing is known to hold it.
        let unread = status().await;
        assert_eq!(
            (&unread["hold"], &unread["missing_key"]),
            (&null(), &null())
        );

        let task = |task, provider| AgentTask { task, provider };
        let agent = [
            task(SpendTask::Rebase, Provider::Anthropic),
            task(SpendTask::Fix, Provider::Anthropic),
            task(SpendTask::Review, Provider::OpenAi),
        ];
        store.set_repo_read(1, &repo, &agent).await.unwrap();
        let configured = status().await;
        assert_eq!(configured.get("hold"), Some(&null()));
        assert_eq!(configured["state"], "on");
        assert_eq!(
            configured["missing_key"],
            serde_json::json!({
                "tasks": [
                    { "task": "rebase", "provider": "anthropic" },
                    { "task": "fix", "provider": "anthropic" },
                    { "task": "review", "provider": "openai" },
                ],
                "message": "the workspace has no Anthropic API key for the agent to resolve a rebase's conflicts or fix failed checks, and no OpenAI API key or ChatGPT login for the agent to review PRs: add one in the dashboard's settings, http://localhost:8080/o/settings",
                "settings_url": "http://localhost:8080/o/settings",
            })
        );

        // A key for Anthropic, and a ChatGPT plan for OpenAI's models.
        let scope = Scope::Installation(1);
        let anthropic = api_key_secret(Provider::Anthropic);
        vault.set(scope, anthropic, "sk-ant").await.unwrap();
        let review_only = status().await["missing_key"]["tasks"].clone();
        assert_eq!(
            review_only,
            serde_json::json!([{ "task": "review", "provider": "openai" }])
        );
        vault.set(scope, CHATGPT_LOGIN, "{}").await.unwrap();
        assert_eq!(status().await["missing_key"], null());

        store.set_repo_enabled(1, &repo, Some(false)).await.unwrap();
        assert_eq!(status().await["hold"], null());
    }

    fn null() -> serde_json::Value {
        serde_json::Value::Null
    }

    #[sqlx::test(migrations = false)]
    async fn v1_takes_a_github_token_or_a_session(pool: PgPool) {
        let (router, _) = v1_router(pool).await;
        let path = "/api/v1/repos/o/off/pulls/1";
        let res = v1_get(&router, path, &[]).await;
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
        // The session's own GitHub token reads it, by header or by the dashboard's cookie.
        let res = v1_get(&router, path, &[("authorization", "Bearer old")]).await;
        assert_eq!(res.status(), StatusCode::OK);
        let res = v1_get(&router, path, &[("cookie", "mp_session=old")]).await;
        assert_eq!(res.status(), StatusCode::OK);
        // Each credential has its own budget.
        assert_eq!(res.headers()["x-ratelimit-remaining"], "4998");
        let bad = "/api/v1/repos/o/off/pulls?numbers=1,x";
        assert_eq!(
            v1_get(&router, bad, &[BEARER]).await.status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[sqlx::test(migrations = false)]
    async fn an_admins_yes_lasts_from_when_github_said_it_not_from_its_last_use(pool: PgPool) {
        // A demoted admin loses admin once GitHub's yes is `SEEN_FOR` old, however often they
        // call meanwhile.
        let (state, _) = v1_state(pool).await;
        let seen = state.seen.clone();
        let router = serve(state);
        let repo = RepoName::parse("o/r").unwrap();
        let secs = std::time::Duration::from_secs;
        // `SEEN_FOR`, less a second.
        seen.age_admin("ghp_y", &repo, secs(299));
        let req = Request::put("/api/w/1/repos/o/r")
            .header("authorization", "Bearer ghp_y")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"enabled":true}"#))
            .unwrap();
        assert_eq!(send(&router, req).await.status(), StatusCode::NO_CONTENT);
        seen.age_admin("ghp_y", &repo, secs(2));
        assert_eq!(seen.admin("ghp_y", &repo), None);
    }

    #[sqlx::test(migrations = false)]
    async fn a_github_token_with_admin_turns_a_repo_on(pool: PgPool) {
        let (router, store) = v1_router(pool).await;
        let repo = RepoName::parse("o/r").unwrap();
        let set = |auth: &'static str, path: &'static str| {
            let router = router.clone();
            async move {
                let req = Request::put(path)
                    .header("authorization", auth)
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"enabled":true}"#))
                    .unwrap();
                send(&router, req).await
            }
        };
        let enabled = || async {
            store
                .repo_state(1, &repo)
                .await
                .unwrap()
                .and_then(|s| s.enabled)
        };

        // Reads the repo, but does not administer it.
        let res = set("Bearer ghp_z", "/api/w/1/repos/o/r").await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(text_of(res).await, "You need admin access to o/r for this.");
        assert_eq!(enabled().await, None);
        // Administers it, but names another workspace.
        let res = set("Bearer ghp_y", "/api/w/2/repos/o/r").await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);

        let res = set("Bearer ghp_y", "/api/w/1/repos/o/r").await;
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert_eq!(enabled().await, Some(true));

        // A call across the workspace still needs a sign-in, and says so.
        let res = v1_get(&router, "/api/w/1/repos", &[BEARER]).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        let error = text_of(res).await;
        assert!(error.contains("spans a workspace"), "{error}");
    }

    #[sqlx::test(migrations = false)]
    async fn the_repos_listed_are_those_a_faked_github_gives_the_installation(pool: PgPool) {
        let github = fake::github(|call| match (call.token, call.path) {
            (fake::INSTALLATION_TOKEN, "/installation/repositories?per_page=100&page=1") => (
                200,
                r#"{"repositories":[{"full_name":"o/r","private":false},{"full_name":"o/unread","private":true}]}"#.into(),
            ),
            _ => (404, "{}".into()),
        })
        .await;
        let (router, cookie) = with_github(pool, github).await;
        let req = Request::get("/api/w/1/repos").header("cookie", cookie);
        let res = send(&router, req.body(Body::empty()).unwrap()).await;
        assert_eq!(res.status(), StatusCode::OK);
        let repos = json_of(res).await;
        let names: Vec<&str> = repos
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["repo"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["o/r"]);
    }

    /// Open PRs show from when they open, queued or not, in the repos whose queue runs.
    #[sqlx::test(migrations = false)]
    async fn open_pulls_list_drafts_and_queued_prs_with_their_queue_state(pool: PgPool) {
        use mergepatrol_core::{Entry, EntryState, Lane, PrSummary};
        use mergepatrol_store::LaneKey;
        let node = |number: u64, draft: bool, author: &str| {
            serde_json::json!({
                "number": number, "state": "OPEN", "title": format!("PR {number}"), "body": "",
                "isDraft": draft, "isCrossRepository": false, "reviewDecision": null,
                "baseRefName": "main", "headRefName": format!("b{number}"), "headRefOid": "abc",
                "labels": { "nodes": [] }, "url": format!("https://github.com/o/r/pull/{number}"),
                "createdAt": "2026-11-01T00:00:00Z", "additions": 1, "deletions": 0,
                "changedFiles": 1,
                "author": { "__typename": "User", "login": author, "avatarUrl": "a" },
                "latestOpinionatedReviews": { "nodes": [] }, "reviewRequests": { "nodes": [] },
                "commits": { "nodes": [] },
            })
        };
        let asked = Arc::new(Mutex::new(Vec::new()));
        let heard = asked.clone();
        let github = fake::github(move |call| match (call.token, call.path) {
            ("ghu_tok", "/graphql") => {
                let vars: serde_json::Value = serde_json::from_str(call.body).unwrap();
                heard.lock().push(vars["variables"]["name"].to_string());
                let nodes = [node(7, true, "ada"), node(8, false, "bob")];
                let data = serde_json::json!({ "data": { "repository": {
                    "pullRequests": { "nodes": nodes } } } });
                (200, data.to_string())
            }
            _ => (404, "{}".into()),
        })
        .await;
        let (router, cookie) = with_github(pool.clone(), github).await;
        let (store, _) = store_and_vault(pool).await;
        let repo = RepoName::parse("o/r").unwrap();
        // `o/r` queues; `o/y` the user reads too, but its queue does not run.
        store.set_has_config(1, &repo, true).await.unwrap();
        let off = RepoName::parse("o/y").unwrap();
        store.set_has_config(1, &off, false).await.unwrap();
        let key = LaneKey {
            installation_id: 1,
            repo: repo.clone(),
            trunk: "main".into(),
        };
        let lane = Lane {
            entries: vec![Entry {
                number: 8,
                priority: false,
                state: EntryState::Waiting,
                summary: PrSummary::default(),
                layers: Vec::new(),
                heads: Vec::new(),
                labeled: Vec::new(),
                recheck: None,
            }],
            ..Lane::default()
        };
        store.save_lane(&key, &lane).await.unwrap();

        let (status, body) = json(&router, "GET", "/api/w/1/pulls", &cookie, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pulls = body.as_array().unwrap();
        assert_eq!(pulls.len(), 2, "{body}");
        assert_eq!(asked.lock().as_slice(), ["\"r\""]);
        let (draft, queued) = (&pulls[0], &pulls[1]);
        assert_eq!(
            (draft["number"].as_u64(), draft["draft"].as_bool()),
            (Some(7), Some(true))
        );
        assert!(draft["queue"].is_null(), "{draft}");
        assert_eq!(queued["number"], 8);
        assert_eq!(queued["queue"]["state"], "waiting", "{queued}");
        assert_eq!(queued["url"], "https://github.com/o/r/pull/8");

        let path = "/api/w/1/pulls?author=ADA";
        let (_, body) = json(&router, "GET", path, &cookie, None).await;
        let numbers: Vec<_> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|p| &p["number"])
            .collect();
        assert_eq!(numbers, [7]);
    }

    #[sqlx::test(migrations = false)]
    async fn a_token_is_checked_against_a_faked_github(pool: PgPool) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let heard = calls.clone();
        let github = fake::github(move |call| {
            heard.lock().push(format!("{} {}", call.token, call.path));
            let permissions = |admin: bool| {
                (
                    200,
                    format!(r#"{{"permissions":{{"push":true,"admin":{admin}}}}}"#),
                )
            };
            match (call.token, call.path) {
                (_, "/rate_limit") => (200, "{}".into()),
                ("ghp_admin", "/repos/o/r") => permissions(true),
                ("ghp_dev", "/repos/o/r") => permissions(false),
                (_, "/repos/o/r/installation") => (200, r#"{"id":1}"#.into()),
                _ => (404, "{}".into()),
            }
        })
        .await;
        let (router, _) = with_github(pool, github).await;
        let set = |token: &str| {
            let req = Request::put("/api/w/1/repos/o/r")
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(r#"{"enabled":true}"#))
                .unwrap();
            send(&router, req)
        };

        let res = set("ghp_dev").await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert_eq!(text_of(res).await, "You need admin access to o/r for this.");
        assert_eq!(set("ghp_admin").await.status(), StatusCode::NO_CONTENT);
        let calls = calls.lock();
        assert!(
            calls.contains(&"ghp_admin /repos/o/r".to_owned()),
            "{calls:?}"
        );
    }

    /// A GitHub where `o/r` has no config file and no skill, which opens the PRs MergeLoop
    /// proposes, and each caller's rights on `o/r`: Ada's session (`tok`) and `ghp_admin`
    /// administer it, `ghp_push` may push, and Bob's session (`reader`) and `ghp_read` only read
    /// it. Each request as `METHOD token path`, but the installation's token being minted.
    async fn rights_router(pool: PgPool, config: Option<&'static str>) -> (Router, Calls) {
        let calls: Calls = Arc::default();
        let heard = calls.clone();
        let github = fake::github(move |call| {
            heard
                .lock()
                .push(format!("{} {} {}", call.method, call.token, call.path));
            let rights = |push: bool, admin: bool| {
                let body = serde_json::json!({ "permissions": { "push": push, "admin": admin } });
                (200, body.to_string())
            };
            let head = serde_json::json!({ "name": "main", "target": { "oid": "trunk" } });
            match (call.method, call.token, call.path) {
                (_, _, "/rate_limit") => (200, "{}".into()),
                ("GET", "ghu_tok" | "ghp_admin", "/repos/o/r") => rights(true, true),
                ("GET", "ghp_push", "/repos/o/r") => rights(true, false),
                ("GET", "ghu_reader" | "ghp_read", "/repos/o/r") => rights(false, false),
                ("GET", _, "/repos/o/r/installation") => (200, r#"{"id":1}"#.into()),
                ("POST", fake::INSTALLATION_TOKEN, "/graphql") => {
                    let mut head = head.clone();
                    if call.body.contains("c0: file(") {
                        let text = config.map(|t| serde_json::json!({ "object": { "text": t } }));
                        head["target"]["c0"] = text.into();
                    }
                    let repo = serde_json::json!({
                        "defaultBranchRef": head, "pullRequests": { "nodes": [] },
                    });
                    (
                        200,
                        serde_json::json!({ "data": { "repository": repo } }).to_string(),
                    )
                }
                ("GET", fake::INSTALLATION_TOKEN, p) if p.starts_with("/repos/o/r/pulls?") => {
                    (200, "[]".into())
                }
                ("GET", fake::INSTALLATION_TOKEN, "/repos/o/r/git/commits/trunk") => {
                    (200, r#"{"tree":{"sha":"tree"}}"#.into())
                }
                ("POST", fake::INSTALLATION_TOKEN, p) if p.starts_with("/repos/o/r/git/") => {
                    (201, r#"{"sha":"new"}"#.into())
                }
                ("PATCH", fake::INSTALLATION_TOKEN, p) if p.starts_with("/repos/o/r/git/refs/") => {
                    (200, "{}".into())
                }
                ("POST", fake::INSTALLATION_TOKEN, "/repos/o/r/pulls") => (
                    201,
                    r#"{"number":9,"html_url":"https://github.com/o/r/pull/9"}"#.into(),
                ),
                _ => (404, "{}".into()),
            }
        })
        .await;
        let config = web_config(Some(app(None)), Arc::default());
        let mut state = signed_in_state(pool, config).await;
        state.github = github;
        sign_in(&state, "reader", "bob", "ghu_reader").await;
        (serve(state), calls)
    }

    type Calls = Arc<Mutex<Vec<String>>>;

    /// The calls that change something on GitHub: all but reads, and GraphQL's queries.
    fn writes(calls: &Calls) -> Vec<String> {
        calls
            .lock()
            .iter()
            .filter(|c| !c.starts_with("GET ") && !c.starts_with("POST t /graphql"))
            .cloned()
            .collect()
    }

    /// `method` on `path`, with `auth` as a cookie (`mp_session=…`) or a bearer token: its status
    /// and its text.
    async fn call_as(
        router: &Router,
        method: &str,
        path: &str,
        auth: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, String) {
        let header = match auth.strip_prefix("mp_session=") {
            Some(_) => ("cookie", auth.to_owned()),
            None => ("authorization", format!("Bearer {auth}")),
        };
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header.0, header.1)
            .header("origin", DASHBOARD)
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        let res = send(router, req).await;
        (res.status(), text_of(res).await)
    }

    const ADA: &str = "mp_session=tok";
    const BOB: &str = "mp_session=reader";

    /// The routes that have MergeLoop push a branch and open a PR in a repo.
    const PROPOSALS: [(&str, &str); 3] = [
        ("PUT", "/api/w/1/repos/o/r/config"),
        ("POST", "/api/w/1/repos/o/r/skill"),
        ("POST", "/api/w/1/repos/o/r/update"),
    ];

    #[sqlx::test(migrations = false)]
    async fn a_proposal_needs_push_access_and_one_without_writes_nothing(pool: PgPool) {
        let (store, _) = store_and_vault(pool.clone()).await;
        // A config file MergeLoop would write otherwise, so `update` has a PR to open.
        let (router, calls) = rights_router(pool, Some("batch_size: 8\n")).await;
        store
            .set_repo_enabled(1, &RepoName::parse("o/r").unwrap(), Some(true))
            .await
            .unwrap();
        let (status, config) =
            call_as(&router, "GET", "/api/w/1/repos/o/r/config", BOB, None).await;
        assert_eq!(status, StatusCode::OK, "{config}");
        let settings: serde_json::Value = serde_json::from_str(&config).unwrap();
        let body = |method: &str| (method == "PUT").then(|| settings["settings"].clone());

        // Bob reads the repo, so he reads what the routes would change, but may not push.
        let (status, _) = call_as(&router, "GET", "/api/w/1/repos/o/r/skill", BOB, None).await;
        assert_eq!(status, StatusCode::OK);
        for (method, path) in PROPOSALS {
            calls.lock().clear();
            let (status, text) = call_as(&router, method, path, BOB, body(method)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {text}");
            assert_eq!(text, "You need push access to o/r for this.");
            assert_eq!(
                *calls.lock(),
                ["GET ghu_reader /repos/o/r"],
                "{method} {path} asks GitHub, as Bob, and nothing more"
            );
        }

        // A GitHub token is refused, as for any call across a workspace, before GitHub hears
        // of it.
        for token in ["ghp_read", "ghp_push"] {
            for (method, path) in PROPOSALS {
                calls.lock().clear();
                let (status, text) = call_as(&router, method, path, token, body(method)).await;
                assert_eq!(
                    status,
                    StatusCode::FORBIDDEN,
                    "{token} {method} {path}: {text}"
                );
                assert!(text.contains("spans a workspace"), "{text}");
                assert_eq!(
                    writes(&calls),
                    Vec::<String>::new(),
                    "{token} {method} {path}"
                );
            }
        }

        // Ada may push: each route opens its PR.
        for (method, path) in PROPOSALS {
            calls.lock().clear();
            let (status, text) = call_as(&router, method, path, ADA, body(method)).await;
            assert_eq!(status, StatusCode::OK, "{method} {path}: {text}");
            assert!(
                writes(&calls).contains(&"POST t /repos/o/r/pulls".to_owned()),
                "{method} {path}: {text} {:?}",
                calls.lock()
            );
        }
    }

    #[sqlx::test(migrations = false)]
    async fn turning_a_repo_on_or_off_needs_admin_access_to_it(pool: PgPool) {
        let (store, _) = store_and_vault(pool.clone()).await;
        let (router, calls) = rights_router(pool, None).await;
        let repo = RepoName::parse("o/r").unwrap();
        let enabled = || async {
            store
                .repo_state(1, &repo)
                .await
                .unwrap()
                .and_then(|s| s.enabled)
        };
        let set = |auth: &'static str| {
            let body = serde_json::json!({ "enabled": true });
            call_as(&router, "PUT", "/api/w/1/repos/o/r", auth, Some(body))
        };

        for auth in [BOB, "ghp_read", "ghp_push"] {
            let (status, text) = set(auth).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{auth}: {text}");
            assert_eq!(text, "You need admin access to o/r for this.");
            assert_eq!(enabled().await, None, "{auth}");
        }
        assert!(
            calls
                .lock()
                .contains(&"GET ghu_reader /repos/o/r".to_owned())
        );

        for auth in [ADA, "ghp_admin"] {
            store.set_repo_enabled(1, &repo, None).await.unwrap();
            let (status, text) = set(auth).await;
            assert_eq!(status, StatusCode::NO_CONTENT, "{auth}: {text}");
            assert_eq!(enabled().await, Some(true), "{auth}");
        }
        assert!(calls.lock().contains(&"GET ghu_tok /repos/o/r".to_owned()));
    }

    #[sqlx::test(migrations = false)]
    async fn a_review_retry_that_cannot_help_or_whose_caller_names_no_user_says_why(pool: PgPool) {
        use mergepatrol_core::ReviewStatus;
        use mergepatrol_store::{ReviewDone, ReviewStore};
        let store = PgStore::migrate(pool.clone()).await.unwrap();
        let github = fake::github(|call| match (call.token, call.path) {
            (_, "/rate_limit") => (200, "{}".into()),
            (_, "/repos/o/r") => (200, r#"{"permissions":{"push":true}}"#.into()),
            (_, "/repos/o/r/installation") => (200, r#"{"id":1}"#.into()),
            // An App's installation token, as a workflow's `GITHUB_TOKEN` is, has no user.
            ("ghs_bot", "/user") => (403, "Resource not accessible by integration".into()),
            (_, "/graphql") => {
                let pr = serde_json::json!({
                    "number": 7, "state": "OPEN", "title": "t", "body": "", "isDraft": false,
                    "isCrossRepository": false, "reviewDecision": null, "baseRefName": "main",
                    "headRefName": "b", "headRefOid": "head", "stack": null,
                    "labels": { "nodes": [] }, "files": { "nodes": [] },
                    "url": "u", "createdAt": "c", "additions": 0, "deletions": 0,
                    "changedFiles": 345, "author": { "login": "ada", "avatarUrl": "" },
                    "reviewThreads": { "nodes": [], "pageInfo": { "hasNextPage": false } },
                    "latestOpinionatedReviews": { "nodes": [] },
                    "reviewRequests": { "nodes": [] }, "commits": { "nodes": [] },
                });
                let data = serde_json::json!({ "data": { "repository": { "pullRequest": pr } } });
                (200, data.to_string())
            }
            _ => (404, "{}".into()),
        })
        .await;
        let (router, cookie) = with_github(pool, github).await;
        let repo = RepoName::parse("o/r").unwrap();
        let fail = |number: u64, refused: bool, error: &'static str| {
            let store = &store;
            let repo = &repo;
            async move {
                let r = store
                    .start_review(1, repo, number, "head", None, None)
                    .await
                    .unwrap();
                let claim = store
                    .claim_review(std::time::Duration::from_secs(60))
                    .await
                    .unwrap()
                    .unwrap()
                    .claim;
                let done = ReviewDone {
                    refused,
                    ran_out: None,
                    status: ReviewStatus::Failed,
                    error: Some(error.into()),
                    summary: String::new(),
                    findings: Vec::new(),
                    asked: Vec::new(),
                };
                store.finish_review(r.id, claim, &done).await.unwrap();
            }
        };
        let retry = |number: u64, auth: (&'static str, String)| {
            let path = format!("/api/w/1/repos/o/r/pulls/{number}/agent-review/retry");
            let req = Request::post(path)
                .header(auth.0, auth.1)
                .header("origin", DASHBOARD)
                .body(Body::empty());
            send(&router, req.unwrap())
        };
        let bot = || ("authorization", "Bearer ghs_bot".to_owned());

        // Refused, the agent's answer is the same whoever asks.
        fail(
            7,
            true,
            "The PR changes 345 files, more than the agent reviews (150).",
        )
        .await;
        let res = retry(7, bot()).await;
        let status = res.status();
        let text = text_of(res).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{text}");
        assert!(
            text.contains("a retry gives the same answer: The PR changes 345 files"),
            "{text}"
        );

        // A retry that could help needs the author, whom an installation token cannot name.
        fail(8, false, "the agent crashed").await;
        let res = retry(8, bot()).await;
        assert_eq!(res.status(), StatusCode::FORBIDDEN);
        assert!(text_of(res).await.contains("names no GitHub user"));

        // Signed in, the author is who they signed in as.
        let res = retry(8, ("cookie", cookie.clone())).await;
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[sqlx::test(migrations = false)]
    async fn mcp_says_the_callers_github_rate_limit_is_used_up_and_when_to_ask_again(pool: PgPool) {
        let github = fake::github(|call| match call.path {
            "/rate_limit" => (200, "{}".into()),
            _ => (403, "You have exceeded a secondary rate limit.".into()),
        })
        .await;
        let (router, _) = with_github(pool, github).await;
        let call = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "pull_status", "arguments": { "repo": "o/r", "number": 5 } },
        });

        let res = json_of(mcp(&router, Some("Bearer ghp_dev"), call).await).await;

        let result = &res["result"];
        assert_eq!(result["isError"], true, "{res}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("rate limit is used up"), "{text}");
        assert!(text.contains("resets at"), "{text}");
        assert_eq!(result["_meta"]["status"], 503, "{res}");
        let secs = result["_meta"]["retry_after"].as_u64().unwrap();
        assert!((50..=60).contains(&secs), "{res}");
    }
}
