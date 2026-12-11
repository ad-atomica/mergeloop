//! A request a cookie authenticates, but for a read, must come from MergeLoop's own pages:
//! `SameSite=Lax` lets a sibling subdomain or another port of the site through.

use super::*;

/// `method path` with `headers`, and the status it gets.
async fn call(router: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> StatusCode {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let req = req
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    send(router, req).await.status()
}

/// Where a page that is not MergeLoop's posts from, as its browser says: another site, a sibling
/// subdomain, another port of the same host, a page whose origin is opaque, and a request that
/// says nothing of where it comes from.
const ELSEWHERE: [&[(&str, &str)]; 6] = [
    &[
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ],
    &[
        ("origin", "http://evil.localhost:8080"),
        ("sec-fetch-site", "same-site"),
    ],
    &[
        ("origin", "http://localhost:8081"),
        ("sec-fetch-site", "same-site"),
    ],
    &[("origin", "null")],
    &[("sec-fetch-site", "same-site")],
    &[],
];

#[sqlx::test(migrations = false)]
async fn a_request_by_cookie_from_elsewhere_is_refused_before_it_acts(pool: PgPool) {
    let (router, cookie) = signed_in(pool).await;
    for (method, path) in [
        ("POST", "/auth/logout"),
        ("PUT", "/api/w/1/settings/repo-defaults"),
        ("DELETE", "/api/w/1/settings/chatgpt"),
        ("POST", "/api/w/1/repos/o/r/update"),
        ("PUT", "/api/w/1/repos/o/r"),
        ("POST", "/oauth/consent"),
        ("POST", "/api/setup/manifest"),
    ] {
        for from in ELSEWHERE {
            let headers = [&[("cookie", cookie.as_str())], from].concat();
            let status = call(&router, method, path, &headers).await;
            assert_eq!(
                status,
                StatusCode::FORBIDDEN,
                "{method} {path} from {from:?}"
            );
        }
    }
    // The logouts did nothing: the session still reads.
    let read = call(&router, "GET", "/api/w/1/settings", &[("cookie", &cookie)]).await;
    assert_eq!(read, StatusCode::OK);
}

#[sqlx::test(migrations = false)]
async fn the_dashboards_own_requests_go_on(pool: PgPool) {
    let (router, cookie) = signed_in(pool).await;
    let cookie = ("cookie", cookie.as_str());
    let removed = [
        cookie,
        ("origin", DASHBOARD),
        ("sec-fetch-site", "same-origin"),
    ];
    let status = call(&router, "DELETE", "/api/w/1/settings/chatgpt", &removed).await;
    assert_eq!(status, StatusCode::OK);
    // A browser that sends `Origin` alone, as an older one does.
    let origin = [cookie, ("origin", DASHBOARD)];
    let status = call(&router, "DELETE", "/api/w/1/settings/chatgpt", &origin).await;
    assert_eq!(status, StatusCode::OK);
    // The dashboard in development, from Vite's port, which passes `/api` on.
    let vite = [
        cookie,
        ("origin", "http://localhost:5173"),
        ("sec-fetch-site", "same-origin"),
    ];
    let status = call(&router, "DELETE", "/api/w/1/settings/chatgpt", &vite).await;
    assert_eq!(status, StatusCode::OK);
    // A read, from anywhere: it changes nothing.
    let read = [cookie, ("origin", "https://evil.example")];
    assert_eq!(
        call(&router, "GET", "/api/w/1/settings", &read).await,
        StatusCode::OK
    );
    let logout = [cookie, ("origin", DASHBOARD)];
    let status = call(&router, "POST", "/auth/logout", &logout).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let read = call(&router, "GET", "/api/w/1/settings", &[cookie]).await;
    assert_eq!(read, StatusCode::UNAUTHORIZED);
}

#[sqlx::test(migrations = false)]
async fn a_bearer_is_no_browsers_and_goes_on_from_anywhere(pool: PgPool) {
    let (router, cookie) = signed_in(pool).await;
    // The session's own token, as an MCP client or the CLI sends it, beside a cookie a browser
    // would add.
    let bearer = [
        ("authorization", "Bearer tok"),
        ("cookie", cookie.as_str()),
        ("origin", "https://evil.example"),
    ];
    let status = call(&router, "DELETE", "/api/w/1/settings/chatgpt", &bearer).await;
    assert_eq!(status, StatusCode::OK);
    let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let req = Request::post("/mcp")
        .header("authorization", "Bearer tok")
        .header("cookie", &cookie)
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(ping))
        .unwrap();
    assert_eq!(send(&router, req).await.status(), StatusCode::OK);
}

#[sqlx::test(migrations = false)]
async fn what_github_and_mcp_clients_post_is_not_a_browsers(pool: PgPool) {
    let woken = Arc::new(Woken::default());
    let (router, cookie) = with_app(pool, Some(app(Some("hush"))), woken.clone()).await;
    let elsewhere = [
        ("cookie", cookie.as_str()),
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
    ];
    let signature = webhook::sign("hush", DELIVERY.as_bytes());
    let mut delivery = Request::post("/webhooks/github")
        .header("x-github-event", "pull_request")
        .header("x-hub-signature-256", signature);
    for (name, value) in elsewhere {
        delivery = delivery.header(name, value);
    }
    let delivery = delivery.body(Body::from(DELIVERY)).unwrap();
    assert_eq!(
        send(&router, delivery).await.status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(*woken.0.lock(), [(7, "o/r".to_owned())]);
    // An MCP client's registration and token exchange: each is refused, or not, for what it
    // sends, never for where it came from.
    let register = Request::post("/oauth/register")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"redirect_uris":["http://127.0.0.1:9/callback"],"client_name":"c"}"#,
        ));
    let mut register = register.unwrap();
    let token = Request::post("/oauth/token")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from(
            "grant_type=authorization_code&code=x&code_verifier=y",
        ));
    let mut token = token.unwrap();
    for req in [&mut register, &mut token] {
        for (name, value) in elsewhere {
            req.headers_mut().insert(name, value.parse().unwrap());
        }
    }
    assert_eq!(send(&router, register).await.status(), StatusCode::CREATED);
    assert_eq!(send(&router, token).await.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn the_public_urls_origin_is_written_as_a_browser_writes_it() {
    for (url, expected) in [
        ("http://localhost:8080", "http://localhost:8080"),
        ("https://MergeLoop.Example", "https://mergeloop.example"),
        // A browser leaves out the scheme's own port.
        ("https://mergeloop.example:443", "https://mergeloop.example"),
        ("http://mergeloop.example:80", "http://mergeloop.example"),
        (
            "https://mergeloop.example:8443/under/a/path",
            "https://mergeloop.example:8443",
        ),
    ] {
        assert_eq!(origin(url).as_deref(), Some(expected), "{url}");
    }
}
