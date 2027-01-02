#[allow(dead_code)]
#[path = "support/boot.rs"]
mod boot;
#[path = "support/stream_upstream.rs"]
mod stream_upstream;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode, header};
use serde_json::{Value, json};
use stream_upstream::{Reply, StreamUpstream};
use tower::ServiceExt as _;

const MODEL: &str = "gemini-2.5-pro";
const MESSAGE: &str = "This model models/gemini-2.5-pro is no longer available";
const BILLING_MESSAGE: &str =
    "Billing verification failed. To use this API key, your team needs to resolve a billing issue first";

fn refused(status: u16, message: &str) -> Reply {
    let rpc = if status == 404 {
        "NOT_FOUND"
    } else {
        "RESOURCE_EXHAUSTED"
    };
    Reply::status(
        status,
        "application/json",
        json!({"error": {"code": status, "message": message, "status": rpc}}).to_string(),
    )
}

fn key(name: &str, upstream: &StreamUpstream) -> String {
    format!(
        "    - {{name: {name}, base-url: '{}', keys: [{{api-key: {name}}}]}}\n",
        upstream.url()
    )
}

async fn post(app: &Router, path: &str, body: &Value) -> (StatusCode, HeaderMap, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::post(path)
                .header(header::AUTHORIZATION, "Bearer demo-key")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let (parts, body) = response.into_parts();
    let bytes = to_bytes(body, 8192).await.unwrap();
    let json = serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{path}: {e}: {bytes:?}"));
    (parts.status, parts.headers, json)
}

const CONFIG: &str = "access: {api-keys: [demo-key]}\napi-keys:\n  gemini:\n";

#[tokio::test]
async fn held_model_repeats_upstream_not_found_in_each_format() {
    assert_held_error_in_each_format(404, MESSAGE).await;
}

#[tokio::test]
async fn held_billing_repeats_upstream_payment_required_in_each_format() {
    assert_held_error_in_each_format(402, BILLING_MESSAGE).await;
}

async fn assert_held_error_in_each_format(expected_status: u16, message: &str) {
    let openai = if expected_status == 404 {
        ("code", json!(404))
    } else {
        ("type", json!("invalid_request_error"))
    };
    let cases = [
        (
            "/v1/responses",
            json!({"model": MODEL, "input": "hi", "stream": true}),
            openai.clone(),
        ),
        (
            "/v1/chat/completions",
            json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]}),
            openai,
        ),
        (
            "/v1/messages",
            json!({"model": MODEL, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}),
            (
                "type",
                json!(if expected_status == 404 {
                    "not_found_error"
                } else {
                    "billing_error"
                }),
            ),
        ),
        (
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({"contents": [{"parts": [{"text": "hi"}]}]}),
            (
                "status",
                json!(if expected_status == 404 {
                    "NOT_FOUND"
                } else {
                    "RESOURCE_EXHAUSTED"
                }),
            ),
        ),
    ];
    for (path, body, (code, expected)) in cases {
        let upstream =
            StreamUpstream::start([refused(expected_status, message), refused(expected_status, message)]).await;
        let dir = tempfile::tempdir().unwrap();
        let boot = boot::boot(dir.path(), &format!("{CONFIG}{}", key("missing", &upstream)), vec![]).await;
        let app = ck_server::router(boot.runtime.clone());

        for attempt in 1..=2 {
            let (status, headers, response) = post(&app, path, &body).await;
            assert_eq!(status, expected_status, "{path} request {attempt}: {response}");
            assert!(!headers.contains_key(header::RETRY_AFTER), "{path} request {attempt}");
            assert_eq!(
                response["error"][code], expected,
                "{path} request {attempt}: {response}"
            );
            assert_eq!(response["error"]["message"], message, "{path} request {attempt}");
        }
        assert_eq!(upstream.requests(), 1, "{path}");
    }
}

#[tokio::test]
async fn held_billing_repeats_upstream_payment_required_on_websocket() {
    use futures_util::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest as _};

    let upstream = StreamUpstream::start([refused(402, BILLING_MESSAGE), refused(402, BILLING_MESSAGE)]).await;
    let dir = tempfile::tempdir().unwrap();
    let boot = boot::boot(dir.path(), &format!("{CONFIG}{}", key("unpaid", &upstream)), vec![]).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = ck_server::router(boot.runtime.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut request = format!("ws://{addr}/v1/responses").into_client_request().unwrap();
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, "Bearer demo-key".parse().unwrap());
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let (mut client, _) = tokio_tungstenite::client_async(request, stream).await.unwrap();
    let frame = json!({"type": "response.create", "model": MODEL, "input": "hi"}).to_string();
    for attempt in 1..=2 {
        client.send(Message::text(frame.clone())).await.unwrap();
        let reply = client.next().await.unwrap().unwrap();
        let response: Value = serde_json::from_str(reply.to_text().unwrap()).unwrap();
        assert_eq!(response["type"], "error");
        assert_eq!(response["status"], 402, "request {attempt}: {response}");
        assert!(response.get("headers").is_none(), "request {attempt}: {response}");
        assert_eq!(response["error"]["message"], BILLING_MESSAGE);
    }
    assert_eq!(upstream.requests(), 1);
    server.abort();
}

#[tokio::test]
async fn mixed_model_and_quota_holds_still_report_unavailable() {
    let missing = StreamUpstream::start([refused(404, MESSAGE)]).await;
    let limited = StreamUpstream::start([Reply::status(
        429,
        "application/json",
        r#"{"error":{"code":429,"message":"Quota exhausted","status":"RESOURCE_EXHAUSTED"}}"#,
    )
    .header("retry-after", "120")])
    .await;
    let yaml = format!(
        "{CONFIG}{}{}routing: {{retry: {{request-retry: 0, max-retry-interval: 0, max-retry-credentials: 1}}}}\n",
        key("missing", &missing),
        key("limited", &limited)
    );
    let dir = tempfile::tempdir().unwrap();
    let boot = boot::boot(dir.path(), &yaml, vec![]).await;
    let app = ck_server::router(boot.runtime.clone());
    let path = "/v1/chat/completions";
    let body = json!({"model": MODEL, "messages": [{"role": "user", "content": "hi"}]});

    let (first, _, _) = post(&app, path, &body).await;
    let (second, _, _) = post(&app, path, &body).await;
    let mut statuses = [first.as_u16(), second.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [404, 429]);
    let (status, headers, response) = post(&app, path, &body).await;
    assert_eq!(status, 503, "{response}");
    let wait: u64 = headers[header::RETRY_AFTER].to_str().unwrap().parse().unwrap();
    assert!((1..=120).contains(&wait), "{wait}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(message.starts_with("auth_unavailable: no auth available"), "{message}");
    assert!(message.contains(MESSAGE), "{message}");
    assert_eq!((missing.requests(), limited.requests()), (1, 1));
}
