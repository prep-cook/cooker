//! `/admin/v0/session` through the served router: the cookie, the lock-out, what a refused
//! request leaves alone, and that the old route is gone. A failed assertion prints no cookie
//! and no key.

use axum::http::HeaderMap;

use super::*;

const SESSION: &str = "/admin/v0/session";
const CREDENTIALS: &str = "/admin/v0/credentials";
const DASHBOARD: (&str, &str) = ("x-ck-dashboard", "1");

type Headers<'a> = &'a [(&'a str, &'a str)];

fn server() -> Served {
    served(KEY, "http://127.0.0.1:1/latest", true)
}

fn request(method: Method, path: &str, headers: Headers<'_>, body: &'static str) -> Request {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "localhost")
        .extension(ConnectInfo(SocketAddr::from((Ipv4Addr::LOCALHOST, 1))));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    request.body(Body::from(body)).unwrap()
}

/// The status, the headers and the first error of the answer.
async fn send(server: &Served, request: Request) -> (u16, HeaderMap, Value) {
    let response = server.app.clone().oneshot(request).await.unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    let body = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or_default();
    (status, headers, body["errors"][0].clone())
}

async fn status(server: &Served, method: Method, path: &str, headers: Headers<'_>) -> u16 {
    send(server, request(method, path, headers, "")).await.0
}

fn bearer(key: &str) -> String {
    format!("Bearer {key}")
}

fn cookie(headers: &HeaderMap) -> &str {
    headers[header::SET_COOKIE].to_str().unwrap()
}

/// Signs in and returns the `Cookie` value.
async fn sign_in(server: &Served) -> String {
    let (status, headers, error) = send(
        server,
        request(Method::POST, SESSION, &[("authorization", &bearer(KEY))], ""),
    )
    .await;
    assert_eq!(status, 204, "{error}");
    cookie(&headers).split(';').next().unwrap().to_owned()
}

/// RFC 6265, 5.1.4: whether a browser sends a cookie of `path` with a request for `target`.
fn sent_with(path: &str, target: &str) -> bool {
    target
        .strip_prefix(path)
        .is_some_and(|rest| rest.is_empty() || path.ends_with('/') || rest.starts_with('/'))
}

#[tokio::test]
async fn the_cookie_is_private_and_reaches_every_management_prefix() {
    let server = server();
    let key = bearer(KEY);
    let key = [("authorization", key.as_str())];
    for (body, prefix, path, age) in [
        ("", "", "/", 7),
        (r#"{"path":"/"}"#, "", "/", 7),
        (r#"{"remember":true,"path":"/router/"}"#, "/router", "/router/", 30),
    ] {
        let sign_in = || request(Method::POST, SESSION, &key, body);
        let (status, headers, error) = send(&server, sign_in()).await;
        assert_eq!(status, 204, "{error}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        let set = cookie(&headers);
        let (id, attributes) = set.split_once("; ").unwrap();
        assert!(id.strip_prefix("cooker_session=").unwrap().len() >= 43, "{body}");
        let age = age * 24 * 3600;
        assert_eq!(
            attributes,
            format!("Path={path}; Max-Age={age}; HttpOnly; SameSite=Strict")
        );
        for target in [SESSION, "/admin/v0/config/apply", CREDENTIALS] {
            assert!(sent_with(path, &format!("{prefix}{target}")), "{path} {target}");
        }

        // Over HTTPS both the sign-in and the sign-out say `Secure`; the path stays the session's.
        let mut https = sign_in();
        https.extensions_mut().insert(crate::net::tls::Tls);
        let (_, headers, _) = send(&server, https).await;
        assert!(cookie(&headers).ends_with("; HttpOnly; SameSite=Strict; Secure"));
        let id = cookie(&headers).split(';').next().unwrap().to_owned();
        let mut out = request(Method::DELETE, SESSION, &[("cookie", &id), DASHBOARD], "");
        out.extensions_mut().insert(crate::net::tls::Tls);
        let (status, headers, _) = send(&server, out).await;
        assert_eq!(status, 204);
        let cleared = format!("cooker_session=; Path={path}; Max-Age=0; HttpOnly; SameSite=Strict; Secure");
        assert!(cookie(&headers) == cleared, "{path}");
    }
    // `/router/` does not reach a neighbour on the same host.
    assert!(!sent_with("/router/", "/other/admin/v0/session"));
}

#[tokio::test]
async fn one_session_opens_every_prefix_until_it_is_signed_out_or_replaced() {
    let server = server();
    let first = sign_in(&server).await;
    let dashboard = [("cookie", first.as_str()), DASHBOARD];
    let paths = [CREDENTIALS, "/admin/v0/config/effective"];
    assert_eq!(status(&server, Method::GET, SESSION, &dashboard).await, 204);
    for path in paths {
        assert_eq!(status(&server, Method::GET, path, &dashboard).await, 200, "{path}");
    }
    // `GET` looks at the cookie alone: a key opens no session.
    let key = bearer(KEY);
    let keyed = [("authorization", key.as_str()), DASHBOARD];
    let (code, _, error) = send(&server, request(Method::GET, SESSION, &keyed, "")).await;
    assert_eq!((code, &error["code"]), (401, &json!("unauthorized")));
    assert_eq!(error["detail"], "invalid or expired session");

    // Signing in again from the same browser ends the session it held.
    let again = [("cookie", first.as_str()), ("authorization", key.as_str())];
    let (code, headers, _) = send(&server, request(Method::POST, SESSION, &again, "")).await;
    assert_eq!(code, 204);
    let second = cookie(&headers).split(';').next().unwrap().to_owned();
    assert!(first != second, "the same session again");
    assert_eq!(status(&server, Method::GET, SESSION, &dashboard).await, 401);

    let dashboard = [("cookie", second.as_str()), DASHBOARD];
    assert_eq!(status(&server, Method::GET, SESSION, &dashboard).await, 204);
    for _ in 0..2 {
        assert_eq!(status(&server, Method::DELETE, SESSION, &dashboard).await, 204);
    }
    assert_eq!(status(&server, Method::GET, SESSION, &dashboard).await, 401);
    for path in paths {
        assert_eq!(status(&server, Method::GET, path, &dashboard).await, 401, "{path}");
    }
}

#[tokio::test]
async fn a_refused_request_ends_and_opens_no_session() {
    let server = server();
    let key = bearer(KEY);
    let key = ("authorization", key.as_str());
    let live = sign_in(&server).await;
    let live = ("cookie", live.as_str());
    let cross = ("sec-fetch-site", "cross-site");
    let sibling = ("origin", "http://localhost:3000");
    let other = ("ck-api-version", "0.0");
    let oversized: &'static str = Box::leak(" ".repeat(4097).into_boxed_str());
    let cases: &[(Method, Headers, &'static str, u16, &str)] = &[
        (Method::DELETE, &[live], "", 403, "forbidden"),
        (Method::DELETE, &[live, DASHBOARD, cross], "", 403, "forbidden"),
        (Method::DELETE, &[live, DASHBOARD, sibling], "", 403, "forbidden"),
        (
            Method::DELETE,
            &[live, DASHBOARD, other],
            "",
            406,
            "api.version_mismatch",
        ),
        (Method::GET, &[live], "", 403, "forbidden"),
        (Method::GET, &[live, DASHBOARD, sibling], "", 403, "forbidden"),
        (Method::POST, &[live, key, cross], "", 403, "forbidden"),
        (Method::POST, &[live, key, sibling], "", 403, "forbidden"),
        (Method::POST, &[live, key, other], "", 406, "api.version_mismatch"),
        // The cookie is no credential for a sign-in.
        (Method::POST, &[live, DASHBOARD], "", 401, "unauthorized"),
        (Method::POST, &[live, key], "{", 400, "invalid_body"),
        (
            Method::POST,
            &[live, key],
            r#"{"path":"/a; Domain=evil.example"}"#,
            400,
            "invalid_body",
        ),
        (Method::POST, &[live, key], oversized, 400, "invalid_body"),
    ];
    for (method, headers, body, want, code) in cases {
        let (status, answered, error) = send(&server, request(method.clone(), SESSION, headers, body)).await;
        let sent: Vec<_> = headers.iter().map(|(name, _)| *name).collect();
        let name = format!("{method} {sent:?} {want} {error}");
        assert_eq!((status, &error["code"]), (*want, &json!(code)), "{name}");
        assert_eq!(
            error["request_id"],
            answered["x-request-id"].to_str().unwrap(),
            "{name}"
        );
        assert_eq!(answered[header::CACHE_CONTROL], "no-store", "{name}");
        assert!(!answered.contains_key(header::SET_COOKIE), "{name}");
        let check = self::status(&server, Method::GET, SESSION, &[live, DASHBOARD]).await;
        assert_eq!(check, 204, "{name}");
    }
}

#[tokio::test]
async fn wrong_keys_count_with_the_guard_and_a_correct_one_resets_them() {
    let server = server();
    let (key, wrong) = (bearer(KEY), bearer("wrong"));
    let (key, wrong) = ([("authorization", key.as_str())], [("authorization", wrong.as_str())]);
    let session = sign_in(&server).await;
    // Neither a stale cookie nor a missing one is a guess at the key.
    for _ in 0..6 {
        for headers in [&[("cookie", "cooker_session=stale"), DASHBOARD][..], &[DASHBOARD]] {
            assert_eq!(status(&server, Method::GET, SESSION, headers).await, 401);
        }
    }
    // Four failures, on either route and with no key at all, then a correct key: twice.
    for _ in 0..2 {
        for (method, path, headers) in [
            (Method::POST, SESSION, &wrong[..]),
            (Method::GET, CREDENTIALS, &wrong),
            (Method::POST, SESSION, &[]),
            (Method::POST, SESSION, &wrong),
        ] {
            assert_eq!(status(&server, method, path, headers).await, 401, "{path}");
        }
        assert_eq!(status(&server, Method::POST, SESSION, &key).await, 204);
    }
    // The fifth in a row bans the address, for the key and for the live cookie.
    for _ in 0..5 {
        assert_eq!(status(&server, Method::POST, SESSION, &wrong).await, 401);
    }
    let dashboard = [("cookie", session.as_str()), DASHBOARD];
    for (method, path, headers) in [
        (Method::POST, SESSION, &key[..]),
        (Method::GET, SESSION, &dashboard),
        (Method::GET, "/admin/v0/config/effective", &key),
    ] {
        let (status, _, error) = send(&server, request(method, path, headers, "")).await;
        assert_eq!((status, &error["code"]), (403, &json!("forbidden")), "{path}");
        assert!(error["detail"].as_str().unwrap().starts_with("IP banned"), "{error}");
    }
}

#[tokio::test]
async fn the_old_session_routes_are_gone() {
    let server = server();
    let (key, live) = (bearer(KEY), sign_in(&server).await);
    let credentials: [Headers; 2] = [&[("authorization", &key)], &[("cookie", &live), DASHBOARD]];
    for path in [
        "/v8/management/session",
        "/v0/management/session",
        "/admin/v1/session",
        "/admin/session",
        "/session",
    ] {
        for method in [Method::GET, Method::POST, Method::DELETE] {
            for headers in credentials {
                let (status, answered, _) = send(&server, request(method.clone(), path, headers, "")).await;
                assert_eq!(status, 404, "{method} {path}");
                assert!(!answered.contains_key(header::SET_COOKIE), "{method} {path}");
            }
        }
    }
    let dashboard = [("cookie", live.as_str()), DASHBOARD];
    assert_eq!(status(&server, Method::GET, SESSION, &dashboard).await, 204);
}
