use super::*;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use tower_service::Service;
use tracing::instrument::WithSubscriber;

#[derive(Clone, Default)]
struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn subscriber(capture: &Capture) -> impl tracing::Subscriber + Send + Sync + use<> {
    let capture = capture.clone();
    tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || capture.clone())
        .finish()
}

async fn runtime() -> Arc<Runtime> {
    crate::testing::runtime("server: {trusted-proxies: [127.0.0.1]}\n").await
}

#[tokio::test]
async fn health_status_levels_and_stream_completion_follow_go() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/observe_go.json")).unwrap();
    let rt = runtime().await;
    for case in fixture["health"].as_array().unwrap() {
        let status = StatusCode::from_u16(case["status"].as_u64().unwrap() as u16).unwrap();
        let app = axum::Router::new().fallback(move || async move { status });
        let mut app = router(&rt, app);
        let request = Request::builder()
            .method(case["method"].as_str().unwrap())
            .uri("/healthz")
            .body(Body::empty())
            .unwrap();
        let capture = Capture::default();
        async {
            let response = app.call(request).await.unwrap();
            assert_eq!(response.status(), status);
            drop(response);
        }
        .with_subscriber(subscriber(&capture))
        .await;
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        let level = case["level"].as_str().unwrap();
        if level.is_empty() {
            assert!(text.is_empty(), "{text}");
        } else {
            assert!(
                text.contains(match level {
                    "warning" => "WARN",
                    "error" => "ERROR",
                    _ => "INFO",
                }),
                "{text}"
            );
        }
    }
    let capture = Capture::default();
    async {
        let app = axum::Router::new().fallback(|axum::Extension(id): axum::Extension<RequestId>| async move {
            assert_eq!(Some(id.0), current_request_id());
            // Pending forever: dropping the downstream stream must emit once.
            Body::from_stream(futures_util::stream::pending::<Result<bytes::Bytes, std::io::Error>>()).into_response()
        });
        let mut app = router(&rt, app);
        let mut request = Request::builder()
            .uri("/backend-api/codex/responses?key=abcdefghijk")
            .header("x-forwarded-for", "203.0.113.8")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo("127.0.0.1:1".parse::<SocketAddr>().unwrap()));
        let response = app.call(request).await.unwrap();
        assert!(capture.0.lock().unwrap().is_empty(), "stream has not completed");
        drop(response);
    }
    .with_subscriber(subscriber(&capture))
    .await;
    let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("203.0.113.8"), "{text}");
    assert!(
        text.contains("/backend-api/codex/responses\"") && !text.contains("abcdefghijk"),
        "{text}"
    );
}

#[tokio::test]
async fn cancellation_before_headers_and_body_end_log_exactly_once() {
    let rt = runtime().await;
    let health_capture = Capture::default();
    async {
        let app = axum::Router::new().fallback(std::future::pending::<StatusCode>);
        let mut app = router(&rt, app);
        let request = Request::builder().uri("/healthz").body(Body::empty()).unwrap();
        let mut pending = Box::pin(app.call(request));
        assert!(futures_util::poll!(&mut pending).is_pending());
        drop(pending);
    }
    .with_subscriber(subscriber(&health_capture))
    .await;
    assert!(health_capture.0.lock().unwrap().is_empty());
    let capture = Capture::default();
    async {
        let app = axum::Router::new().fallback(std::future::pending::<StatusCode>);
        let mut app = router(&rt, app);
        let request = Request::builder().uri("/v1/responses").body(Body::empty()).unwrap();
        let mut pending = Box::pin(app.call(request));
        assert!(futures_util::poll!(&mut pending).is_pending());
        assert!(capture.0.lock().unwrap().is_empty());
        drop(pending);
    }
    .with_subscriber(subscriber(&capture))
    .await;
    let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("200 |") && text.contains("request_id="), "{text}");

    for fail in [false, true] {
        let capture = Capture::default();
        async {
            let app = axum::Router::new().fallback(move || async move {
                let result = if fail {
                    Err(std::io::Error::other("fixture"))
                } else {
                    Ok(bytes::Bytes::from_static(b"ok"))
                };
                Body::from_stream(futures_util::stream::iter([result]))
            });
            let mut app = router(&rt, app);
            let response = app
                .call(Request::builder().uri("/v1/responses").body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert!(capture.0.lock().unwrap().is_empty());
            let result = axum::body::to_bytes(response.into_body(), usize::MAX).await;
            assert_eq!(result.is_err(), fail);
        }
        .with_subscriber(subscriber(&capture))
        .await;
        assert_eq!(
            String::from_utf8(capture.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn go_access_and_redaction_goldens() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/observe_go.json")).unwrap();
    for case in fixture["lines"].as_array().unwrap() {
        assert_eq!(
            access_line(
                case["status"].as_u64().unwrap() as u16,
                Duration::from_nanos(case["nanos"].as_u64().unwrap()),
                case["client"].as_str().unwrap(),
                case["method"].as_str().unwrap(),
                case["path"].as_str().unwrap()
            ),
            case["out"]
        );
    }
    // Go v8.0.35 `TestGinLogrusLoggerEscapesEncodedNewlineInPath`.
    assert!(
        access_line(404, Duration::ZERO, "127.0.0.1", "GET", "/x\n200 forged").ends_with(r#"GET     "/x\n200 forged""#)
    );
    for path in ["/v1", "/v1/images/edits", "/backend-api/codex/responses"] {
        assert!(is_ai_path(path));
    }
    for path in ["/v10", "/openai/v1/videos", "/backend-api/codex-status", "/healthz"] {
        assert!(!is_ai_path(path));
    }
}

#[tokio::test]
async fn an_admin_request_is_logged_and_answered_under_one_id() {
    let rt = runtime().await;
    let app = axum::Router::new().fallback(|| async {
        let admin = ADMIN_REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
        // Only inference requests mark error logs and observations.
        assert_eq!(current_request_id(), None);
        admin
    });
    let mut app = router(&rt, app);
    for (path, admin) in [
        ("/admin/v0/config/export", true),
        ("/admin/v1", false),
        ("/admin/v0/server/latest-version", true),
        ("/admin/v0", true),
        ("/admin/v10", false),
        ("/admin/v00", false),
        ("/admin", true),
        ("/admin/", false),
        ("/administrator", false),
    ] {
        let capture = Capture::default();
        let request = Request::builder().uri(path).body(Body::empty()).unwrap();
        let (header, body) = async {
            let response = app.call(request).await.unwrap();
            let header = response.headers().get("x-request-id").cloned();
            (header, axum::body::to_bytes(response.into_body(), 1024).await.unwrap())
        }
        .with_subscriber(subscriber(&capture))
        .await;
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        if admin {
            let id = header.unwrap().to_str().unwrap().to_owned();
            assert_eq!(body, id.as_bytes(), "{path}");
            assert!(text.contains(&format!("request_id=\"{id}\"")), "{text}");
        } else {
            assert!(header.is_none() && body.is_empty(), "{path}");
            assert!(text.contains("--------"), "{text}");
        }
    }
}

/// The router matches the path as sent, so an encoded `/admin/v0` is one more unknown path.
#[tokio::test]
async fn an_encoded_admin_path_is_not_an_admin_path() {
    let rt = crate::testing::runtime("server: {max-request-body-bytes: 4}\n").await;
    let yaml = "config-version: 8\nserver:\n  max-request-body-bytes: 4\n";
    let store = crate::store::config_store::ConfigStore::memory_with(yaml);
    let state = crate::management::api::Management::new(rt.clone(), Arc::new(store));
    let app = crate::http::body_limit::layer(&rt, crate::management::api::router(state));
    let mut app = router(&rt, app);
    for (body, status, answer) in [("", 404, ""), ("12345", 413, r#"{"error":"#)] {
        let capture = Capture::default();
        let request = Request::post("/%61dmin/v0/config/apply")
            .body(Body::from(body))
            .unwrap();
        let (response, bytes) = async {
            let response = app.call(request).await.unwrap();
            let (parts, body) = response.into_parts();
            (parts, axum::body::to_bytes(body, 1024).await.unwrap())
        }
        .with_subscriber(subscriber(&capture))
        .await;
        assert_eq!(response.status, status);
        assert!(!response.headers.contains_key("x-request-id"), "{status}");
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            text.starts_with(answer) && (!answer.is_empty() || text.is_empty()),
            "{text}"
        );
        let log = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("--------"), "{log}");
    }
}

/// No query is logged on any path.
#[tokio::test]
async fn a_secret_in_an_admin_v0_query_is_not_logged() {
    let rt = runtime().await;
    let mut app = router(&rt, axum::Router::new().fallback(|| async { "" }));
    for (uri, shown) in [
        (
            "/admin/v0/server/latest-version?key=sk-0123456789cdef",
            "/admin/v0/server/latest-version\"",
        ),
        (
            "/admin/v0/sign-ins/callback?state=oauth-state&code=oauth-code",
            "/admin/v0/sign-ins/callback\"",
        ),
        (
            "/admin/v0/sign%2Dins/callback?state=oauth-state&code=oauth-code",
            "/admin/v0/sign-ins/callback\"",
        ),
    ] {
        let capture = Capture::default();
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        // The line is written when the body ends, so it is read under the subscriber too.
        async {
            let response = app.call(request).await.unwrap();
            axum::body::to_bytes(response.into_body(), 1024).await.unwrap();
        }
        .with_subscriber(subscriber(&capture))
        .await;
        let text = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
        assert!(text.contains(shown), "{text}");
        for secret in ["sk-0123456789cdef", "oauth-state", "oauth-code"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}

#[tokio::test]
async fn a_credential_id_is_not_in_the_access_log() {
    let rt = runtime().await;
    let mut app = router(&rt, axum::Router::new().fallback(|| async { "" }));
    let ids = "/admin/v0/credentials";
    let sources = "/admin/v0/credential-sources";
    for (sent, shown) in [
        ("/claude-alice@example.invalid.json", "/***"),
        ("/claude-alice%40example.invalid.json/quota/fetch", "/***/quota/fetch"),
        (
            "/team%2Falice%40example.invalid.json/cooldown/reset",
            "/***/cooldown/reset",
        ),
        ("/team%2Falice%40example.invalid.json", "/***"),
        ("/alice%40example.invalid.json/unknown", "/***"),
        ("%2Falice%40example.invalid.json/download", "/***/download"),
        ("/batch", "/batch"),
        ("/imports", "/imports"),
        ("", ""),
    ] {
        for collection in [ids, sources] {
            let line = logged(&mut app, &format!("{collection}{sent}")).await;
            assert!(line.contains(&format!("\"{collection}{shown}\"")), "{sent}: {line}");
            assert!(!line.contains("alice"), "{line}");
        }
    }
    for path in [
        "/admin/v0/probes",
        "/admin/v0/config/import",
        "/elsewhere/credentials/a.json",
    ] {
        let line = logged(&mut app, path).await;
        assert!(line.contains(&format!("\"{path}\"")), "{line}");
    }
}

/// The access log of one GET.
async fn logged(app: &mut axum::Router, uri: &str) -> String {
    let capture = Capture::default();
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    async {
        let response = app.call(request).await.unwrap();
        axum::body::to_bytes(response.into_body(), 1024).await.unwrap()
    }
    .with_subscriber(subscriber(&capture))
    .await;
    String::from_utf8(capture.0.lock().unwrap().clone()).unwrap()
}

#[tokio::test]
async fn anthropic_successes_carry_the_request_id() {
    let rt = runtime().await;
    let upstream = axum::Router::new()
        .route(
            "/v1/messages",
            axum::routing::post(|| async { current_request_id().unwrap() }),
        )
        .route(
            "/v1/messages/count_tokens",
            axum::routing::post(|| async {
                let mut res = current_request_id().unwrap().into_response();
                for id in ["first", "second"] {
                    res.headers_mut().append("request-id", HeaderValue::from_static(id));
                }
                res
            }),
        )
        .route("/v1/chat/completions", axum::routing::post(|| async { "{}" }));
    let mut app = router(&rt, upstream);
    for path in ["/v1/messages", "/v1/messages/count_tokens", "/v1/chat/completions"] {
        let request = Request::post(path).body(Body::empty()).unwrap();
        let response = app.call(request).await.unwrap();
        assert!(response.status().is_success());
        let (parts, body) = response.into_parts();
        let mut ids = parts.headers.get_all("request-id").iter();
        if path != "/v1/chat/completions" {
            let expected = axum::body::to_bytes(body, 128).await.unwrap();
            uuid::Uuid::parse_str(std::str::from_utf8(&expected).unwrap()).unwrap();
            assert_eq!(ids.next().unwrap().as_bytes(), &expected[..]);
        }
        assert!(ids.next().is_none());
    }
}

#[tokio::test]
async fn catalog_answers_follow_the_same_negotiation_before_and_after_auth() {
    let rt = crate::testing::runtime("access: {api-keys: [demo-key]}\n").await;
    let mut app = router(&rt, crate::routes::router(rt.clone()));
    let version = ("anthropic-version", "2023-06-01");
    let cli = ("user-agent", "claude-cli/1");
    let ordinary = ("user-agent", "other");
    for (method, path, (name, value), key, status, anthropic) in [
        ("GET", "/v1/models", version, true, 200, true),
        ("GET", "/v1/models", cli, true, 200, true),
        ("GET", "/v1/models", ordinary, true, 200, false),
        ("GET", "/v1/models", cli, false, 401, true),
        ("PUT", "/v1/models", cli, false, 405, true),
        ("GET", "/v1/models?limit=0", version, true, 400, true),
        ("GET", "/v1/models?after_id=bad", cli, true, 400, true),
        ("GET", "/v1/models/missing", version, true, 404, true),
        ("GET", "/v1/models/missing", ordinary, true, 404, false),
        ("GET", "/v1/models/%ff", version, true, 400, true),
        ("GET", "/v1/models/%ff", ordinary, true, 400, false),
        (
            "GET",
            "/v1/models",
            ("user-agent", "claude-cli grok-shell"),
            false,
            401,
            false,
        ),
        ("GET", "/v1/models?client_version=1", version, false, 401, false),
        ("GET", "/v1/models", ("anthropic-version", ""), false, 401, false),
    ] {
        let mut request = Request::builder().method(method).uri(path).header(name, value);
        if key {
            request = request.header("authorization", "Bearer demo-key");
        }
        let response = app.call(request.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), status, "{path}");
        let (parts, body) = response.into_parts();
        let ids = parts.headers.get_all("request-id");
        assert_eq!(ids.iter().count(), usize::from(anthropic), "{path}");
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        if status == 200 {
            assert_eq!(body.get("has_more").is_some(), anthropic);
        } else if anthropic {
            assert_eq!(body["type"], "error");
            assert_eq!(body["request_id"], parts.headers["request-id"].to_str().unwrap());
            if status == 404 {
                assert_eq!(body["error"]["type"], "not_found_error");
            }
        } else if status == 404 {
            assert_eq!(
                body,
                serde_json::json!({"error": {
                    "code": "model_not_found", "message": "Model not found", "type": "invalid_request_error"
                }})
            );
        } else {
            for field in ["type", "message", "param", "code"] {
                assert!(body["error"].get(field).is_some(), "{body}");
            }
        }
    }
}
