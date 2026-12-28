//! Helpers for the route tests of the shipped binary: a Claude
//! upstream that answers by API key or in a fixed order, its configuration and the client.

use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use crate::*;

pub(super) const MODEL: &str = "claude-sonnet-4-6";

fn event(kind: &str, data: Value) -> String {
    format!("event: {kind}\ndata: {data}\n\n")
}

pub(super) fn claude_sse() -> String {
    [
        event(
            "message_start",
            json!({"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant",
                "model":MODEL,"content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1}}}),
        ),
        event(
            "content_block_start",
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        ),
        event(
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
        ),
        event("content_block_stop", json!({"type":"content_block_stop","index":0})),
        event(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        ),
        event("message_stop", json!({"type":"message_stop"})),
    ]
    .concat()
}

pub(super) fn message_json(model: &Value) -> String {
    json!({"id":"msg_1","type":"message","role":"assistant","model":model,
        "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","stop_sequence":null,
        "usage":{"input_tokens":5,"output_tokens":1}})
    .to_string()
}

pub(super) fn event_stream(text: impl Into<String>) -> Response {
    ([("content-type", "text/event-stream")], text.into()).into_response()
}

pub(super) fn json_reply(status: u16, body: impl Into<String>) -> Response {
    let status = StatusCode::from_u16(status).unwrap();
    (status, [("content-type", "application/json")], body.into()).into_response()
}

/// A complete Claude answer in the shape the request asked for.
pub(super) fn answer(body: &Value) -> Response {
    if body["stream"] == true {
        event_stream(claude_sse())
    } else {
        json_reply(200, message_json(&body["model"]))
    }
}

pub(super) fn quota_reply() -> Response {
    let body = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    (
        StatusCode::TOO_MANY_REQUESTS,
        [("content-type", "application/json"), ("retry-after", "30")],
        body,
    )
        .into_response()
}

/// The first `events` events, then a connection reset.
pub(super) fn broken(events: usize) -> Response {
    let start: String = claude_sse().split_inclusive("\n\n").take(events).collect();
    let head = (!start.is_empty()).then(|| Ok(Bytes::from(start)));
    // The pause lets the response head and the events leave before the reset.
    let stream = futures_util::stream::iter(head).chain(futures_util::stream::once(async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        Err(std::io::Error::other("reset"))
    }));
    ([("content-type", "text/event-stream")], Body::from_stream(stream)).into_response()
}

/// One upstream request: the credential it carried and its body.
#[derive(Clone)]
pub(super) struct Sent {
    pub key: String,
    pub body: Value,
}

type Script = dyn Fn(&Sent, usize) -> Response + Send + Sync;

pub(super) struct Upstream {
    pub url: String,
    seen: Mutex<Vec<Sent>>,
    script: Box<Script>,
    /// Signalled when a request whose key starts with `fake-held` arrived.
    pub arrived: tokio::sync::Notify,
    /// The held request is answered once this is signalled.
    pub release: tokio::sync::Notify,
}

impl Upstream {
    pub fn sent(&self) -> Vec<Sent> {
        self.seen.lock().unwrap().clone()
    }

    pub fn keys(&self) -> Vec<String> {
        self.sent().into_iter().map(|s| s.key).collect()
    }

    pub fn clear(&self) {
        self.seen.lock().unwrap().clear();
    }
}

fn credential(req: &Request) -> String {
    let header = |name: &str| req.headers().get(name).and_then(|v| v.to_str().ok());
    header("x-api-key")
        .or_else(|| header("authorization").and_then(|v| v.strip_prefix("Bearer ")))
        .unwrap_or_default()
        .to_owned()
}

async fn record(State(upstream): State<Arc<Upstream>>, req: Request) -> Response {
    let key = credential(&req);
    let bytes = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let sent = Sent { key, body };
    let n = {
        let mut seen = upstream.seen.lock().unwrap();
        seen.push(sent.clone());
        seen.len() - 1
    };
    if sent.key.starts_with("fake-held") {
        upstream.arrived.notify_one();
        upstream.release.notified().await;
    }
    (upstream.script)(&sent, n)
}

/// A loopback upstream; `script` sees each request and how many came before it.
pub(super) async fn upstream(script: impl Fn(&Sent, usize) -> Response + Send + Sync + 'static) -> Arc<Upstream> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let upstream = Arc::new(Upstream {
        url,
        seen: Mutex::default(),
        script: Box::new(script),
        arrived: Default::default(),
        release: Default::default(),
    });
    let app = axum::Router::new().fallback(record).with_state(upstream.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    upstream
}

/// One `api-keys.claude` entry per key, named `c0`, `c1`, ... and tried in that order, each
/// serving [`MODEL`].
pub(super) fn claude(url: &str, keys: &[&str]) -> String {
    let entries: Vec<(&str, String)> = keys
        .iter()
        .map(|k| (*k, format!("            - name: {MODEL}\n")))
        .collect();
    claude_models(url, &entries)
}

/// [`claude`] with each key's own `models` list.
pub(super) fn claude_models(url: &str, entries: &[(&str, String)]) -> String {
    let order: Vec<String> = (0..entries.len()).map(|i| format!("c{i}")).collect();
    let mut text = format!(
        "routing:\n  providers:\n    order: [{}]\napi-keys:\n  claude:\n",
        order.join(", ")
    );
    for (i, (key, models)) in entries.iter().enumerate() {
        text.push_str(&format!(
            "    - name: c{i}\n      base-url: {url}\n      keys:\n        - api-key: {key}\n          models:\n{models}"
        ));
    }
    text
}

pub(super) struct Got {
    pub status: u16,
    pub headers: wreq::header::HeaderMap,
    pub text: String,
}

impl Got {
    pub fn header(&self, name: &str) -> &str {
        self.headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default()
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.text).unwrap_or_else(|_| panic!("not JSON ({}): {}", self.status, self.text))
    }
}

pub(super) async fn read(request: wreq::RequestBuilder) -> Got {
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let text = response.text().await.unwrap();
    Got { status, headers, text }
}

pub(super) async fn post(service: &Service, path: &str, body: &str) -> Got {
    read(post_request(service, path, body)).await
}

pub(super) fn post_request(service: &Service, path: &str, body: &str) -> wreq::RequestBuilder {
    wreq::Client::new()
        .post(format!("http://127.0.0.1:{}{path}", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .body(body.to_owned())
}

pub(super) async fn get(service: &Service, path: &str, headers: &[(&str, &str)]) -> Got {
    let mut request = wreq::Client::new().get(format!("http://127.0.0.1:{}{path}", service.port));
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    read(request).await
}

/// The Claude error envelope, whose `request_id` is the response's.
pub(super) fn claude_error(got: &Got, kind: &str) -> Value {
    let value = got.json();
    assert_eq!(value["type"], "error", "{}", got.text);
    assert_eq!(value["error"]["type"], kind, "{}", got.text);
    assert!(value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
    assert!(!got.header("request-id").is_empty());
    assert_eq!(
        value["request_id"].as_str(),
        Some(got.header("request-id")),
        "{}",
        got.text
    );
    value
}

pub(super) fn openai_error(got: &Got) -> Value {
    let value = got.json();
    let error = value["error"].as_object().expect("error object");
    assert!(error["message"].as_str().is_some_and(|m| !m.is_empty()), "{}", got.text);
    assert!(error["type"].as_str().is_some_and(|t| !t.is_empty()), "{}", got.text);
    assert_eq!(error.get("param"), Some(&Value::Null), "{}", got.text);
    let code = error.get("code").expect("nullable code");
    assert!(code.is_null() || code.is_string(), "{}", got.text);
    value
}
