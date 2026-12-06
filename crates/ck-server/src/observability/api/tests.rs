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
    assert!(text.contains("key=***") && !text.contains("abcdefghijk"), "{text}");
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
    // The query goldens hold cooker's all-values masking (Q18), not Go's output.
    for case in fixture["query"].as_array().unwrap() {
        assert_eq!(logged_query("/v1", case["in"].as_str().unwrap()), case["out"]);
    }
    // Go v8.0.35 `TestMaskSensitiveQueryMasksValue`; every value is masked here.
    assert_eq!(
        logged_query("/v1", "value=sk-secret-client-key&index=3"),
        "value=***&index=***"
    );
    // Go v8.0.35 `TestGinLogrusLoggerRedactsV8OAuthQueries`: no v8 OAuth query, so
    // no `?` either; other paths, the v0 callback included, keep the masked query.
    let oauth = "state=secret-state&code=secret-code&client_id=issued-secret&error=secret-error";
    for path in [
        "/v8/management/oauth/callback",
        "/v8/management/oauth/status",
        "/v8/management/oauth/session",
    ] {
        assert_eq!(logged_query(path, oauth), "");
    }
    assert_eq!(logged_query("/v0/management/oauth-callback", "state=s"), "state=***");
    assert_eq!(logged_query("/v8/management/oauthx", "state=s"), "state=***");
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
    // Go v8.0.35 `TestGinLogrusLoggerKeepsMaskedQueryReadable`: the masked query is
    // quoted with the path, its `***` and `&` left readable.
    let query = logged_query("/v1/models", "key=sk-0123456789cdef&limit=5");
    assert!(
        access_line(200, Duration::ZERO, "127.0.0.1", "GET", &format!("/v1/models?{query}"))
            .ends_with(r#"GET     "/v1/models?key=***&limit=***""#)
    );
    for path in [
        "/v1",
        "/v1/images/edits",
        "/openai/v1/videos",
        "/backend-api/codex/responses",
    ] {
        assert!(is_ai_path(path));
    }
    for path in ["/v10", "/openai/v10", "/backend-api/codex-status", "/healthz"] {
        assert!(!is_ai_path(path));
    }
}
