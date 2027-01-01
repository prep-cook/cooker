//! What a Responses WebSocket client asks besides an answer: a warm-up and an interrupt.

use std::convert::Infallible;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::upstream_websocket::{EVENTS, turn};
use super::{CLIENT_KEY, OTHER_KEY, Service, attempts, number, upstreams};

/// The events of a held turn, up to its text delta.
const OPEN: usize = 4;
const ACCEPTED: &str = r#"{"type":"response.interrupt.accepted","response_id":"up_1"}"#;
const DISCARDED: &str = r#"{"type":"response.output_item.interrupted","item_id":"msg_1","output_index":0}"#;
const INTERRUPTED: &str = r#"{"type":"response.incomplete","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"incomplete","incomplete_details":{"reason":"interrupted"},"output":[],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}}}"#;
const WARMED: &str = r#"{"type":"response.completed","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"completed","output":[],"usage":{"input_tokens":0,"output_tokens":0,"total_tokens":0}}}"#;
/// Only a Codex upstream may leave the output of a completed response empty.
const NO_OUTPUT: &str = r#""store":false,"output":[]"#;
const OUTPUT: &str = r#""store":false,"output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[]}]}]"#;
const WARM_UP: [&str; 2] = [EVENTS[0], WARMED];

/// How the upstream takes a turn.
#[derive(Clone, Copy, PartialEq)]
enum Transport {
    Socket,
    /// The account allows a socket, and the upstream refuses the upgrade.
    Refused,
    Http,
}

struct Mock {
    transport: Transport,
    /// Every frame and every HTTP body the gateway sent; a body has no `type`.
    sent: Mutex<Vec<Value>>,
    /// Lets a held HTTP answer end.
    release: Notify,
}

impl Mock {
    fn sent(&self) -> Vec<Value> {
        self.sent.lock().unwrap().clone()
    }
}

/// Whether a turn stops at its text delta: its own input, the last item, says so.
fn held(request: &Value) -> bool {
    let last = request["input"].as_array().and_then(|items| items.last());
    last.is_some_and(|item| item.to_string().contains("held"))
}

fn sse(events: &[&str]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

async fn upstream(
    State(mock): State<Arc<Mock>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    body: Bytes,
) -> Response {
    if let Ok(upgrade) = upgrade {
        if mock.transport == Transport::Refused {
            return (StatusCode::UPGRADE_REQUIRED, "upgrade required").into_response();
        }
        return upgrade.on_upgrade(move |ws| serve(ws, mock));
    }
    let request: Value = serde_json::from_slice(&body).unwrap();
    let held = held(&request);
    mock.sent.lock().unwrap().push(request);
    let (first, rest) = (sse(&EVENTS[..OPEN]), sse(&EVENTS[OPEN..]).replace(NO_OUTPUT, OUTPUT));
    let rest = futures_util::stream::once(async move {
        if held {
            mock.release.notified().await;
        }
        Ok(rest)
    });
    let answer = futures_util::stream::iter([Ok::<_, Infallible>(first)]).chain(rest);
    ([("content-type", "text/event-stream")], Body::from_stream(answer)).into_response()
}

async fn serve(mut ws: WebSocket, mock: Arc<Mock>) {
    while let Some(Ok(Message::Text(frame))) = ws.recv().await {
        let frame: Value = serde_json::from_str(&frame).unwrap();
        mock.sent.lock().unwrap().push(frame.clone());
        let events: &[&str] = if frame["type"] == "response.interrupt" {
            &[ACCEPTED, DISCARDED, INTERRUPTED]
        } else if frame["generate"] == false {
            &WARM_UP
        } else if held(&frame) {
            &EVENTS[..OPEN]
        } else {
            &EVENTS
        };
        for event in events {
            if ws.send(Message::Text((*event).into())).await.is_err() {
                return;
            }
        }
    }
}

/// A Codex upstream.
async fn fixture(transport: Transport) -> (Arc<Mock>, Service) {
    let websockets = transport != Transport::Http;
    fixture_with(transport, |base| {
        format!(
            "api-keys:\n  codex:\n    - base-url: {base}\n      models: [{{name: gpt-5.4, alias: fast}}]\n      keys: [{{api-key: sk-fixture, websockets: {websockets}}}]\n"
        )
    })
    .await
}

/// The upstream that `entries` configure for its base URL. [`CLIENT_KEY`] has a limit of 30 tokens,
/// and each full turn uses 8.
async fn fixture_with(transport: Transport, entries: impl FnOnce(&str) -> String) -> (Arc<Mock>, Service) {
    let mock = Arc::new(Mock {
        transport,
        sent: Mutex::default(),
        release: Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(upstream).with_state(mock.clone());
    tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let entries = entries(&format!("http://{addr}/v1"));
    let mut service = Service::with_config_in(Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}, {OTHER_KEY}]}}\n{entries}",
        )
    })
    .managed();
    service.limit(CLIENT_KEY, 30);
    service.start();
    (mock, service)
}

async fn connect(service: &Service, key: &str) -> wreq::ws::WebSocket {
    wreq::Client::new()
        .websocket(format!("ws://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {key}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap()
}

async fn send(ws: &mut wreq::ws::WebSocket, frame: &Value) {
    ws.send(wreq::ws::message::Message::text(frame.to_string()))
        .await
        .unwrap();
}

/// The frames up to the first of type `kind`, which is the last one returned.
async fn read_to(ws: &mut wreq::ws::WebSocket, kind: &str) -> Vec<Value> {
    let mut frames: Vec<Value> = Vec::new();
    tokio::time::timeout(Duration::from_secs(8), async {
        while frames.last().is_none_or(|frame| frame["type"] != kind) {
            let frame = ws.next().await.expect("an open socket").unwrap();
            frames.push(serde_json::from_str(frame.to_text().unwrap()).unwrap());
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind}"));
    frames
}

/// The types of `frames` without their common prefix.
fn kinds(frames: &[Value]) -> Vec<&str> {
    frames
        .iter()
        .map(|frame| frame["type"].as_str().unwrap().strip_prefix("response.").unwrap())
        .collect()
}

fn create(input: &str, previous: Option<&str>) -> Value {
    let mut frame = json!({"type":"response.create","model":"fast","input":input,"store":false});
    if let Some(previous) = previous {
        frame["previous_response_id"] = json!(previous);
    }
    frame
}

/// Warms up, then asks a question that continues the warm-up. What the upstream got of both; the
/// `records` are the status and charge of each attempt.
async fn warm_up((mock, mut service): (Arc<Mock>, Service), records: &[(u64, u64)]) -> Vec<Value> {
    let mut ws = connect(&service, CLIENT_KEY).await;
    let mut frame = create("prepared context", None);
    frame["generate"] = json!(false);
    send(&mut ws, &frame).await;
    let frames = read_to(&mut ws, "response.completed").await;
    assert_eq!(kinds(&frames), ["created", "completed"]);
    let (created, completed) = (&frames[0]["response"], &frames[1]["response"]);
    assert_eq!(created["id"], completed["id"]);
    assert_eq!(completed["status"], "completed");
    assert_eq!(completed["output"], json!([]));
    assert_eq!(completed["usage"]["total_tokens"], 0);
    turn(&mut ws, create("a question", completed["id"].as_str())).await;
    drop(ws);
    service.wait_remaining(22);
    assert!(service.terminate().success());
    assert_eq!(service.saved_remaining(), 22, "only the question's 8 tokens settle");
    let lines = attempts(&service, records.len());
    let recorded: Vec<_> = lines
        .iter()
        .map(|line| (number(line, "status"), number(line, "charged")))
        .collect();
    assert_eq!(recorded, records, "{lines:?}");
    let sent = mock.sent();
    let input = sent.last().unwrap().to_string();
    for part in ["prepared context", "a question"] {
        assert!(input.contains(part), "missing {part}: {input}");
    }
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_over_an_http_upstream_is_answered_without_it() {
    assert_eq!(warm_up(fixture(Transport::Http).await, &[(200, 8)]).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_over_an_openai_compatible_upstream_is_answered_without_it() {
    let fixture = fixture_with(Transport::Http, |base| {
        upstreams(&[format!(
            "    - name: up-a\n      base-url: {base}\n      models: [{{name: gpt-5.4, alias: fast}}]\n      keys: [{{api-key: sk-fixture}}]\n"
        )])
    });
    assert_eq!(warm_up(fixture.await, &[(200, 8)]).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_whose_upstream_refuses_the_socket_asks_for_no_answer() {
    let records = [(426, 0), (200, 8)];
    assert_eq!(warm_up(fixture(Transport::Refused).await, &records).await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_up_reaches_an_upstream_socket() {
    let sent = warm_up(fixture(Transport::Socket).await, &[(200, 0), (200, 8)]).await;
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["generate"], false);
}

fn interrupt(id: &str) -> Value {
    json!({"type":"response.interrupt","response_id":id,"mode":"discard_partial_items"})
}

async fn assert_refused(ws: &mut wreq::ws::WebSocket, id: &str) {
    send(ws, &interrupt(id)).await;
    let refused = read_to(ws, "error").await.pop().unwrap();
    assert_eq!(refused["status"], 400, "{refused}");
    assert!(refused.to_string().contains("no response in flight"), "{refused}");
}

/// Interrupts a turn after its text delta; the socket then continues the turn before it.
async fn interrupted(transport: Transport) -> Vec<Value> {
    let (mock, mut service) = fixture(transport).await;
    let mut ws = connect(&service, CLIENT_KEY).await;
    let first = turn(&mut ws, create("first question", None)).await;
    send(&mut ws, &create("held question", Some(&first))).await;
    let mut frames = read_to(&mut ws, "response.output_text.delta").await;
    // An empty delta opens the text.
    frames.extend(read_to(&mut ws, "response.output_text.delta").await);
    assert_eq!(frames[0]["type"], "response.created");
    let id = frames[0]["response"]["id"].as_str().unwrap();

    // Neither another response's ID nor another key's socket stops the turn.
    assert_refused(&mut ws, &first).await;
    assert_refused(&mut connect(&service, OTHER_KEY).await, id).await;

    send(&mut ws, &interrupt(id)).await;
    let ended = read_to(&mut ws, "response.incomplete").await.pop().unwrap();
    let response = &ended["response"];
    assert_eq!(response["id"], id);
    assert_eq!(response["status"], "incomplete");
    assert_eq!(response["incomplete_details"]["reason"], "interrupted");
    let last = frames.last().unwrap()["sequence_number"].as_u64().unwrap();
    assert_eq!(ended["sequence_number"], last + 1);
    assert_refused(&mut ws, id).await;

    // An HTTP upstream has no interrupt: its answer is read on for the usage.
    mock.release.notify_one();
    turn(&mut ws, create("last question", Some(&first))).await;
    drop(ws);
    service.wait_remaining(6);
    assert!(service.terminate().success());
    assert_eq!(
        service.saved_remaining(),
        6,
        "each of the three turns settles its 8 tokens once"
    );
    let sent = mock.sent();
    let input = sent.last().unwrap()["input"].to_string();
    assert!(
        input.contains("first question") && !input.contains("held question"),
        "{input}"
    );
    sent
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_the_running_turn_and_keeps_the_socket() {
    let sent = interrupted(Transport::Socket).await;
    assert_eq!(kinds(&sent), ["create", "create", "interrupt", "create"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_ends_a_turn_over_an_http_upstream() {
    assert_eq!(interrupted(Transport::Http).await.len(), 3);
}
