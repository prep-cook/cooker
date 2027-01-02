//! The models and places of a client key on the Realtime and Live routes.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::routing::{get, post};
use ck_config::Config;
use tokio::sync::mpsc;
use wreq::ws::message::Message as WireMessage;

use super::policy::refused_update;
use super::quota_tests::{next_data, serve, until, upstream_fixture};
use crate::Runtime;
use crate::realtime::fixture::realtime_test_runtime;

mod voice;

const AT_ONCE: &str = "API key has too many requests at once";

/// An upstream that accepts every offer as `call-123` and reports the text its sockets get.
struct Upstream {
    dials: Arc<AtomicUsize>,
    texts: mpsc::UnboundedReceiver<String>,
}

async fn start(access: &str) -> (Arc<Runtime>, String, Upstream) {
    let dials = Arc::new(AtomicUsize::new(0));
    let (sender, texts) = mpsc::unbounded_channel();
    let (calls, sockets) = (dials.clone(), dials.clone());
    let app = axum::Router::new()
        .route(
            "/calls",
            post(move || async move {
                calls.fetch_add(1, Ordering::Relaxed);
                let headers = [("content-type", "application/sdp"), ("location", "/v1/live/call-123")];
                (StatusCode::CREATED, headers, "v=0\r\no=upstream-answer\r\n")
            }),
        )
        .fallback(get(move |ws: WebSocketUpgrade| async move {
            sockets.fetch_add(1, Ordering::Relaxed);
            ws.on_upgrade(move |mut socket| async move {
                while let Some(Ok(message)) = socket.recv().await {
                    if let Message::Text(text) = message {
                        let _ = sender.send(text.to_string());
                    }
                }
            })
        }));
    let (executor, credential) = upstream_fixture(app).await;
    let config = Config::parse(&format!("access: {{api-keys: [{access}]}}\n")).unwrap();
    let rt = realtime_test_runtime(config, vec![credential], executor).await;
    let proxy = serve(crate::router(rt.clone())).await;
    (rt, proxy, Upstream { dials, texts })
}

/// The status and body of a request that opens no socket, or the open socket.
async fn connect(proxy: &str, query: &str) -> Result<wreq::ws::WebSocket, (u16, String)> {
    connect_as(proxy, query, "held", None).await
}

async fn connect_as(
    proxy: &str,
    query: &str,
    key: &str,
    session: Option<&str>,
) -> Result<wreq::ws::WebSocket, (u16, String)> {
    let url = format!("ws{}/v1/realtime?{query}", proxy.trim_start_matches("http"));
    let mut request = wreq::Client::new().websocket(url).bearer_auth(key);
    if let Some(session) = session {
        request = request.header("session-id", session);
    }
    let mut response = request.send().await.unwrap();
    let status = response.status().as_u16();
    if status == 101 {
        return Ok(response.into_websocket().await.unwrap());
    }
    let empty = wreq::Response::from(axum::http::Response::new(Vec::<u8>::new()));
    let refusal = std::mem::replace(&mut *response, empty);
    Err((status, refusal.text().await.unwrap()))
}

async fn posted(proxy: &str, path: &str, body: &str) -> (u16, String) {
    let request = wreq::Client::new().post(format!("{proxy}{path}")).bearer_auth("held");
    let request = request.header("content-type", "application/json").body(body.to_owned());
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

/// The `error` of the event that refuses what the client just sent.
async fn refusal(socket: &mut wreq::ws::WebSocket) -> serde_json::Value {
    let WireMessage::Text(event) = next_data(socket).await else {
        panic!("no error event");
    };
    let event: serde_json::Value = serde_json::from_str(event.as_str()).unwrap();
    assert_eq!(event["type"], "error", "{event}");
    event["error"].clone()
}

/// The next text the upstream got.
async fn seen(upstream: &mut Upstream) -> String {
    let text = tokio::time::timeout(Duration::from_secs(5), upstream.texts.recv()).await;
    text.unwrap().unwrap()
}

fn offer(model: &str) -> String {
    format!(r#"{{"sdp":"v=0","session":{{"type":"realtime","model":"{model}"}}}}"#)
}

#[tokio::test]
async fn a_session_starts_only_with_a_model_of_its_key() {
    let (_rt, proxy, upstream) = start("{key: held, models: [gpt-realtime]}").await;
    let message = "API key may not use model gpt-realtime-mini";
    let (status, body) = connect(&proxy, "model=gpt-realtime-mini").await.err().unwrap();
    assert_eq!(status, 403, "{body}");
    assert!(body.contains(message), "{body}");
    for path in ["/v1/live", "/v1/realtime", "/v1/realtime/calls"] {
        let (status, body) = posted(&proxy, path, &offer("gpt-realtime-mini")).await;
        assert_eq!(status, 403, "{path}: {body}");
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["error"]["message"], message);
        assert_eq!(value["error"]["type"], "permission_error");
        assert_eq!(value["error"]["code"], "model_not_allowed");
    }
    let secrets = "/v1/realtime/client_secrets";
    let session = |model: &str| format!(r#"{{"session":{{"type":"realtime","model":"{model}"}}}}"#);
    let (status, body) = posted(&proxy, secrets, &session("gpt-realtime-mini")).await;
    assert_eq!(status, 403, "{body}");
    assert_eq!(
        upstream.dials.load(Ordering::Relaxed),
        0,
        "a refused session went upstream"
    );

    assert_eq!(posted(&proxy, secrets, &session("gpt-realtime")).await.0, 200);
    assert_eq!(
        posted(&proxy, "/v1/realtime/calls", &offer("gpt-realtime")).await.0,
        201
    );
    assert!(connect(&proxy, "model=gpt-realtime").await.is_ok());
    assert_eq!(upstream.dials.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn an_open_session_takes_one_place_until_it_ends() {
    let (rt, proxy, _upstream) = start("{key: held, max-concurrent-requests: 1}").await;
    let mut open = connect(&proxy, "model=gpt-realtime").await.unwrap();
    let (status, body) = connect(&proxy, "model=gpt-realtime").await.err().unwrap();
    assert_eq!(status, 429, "{body}");
    assert!(body.contains(AT_ONCE), "{body}");
    let (status, body) = posted(&proxy, "/v1/live", &offer("gpt-realtime")).await;
    assert_eq!(status, 429);
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(value["error"]["message"], AT_ONCE);
    assert_eq!(value["error"]["type"], "rate_limit_error");
    assert_eq!(value["error"]["code"], "rate_limit_exceeded");
    // Preparing a session is no session.
    assert_eq!(posted(&proxy, "/v1/realtime/client_secrets", "{}").await.0, 200);

    open.send(WireMessage::Close(None)).await.unwrap();
    until(|| rt.control.request_ids().live() == 0).await;
    assert!(connect(&proxy, "model=gpt-realtime").await.is_ok());
}

/// The session has the one place of its key, so its responses must not ask for another.
#[tokio::test]
async fn each_response_of_a_session_counts_towards_the_minute_of_its_key() {
    const CREATE: &str = r#"{"type":"response.create"}"#;
    const CLEAR: &str = r#"{"type":"input_audio_buffer.clear"}"#;
    let key = "{key: held, max-concurrent-requests: 1, requests-per-minute: 3}";
    let (_rt, proxy, mut upstream) = start(key).await;
    let mut open = connect(&proxy, "model=gpt-realtime").await.unwrap();
    for event in [CREATE, CREATE, CREATE] {
        open.send(WireMessage::text(event)).await.unwrap();
    }
    let refused = refusal(&mut open).await;
    assert_eq!(refused["code"], "rate_limit_exceeded");
    assert_eq!(refused["message"], "API key has too many requests per minute");
    // The session goes on, and upstream never saw the third.
    open.send(WireMessage::text(CLEAR)).await.unwrap();
    for event in [CREATE, CREATE, CLEAR] {
        assert_eq!(seen(&mut upstream).await, event);
    }
}

/// The socket beside a call is where a client may change the model of the session.
#[tokio::test]
async fn a_session_keeps_to_the_models_of_its_key() {
    const VOICE: &str = r#"{"type":"session.update","session":{"type":"realtime","instructions":"slowly"}}"#;
    let update =
        |model: &str| format!(r#"{{"type":"session.update","session":{{"type":"realtime","model":"{model}"}}}}"#);
    let (_rt, proxy, mut upstream) = start("{key: held, models: ['gpt-realtime*']}").await;
    assert_eq!(
        posted(&proxy, "/v1/realtime/calls", &offer("gpt-realtime")).await.0,
        201
    );
    let mut beside = connect(&proxy, "call_id=call-123").await.unwrap();
    beside.send(WireMessage::text(update("gpt-other"))).await.unwrap();
    let refused = refusal(&mut beside).await;
    assert_eq!(refused["message"], "API key may not use model gpt-other");
    assert_eq!(refused["param"], "session.model");
    // The session goes on, and upstream never saw the refused change.
    let allowed = update("gpt-realtime-mini");
    for event in [VOICE, allowed.as_str()] {
        beside.send(WireMessage::text(event)).await.unwrap();
        assert_eq!(seen(&mut upstream).await, event);
    }
}

#[test]
fn only_a_model_the_key_may_not_use_is_refused_in_an_update() {
    let models = ["gpt-realtime".to_owned()];
    let refused = |event: &str| refused_update(Some(&models), event.as_bytes());
    let other = r#"{"type":"session.update","session":{"model":"other"}}"#;
    assert_eq!(refused(other).as_deref(), Some("API key may not use model other"));
    assert_eq!(refused_update(None, other.as_bytes()), None);
    for event in [
        r#"{"type":"session.update","session":{"model":"GPT-Realtime"}}"#,
        r#"{"type":"session.update","session":{"voice":"other"}}"#,
        r#"{"type":"response.create"}"#,
        "{",
    ] {
        assert_eq!(refused(event), None, "{event}");
    }
}

#[tokio::test]
async fn cooldown_reports_rate_limit_and_retry_after() {
    let rejection = super::selection_error(
        super::AcquireError::Cooldown {
            wait: Duration::from_millis(1500),
            cause: None,
        },
        "codex",
    );
    let response = rejection.render();
    assert_eq!(response.status(), 429);
    assert_eq!(response.headers()["retry-after"], "2");
    let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["error"]["type"], "rate_limit_error");
}

#[tokio::test]
async fn held_realtime_refusals_keep_status_and_message_without_retry() {
    use ck_quota::upstream::HoldReason;
    use serde_json::{Value, json};

    let unavailable = "This model is no longer available";
    let billing = "Billing verification failed";
    let cases = [
        (
            HoldReason::ModelNotFound,
            404,
            unavailable.into(),
            unavailable,
            json!("model_not_found"),
        ),
        (
            HoldReason::ModelNotFound,
            404,
            json!({"error": {"code": "model_not_found", "message": unavailable}}).to_string(),
            unavailable,
            json!("model_not_found"),
        ),
        (HoldReason::Billing, 402, billing.into(), billing, Value::Null),
        (
            HoldReason::Billing,
            402,
            json!({"error": {"message": "Billing verification failed. Authorization: Bearer example-secret"}})
                .to_string(),
            "Billing verification failed. Authorization: [REDACTED]",
            Value::Null,
        ),
    ];
    for (reason, status, cause, message, code) in cases {
        let rejection = super::selection_error(super::AcquireError::Held { reason, cause }, "codex");
        let response = rejection.render();
        assert_eq!(response.status(), status);
        assert!(!response.headers().contains_key("retry-after"));
        let body = axum::body::to_bytes(response.into_body(), 4096).await.unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], code);
        assert_eq!(value["error"]["message"], message);
    }
}

#[tokio::test]
async fn live_refuses_a_valid_realtime_secret_as_an_invalid_key() {
    let (_rt, proxy, upstream) = start("held").await;
    let (status, body) = posted(&proxy, "/v1/realtime/client_secrets", "{}").await;
    assert_eq!(status, 200);
    let grant: serde_json::Value = serde_json::from_str(&body).unwrap();
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live"))
        .bearer_auth(grant["value"].as_str().unwrap())
        .header("content-type", "application/json")
        .body(offer("gpt-realtime"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
    let value: serde_json::Value = serde_json::from_str(&response.text().await.unwrap()).unwrap();
    assert_eq!(value["error"]["type"], "authentication_error");
    assert_eq!(value["error"]["code"], "invalid_api_key");
    assert_eq!(upstream.dials.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn usd_realtime_refuses_an_unpriced_session_before_dialling() {
    let (_rt, proxy, upstream) = start("{key: held, limit: {usd: 1, reset: day}}").await;
    let (status, body) = connect(&proxy, "model=unknown-price").await.err().unwrap();
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("no price"), "{body}");
    assert_eq!(upstream.dials.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn usd_sideband_cannot_change_to_another_priced_model() {
    let key = "{key: held, limit: {usd: 1, reset: never}}";
    let (rt, proxy, mut upstream) = start(key).await;
    let mut config = Config::parse(&format!(
        "access: {{api-keys: [{key}]}}\nmodel-prices: [{{match: '*', input: 1, output: 1}}]\n"
    ))
    .unwrap();
    config.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(config));
    assert_eq!(
        posted(&proxy, "/v1/realtime/calls", &offer("gpt-realtime")).await.0,
        201
    );
    let mut beside = connect(&proxy, "call_id=call-123").await.unwrap();
    let update = r#"{"type":"session.update","session":{"type":"realtime","model":"gpt-realtime-mini"}}"#;
    let voice =
        r#"{"type":"session.update","session":{"type":"realtime","model":"gpt-realtime","instructions":"slowly"}}"#;
    for event in [update, voice] {
        beside.send(WireMessage::text(event)).await.unwrap();
    }
    assert_eq!(seen(&mut upstream).await, voice);
    let refused = refusal(&mut beside).await;
    assert_eq!(refused["param"], "session.model");
}
