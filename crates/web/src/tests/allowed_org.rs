//! `allowed_org`: a MergeLoop for one GitHub organization. GitHub (faked) says who is a member.

use super::*;

/// GitHub, where every sign-in and token is ana's. `member` is its answer to whether ana, or ada,
/// whose sessions are old, is in the organization `acme`.
async fn github(member: u16) -> GitHub {
    github_says(member, r#"{"state":"active","role":"member"}"#).await
}

async fn github_says(member: u16, body: &'static str) -> GitHub {
    fake::github(move |call| match (call.method, call.path) {
        ("POST", "/login/oauth/access_token") => {
            (200, r#"{"access_token":"ghu_ana","token_type":"bearer"}"#.into())
        }
        ("GET", "/rate_limit") => (200, "{}".into()),
        // A workflow's token is an App's: it names no user.
        ("GET", "/user") if call.token == "ghs_ci" => (
            403,
            r#"{"message":"Resource not accessible by integration"}"#.into(),
        ),
        ("GET", "/user") => (200, r#"{"login":"Ana","avatar_url":""}"#.into()),
        ("GET", "/user/installations?per_page=100&page=1") => (
            200,
            r#"{"installations":[{"id":1,"account":{"login":"acme","type":"Organization","avatar_url":""}}]}"#.into(),
        ),
        ("GET", "/orgs/acme/installation") => (200, r#"{"id":1}"#.into()),
        ("GET", "/orgs/acme/memberships/Ana" | "/orgs/acme/memberships/ada")
            if call.token == fake::INSTALLATION_TOKEN =>
        {
            (member, body.into())
        }
        // `ghp_admin` administers `o/r`.
        ("GET", "/repos/o/r") if call.token == "ghp_admin" => (
            200,
            r#"{"permissions":{"push":true,"admin":true}}"#.into(),
        ),
        // Any repo is there to read, as a public one is for a stranger.
        ("GET", "/repos/o/r") => (200, "{}".into()),
        ("GET", "/repos/o/r/installation") => (200, r#"{"id":1}"#.into()),
        _ => (404, "{}".into()),
    })
    .await
}

async fn for_org(org: &str, pool: PgPool, github: GitHub) -> Router {
    let config = WebConfig {
        allowed_org: Some(org.into()),
        ..web_config(Some(app(None)), Arc::default())
    };
    let mut state = signed_in_state(pool, config).await;
    state.github = github;
    serve(state)
}

/// Where a browser's sign-in ends, and the session it got.
async fn sign_in_at(router: &Router, start: &str) -> (String, Option<String>) {
    let req = Request::get(start).body(Body::empty()).unwrap();
    let (to_github, cookies) = redirect(&send(router, req).await);
    let callback = Request::get(format!(
        "/auth/callback?code=gh&state={}",
        query_param(&to_github, "state")
    ))
    .header("cookie", cookies.join("; "))
    .body(Body::empty())
    .unwrap();
    let (end, cookies) = redirect(&send(router, callback).await);
    let session = cookies.into_iter().find(|c| c.starts_with("mp_session="));
    (end, session)
}

fn mcp_start() -> String {
    format!(
        "/oauth/authorize?response_type=code&client_id=x&redirect_uri=http%3A%2F%2F127.0.0.1%3A9999%2Fcallback&code_challenge={}&code_challenge_method=S256",
        Pkce::new().challenge
    )
}

#[sqlx::test(migrations = false)]
async fn a_member_signs_in(pool: PgPool) {
    let router = for_org("acme", pool, github(200).await).await;
    let (end, session) = sign_in_at(&router, "/auth/login").await;
    assert_eq!(end, "/");
    let settings = get(&router, "/api/w/1/settings", session.as_deref()).await;
    assert_eq!(settings, StatusCode::OK);
    let (end, _) = sign_in_at(&router, &mcp_start()).await;
    assert!(end.starts_with("/oauth/consent?"), "{end}");
}

#[sqlx::test(migrations = false)]
async fn anyone_else_is_refused(pool: PgPool) {
    let router = for_org("acme", pool, github(404).await).await;
    let (end, session) = sign_in_at(&router, "/auth/login").await;
    assert!(end.starts_with("/?error=Only%20members"), "{end}");
    assert_eq!(session, None);
    let (end, session) = sign_in_at(&router, &mcp_start()).await;
    assert!(
        end.starts_with("http://127.0.0.1:9999/callback?error=access_denied"),
        "{end}"
    );
    assert_eq!(session, None);
}

#[sqlx::test(migrations = false)]
async fn someone_invited_is_not_a_member_yet(pool: PgPool) {
    let invited = github_says(200, r#"{"state":"pending","role":"member"}"#).await;
    let router = for_org("acme", pool, invited).await;
    assert_sign_in_fails(&router, "Only%20members").await;
}

#[sqlx::test(migrations = false)]
async fn a_billing_manager_is_not_a_member(pool: PgPool) {
    let billing = github_says(200, r#"{"state":"active","role":"billing_manager"}"#).await;
    let router = for_org("acme", pool, billing).await;
    assert_sign_in_fails(&router, "Only%20members").await;
}

/// A sign-in at `router` fails, and says `why`.
async fn assert_sign_in_fails(router: &Router, why: &str) {
    let (end, session) = sign_in_at(router, "/auth/login").await;
    assert!(end.starts_with("/?error=") && end.contains(why), "{end}");
    assert_eq!(session, None);
}

#[sqlx::test(migrations = false)]
async fn nobody_signs_in_to_an_app_that_may_not_read_members(pool: PgPool) {
    let router = for_org("acme", pool, github(403).await).await;
    assert_sign_in_fails(&router, "403").await;
}

#[sqlx::test(migrations = false)]
async fn nobody_signs_in_to_an_app_not_installed_on_the_org(pool: PgPool) {
    let router = for_org("elsewhere", pool, github(200).await).await;
    assert_sign_in_fails(&router, "not%20installed%20on%20elsewhere").await;
}

#[sqlx::test(migrations = false)]
async fn a_session_ends_when_its_user_leaves(pool: PgPool) {
    let router = for_org("acme", pool.clone(), github(404).await).await;
    let (store, vault) = store_and_vault(pool).await;
    let token = || UserToken {
        expires_at: None,
        ..expired_token()
    };
    // Not due a check, so not asked about yet.
    old_session(&*store, &vault, now() - 60, Some(token())).await;
    let settings = async || get(&router, "/api/w/1/settings", Some("mp_session=old")).await;
    assert_eq!(settings().await, StatusCode::OK);

    store.delete_session(&auth::hash("old")).await.unwrap();
    old_session(&*store, &vault, now() - 2 * 3600, Some(token())).await;
    assert_eq!(settings().await, StatusCode::UNAUTHORIZED);
    assert_eq!(store.session(&auth::hash("old")).await.unwrap(), None);
}

/// GitHub does not say who is a member: every request is refused, not only the first, and the
/// session goes on once GitHub does.
async fn assert_session_waits(org: &str, member: u16, pool: PgPool) {
    let router = for_org(org, pool.clone(), github(member).await).await;
    let (store, vault) = store_and_vault(pool).await;
    let token = UserToken {
        expires_at: None,
        ..expired_token()
    };
    old_session(&*store, &vault, now() - 2 * 3600, Some(token)).await;
    for _ in 0..2 {
        assert_eq!(
            get(&router, "/api/w/1/settings", Some("mp_session=old")).await,
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
    assert!(store.session(&auth::hash("old")).await.unwrap().is_some());
}

#[sqlx::test(migrations = false)]
async fn a_session_waits_for_an_app_that_may_not_read_members(pool: PgPool) {
    assert_session_waits("acme", 403, pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_session_waits_for_an_app_not_installed_on_the_org(pool: PgPool) {
    assert_session_waits("elsewhere", 200, pool).await;
}

#[sqlx::test(migrations = false)]
async fn a_members_session_goes_on(pool: PgPool) {
    let router = for_org("acme", pool.clone(), github(200).await).await;
    let (store, vault) = store_and_vault(pool).await;
    let token = UserToken {
        expires_at: None,
        ..expired_token()
    };
    old_session(&*store, &vault, now() - 2 * 3600, Some(token)).await;
    assert_eq!(
        get(&router, "/api/w/1/settings", Some("mp_session=old")).await,
        StatusCode::OK
    );
}

/// The status of a read of `o/r`'s events, and of an MCP call, with the GitHub token.
async fn with_token(router: &Router, token: &str) -> [StatusCode; 2] {
    let auth = format!("Bearer {token}");
    let api = Request::get("/api/w/1/events?repo=o/r")
        .header("authorization", &auth)
        .body(Body::empty())
        .unwrap();
    let mcp = Request::post("/mcp")
        .header("authorization", &auth)
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ))
        .unwrap();
    [
        send(router, api).await.status(),
        send(router, mcp).await.status(),
    ]
}

#[sqlx::test(migrations = false)]
async fn a_github_token_must_be_a_members(pool: PgPool) {
    let members = for_org("acme", pool, github(200).await).await;
    assert_eq!(with_token(&members, "ghp_ana").await, [StatusCode::OK; 2]);
    assert_eq!(
        with_token(&members, "ghs_ci").await,
        [StatusCode::FORBIDDEN; 2]
    );
}

#[sqlx::test(migrations = false)]
async fn a_strangers_github_token_is_refused(pool: PgPool) {
    let strangers = for_org("acme", pool, github(404).await).await;
    assert_eq!(
        with_token(&strangers, "ghp_ana").await,
        [StatusCode::FORBIDDEN; 2]
    );
}

/// Turns `o/r`'s queue on with `token`: the status and text, and whether the repo is on after.
async fn turn_on(pool: PgPool, router: &Router, token: &str) -> (StatusCode, String, Option<bool>) {
    let (store, _) = store_and_vault(pool).await;
    let body = serde_json::json!({ "enabled": true });
    let (status, text) = call_as(router, "PUT", "/api/w/1/repos/o/r", token, Some(body)).await;
    let repo = RepoName::parse("o/r").unwrap();
    let enabled = store
        .repo_state(1, &repo)
        .await
        .unwrap()
        .and_then(|s| s.enabled);
    (status, text, enabled)
}

#[sqlx::test(migrations = false)]
async fn a_stranger_who_administers_a_repo_may_not_turn_it_on(pool: PgPool) {
    let strangers = for_org("acme", pool.clone(), github(404).await).await;
    let (status, text, enabled) = turn_on(pool, &strangers, "ghp_admin").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert!(text.contains("Only members"), "{text}");
    assert_eq!(enabled, None);
}

#[sqlx::test(migrations = false)]
async fn a_member_turns_a_repo_on_only_with_admin_access_to_it(pool: PgPool) {
    let members = for_org("acme", pool.clone(), github(200).await).await;
    let (status, text, enabled) = turn_on(pool.clone(), &members, "ghp_ana").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    assert_eq!(text, "You need admin access to o/r for this.");
    assert_eq!(enabled, None);
    let (status, text, enabled) = turn_on(pool, &members, "ghp_admin").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{text}");
    assert_eq!(enabled, Some(true));
}

#[sqlx::test(migrations = false)]
async fn a_strangers_github_token_reads_a_public_repo_without_an_allowed_org(pool: PgPool) {
    let (router, _) = with_github(pool, github(404).await).await;
    assert_eq!(with_token(&router, "ghp_ana").await, [StatusCode::OK; 2]);
}
