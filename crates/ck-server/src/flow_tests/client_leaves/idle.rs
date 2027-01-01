use axum::body::to_bytes;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::super::stream_upstream::{Reply, StreamUpstream};
use super::*;

#[tokio::test]
async fn early_close_idle_streams_report_an_upstream_timeout() {
    let logs = tempfile::NamedTempFile::new().unwrap();
    // With one subscriber alive, a callsite first reached by another test is cached as off.
    let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let _subscriber = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(logs.reopen().unwrap()))
            .finish(),
    );
    let message = "Upstream timed out";
    let cases = [
        (
            CHAT,
            json!({"type":"server_error", "code": null, "param": null, "message": message}),
        ),
        (RESPONSES, json!({"code": "server_error", "message": message})),
        (MESSAGES, json!({"type": "timeout_error", "message": message})),
        (
            GEMINI,
            json!({"status": "DEADLINE_EXCEEDED", "code": 504, "message": message}),
        ),
    ];
    let mut mismatches = Vec::new();
    for (case, expected) in cases {
        let reply = Reply::sse(case.opening).throttle(case.opening.len(), WAIT);
        let upstream = StreamUpstream::start([reply]).await;
        let rt = crate::testing::runtime(&format!(
            "requests: {{upstream-timeouts: {{idle-seconds: 1}}}}\napi-keys:\n  {}",
            case.entry.replace("BASE", &upstream.url()),
        ))
        .await;
        let path = (case.path)(true);
        let request = axum::http::Request::post(path)
            .header("content-type", "application/json")
            .body(Body::from(case.body.replacen('{', r#"{"stream":true,"#, 1)))
            .unwrap();
        let (status, body) = tokio::time::timeout(WAIT, async {
            let response = crate::routes::router(rt.clone()).oneshot(request).await.unwrap();
            (
                response.status(),
                to_bytes(response.into_body(), 1 << 20).await.unwrap(),
            )
        })
        .await
        .unwrap();
        let wire = std::str::from_utf8(&body).unwrap();
        assert_eq!(status, 200, "{path}: {wire}");
        let events: Vec<Value> = wire
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let error = events.last().unwrap();
        assert!(
            events[..events.len() - 1]
                .iter()
                .any(|e| e.to_string().contains("\"hi\"")),
            "{path}: {wire}"
        );
        let actual = if path == "/v1/responses" {
            assert_eq!(error["type"], "response.failed", "{wire}");
            &error["response"]["error"]
        } else {
            &error["error"]
        };
        if actual != &expected {
            mismatches.push(format!("{path}: {actual} != {expected}"));
        }
        rt.finish_shutdown().await.unwrap();
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    let log = std::fs::read_to_string(logs.path()).unwrap();
    assert_eq!(log.matches("upstream stream idle timeout").count(), 4, "{log}");
}

#[tokio::test]
async fn an_upstream_without_headers_is_a_gateway_timeout() {
    for (case, kind) in [
        (CHAT, "/error/type"),
        (RESPONSES, "/error/type"),
        (MESSAGES, "/error/type"),
        (GEMINI, "/error/status"),
    ] {
        for stream in [false, true] {
            let reply = Reply::sse(case.opening).pause_reply(Arc::new(tokio::sync::Notify::new()));
            let upstream = StreamUpstream::start([reply]).await;
            let rt = crate::testing::runtime(&format!(
                "requests: {{upstream-timeouts: {{header-seconds: 1}}}}\napi-keys:\n  {}",
                case.entry.replace("BASE", &upstream.url()),
            ))
            .await;
            let path = (case.path)(stream);
            let body = case.body.replacen('{', &format!(r#"{{"stream":{stream},"#), 1);
            let request = axum::http::Request::post(path)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap();
            let response = tokio::time::timeout(WAIT, crate::routes::router(rt.clone()).oneshot(request))
                .await
                .unwrap()
                .unwrap();
            let status = response.status();
            let answer = to_bytes(response.into_body(), 1 << 20).await.unwrap();
            let answer: Value = serde_json::from_slice(&answer).unwrap();
            assert_eq!(status, 504, "{path}: {answer}");
            let expected = match path {
                "/v1/messages" => "timeout_error",
                "/v1/chat/completions" | "/v1/responses" => "server_error",
                _ => "DEADLINE_EXCEEDED",
            };
            assert_eq!(answer.pointer(kind).unwrap(), expected, "{path}: {answer}");
            rt.finish_shutdown().await.unwrap();
        }
    }
}
