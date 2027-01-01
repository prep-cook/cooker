//! A Responses WebSocket client that leaves mid-turn: its upstream is read on for the usage.

use std::convert::Infallible;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::response::{IntoResponse as _, Response};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::upstream_websocket::{EVENTS, socket, turn};
use super::{CLIENT_KEY, Service};

const WAIT: Duration = Duration::from_secs(8);
/// The events of a turn up to its text delta, whose item is still open.
const OPEN: usize = 4;
const COMPLETED: &str = EVENTS[EVENTS.len() - 1];
const ACCEPTED: &str = r#"{"type":"response.interrupt.accepted","response_id":"up_1"}"#;
const DISCARDED: &str = r#"{"type":"response.output_item.interrupted","item_id":"msg_1","output_index":0}"#;
const INCOMPLETE: &str = r#"{"type":"response.incomplete","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"incomplete","incomplete_details":{"reason":"interrupted"},"output":[],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}}}"#;

const COUNTED: &str = r#"{"type":"response.in_progress","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"in_progress","output":[],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}}}"#;
const UNCOUNTED: &str = r#"{"type":"response.incomplete","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"incomplete","incomplete_details":{"reason":"interrupted"},"output":[],"usage":null}}"#;
const CLAUDE: [&str; 6] = [
    r#"{"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":7,"output_tokens":0}}}"#,
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
    r#"{"type":"content_block_stop","index":0}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}"#,
    r#"{"type":"message_stop"}"#,
];
const GEMINI: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP","index":0}],"usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":1,"totalTokenCount":8},"modelVersion":"gemini-2.5-flash","responseId":"r1"}"#;

/// What the first upstream turn sends. Every later turn gets all of `EVENTS` at once.
#[derive(Clone, Copy, Default)]
struct Script {
    /// The upgrade, or the answer to an HTTP request, waits for the test.
    held: bool,
    /// The answer to an HTTP request; `released` follows it once the test says so.
    answer: &'static [&'static str],
    created: &'static [&'static str],
    released: &'static [&'static str],
    interrupted: &'static [&'static str],
}

struct Mock {
    model: &'static str,
    script: Script,
    /// A request reached the mock.
    requested: Notify,
    release: Notify,
    /// The type of every frame the gateway sent, one list per upstream socket or HTTP request.
    sockets: Mutex<Vec<Vec<String>>>,
    closed: Notify,
}

async fn upstream(
    State(mock): State<Arc<Mock>>,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    if mock.script.held {
        mock.requested.notify_one();
        mock.release.notified().await;
    }
    match upgrade {
        Ok(upgrade) => upgrade.on_upgrade(move |ws| serve(ws, mock)),
        Err(_) => {
            mock.sockets.lock().unwrap().push(vec!["POST".to_owned()]);
            let first = futures_util::stream::iter([Ok::<_, Infallible>(sse(mock.script.answer))]);
            let rest = futures_util::stream::once(async move {
                if !mock.script.released.is_empty() {
                    mock.release.notified().await;
                }
                Ok(sse(mock.script.released))
            });
            let body = axum::body::Body::from_stream(first.chain(rest));
            ([("content-type", "text/event-stream")], body).into_response()
        }
    }
}

fn sse(events: &[&str]) -> String {
    let event = |event: &&str| {
        let kind = serde_json::from_str::<Value>(event).unwrap()["type"].clone();
        let name = kind.as_str().map(|kind| format!("event: {kind}\n"));
        format!("{}data: {event}\n\n", name.unwrap_or_default())
    };
    events.iter().map(event).collect()
}

async fn serve(mut ws: WebSocket, mock: Arc<Mock>) {
    let socket = {
        let mut sockets = mock.sockets.lock().unwrap();
        sockets.push(Vec::new());
        sockets.len() - 1
    };
    let mut released = false;
    loop {
        let frame = tokio::select! {
            frame = ws.recv() => frame,
            () = mock.release.notified(), if socket == 0 && !released => {
                released = true;
                send(&mut ws, &mock, mock.script.released).await;
                continue;
            }
        };
        let Some(Ok(Message::Text(frame))) = frame else { break };
        let frame: Value = serde_json::from_str(&frame).unwrap();
        let kind = frame["type"].as_str().unwrap().to_owned();
        mock.sockets.lock().unwrap()[socket].push(kind.clone());
        match kind.as_str() {
            "response.create" if socket == 0 => {
                mock.requested.notify_one();
                send(&mut ws, &mock, mock.script.created).await;
            }
            "response.create" => send(&mut ws, &mock, &EVENTS).await,
            "response.interrupt" => {
                assert_eq!(frame["response_id"], "up_1");
                send(&mut ws, &mock, mock.script.interrupted).await;
            }
            _ => {}
        }
    }
    mock.closed.notify_one();
}

async fn send(ws: &mut WebSocket, mock: &Mock, events: &[&str]) {
    for event in events {
        let _ = ws
            .send(Message::Text(event.replace("gpt-5.4", mock.model).into()))
            .await;
    }
}

async fn fixture(provider: &str, model: &'static str, websockets: bool, script: Script) -> (Arc<Mock>, Service) {
    let mock = Arc::new(Mock {
        model,
        script,
        requested: Notify::new(),
        release: Notify::new(),
        sockets: Mutex::default(),
        closed: Notify::new(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new().fallback(upstream).with_state(mock.clone());
    tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let (path, key) = match provider {
        "claude" | "gemini" => ("", String::new()),
        _ => ("/v1", format!(", websockets: {websockets}")),
    };
    let mut service = Service::with_config_in(Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  {provider}:\n    - base-url: http://{addr}{path}\n      models: [{{name: {model}, alias: fast}}]\n      keys: [{{api-key: sk-fixture{key}}}]\n",
        )
    })
    .managed();
    service.limit(CLIENT_KEY, 30);
    service.start();
    (mock, service)
}

fn create() -> Value {
    json!({"type":"response.create","model":"fast","input":"hi","store":false})
}

/// The next frame of type `kind`.
async fn read_to(ws: &mut wreq::ws::WebSocket, kind: &str) -> Value {
    tokio::time::timeout(WAIT, async {
        while let Some(frame) = ws.next().await {
            let frame: Value = serde_json::from_str(frame.unwrap().to_text().unwrap()).unwrap();
            if frame["type"] == kind
                || (kind == "failure" && matches!(frame["type"].as_str(), Some("error" | "response.failed")))
            {
                return frame;
            }
        }
        panic!("the socket ended before {kind}");
    })
    .await
    .unwrap()
}

/// A client leaves after the frame of type `seen`, or once the upstream has its request, and
/// the gateway notices.
async fn leave(mock: &Mock, service: &Service, seen: Option<&str>) {
    let mut ws = socket(service.port).await;
    let mut create = create();
    if mock.model.starts_with("claude") {
        create["max_output_tokens"] = json!(64);
    }
    ws.send(wreq::ws::message::Message::text(create.to_string()))
        .await
        .unwrap();
    match seen {
        Some(kind) => drop(read_to(&mut ws, kind).await),
        None => tokio::time::timeout(WAIT, mock.requested.notified())
            .await
            .unwrap_or_else(|_| panic!("no request: {}", service.log())),
    }
    drop(ws);
    let deadline = Instant::now() + WAIT;
    while !service.log().contains("responses_ws_end") {
        assert!(Instant::now() < deadline, "{}", service.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // The log line precedes the attempt's own reaction to the cancel.
    tokio::time::sleep(Duration::from_millis(100)).await;
}

async fn charged_once(mock: &Mock, service: &mut Service, sent: &[&str]) {
    service.wait_remaining(22);
    tokio::time::timeout(WAIT, mock.closed.notified())
        .await
        .expect("the drained socket closes");
    assert!(service.terminate().success());
    assert_eq!(service.saved_remaining(), 22, "the 8 reported tokens settle once");
    assert_eq!(*mock.sockets.lock().unwrap(), [sent]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_settles_usage_reported_after_its_client_left() {
    let script = Script {
        created: &EVENTS[..OPEN],
        interrupted: &EVENTS[OPEN..],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    leave(&mock, &service, Some("response.output_text.delta")).await;
    charged_once(&mock, &mut service, &["response.create", "response.interrupt"]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_xai_turn_settles_usage_reported_after_its_client_left() {
    let script = Script {
        created: &EVENTS[..OPEN],
        released: &EVENTS[OPEN..],
        ..Script::default()
    };
    let (mock, mut service) = fixture("xai", "grok-4", true, script).await;
    leave(&mock, &service, Some("response.output_text.delta")).await;
    mock.release.notify_one();
    charged_once(&mock, &mut service, &["response.create"]).await;
}

/// The interrupt discards the open text item, which never closes. Its usage settles and the
/// credential serves the next client.
async fn interrupted_item(created: &'static [&'static str], interrupted: &'static [&'static str]) {
    let script = Script {
        created,
        interrupted,
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    leave(&mock, &service, Some("response.output_text.delta")).await;
    service.wait_remaining(22);
    let mut ws = socket(service.port).await;
    turn(&mut ws, create()).await;
    drop(ws);
    service.wait_remaining(14);
    assert!(service.terminate().success());
    assert_eq!(
        service.saved_remaining(),
        14,
        "each turn's 8 reported tokens settle once"
    );
    assert_eq!(
        *mock.sockets.lock().unwrap(),
        [&["response.create", "response.interrupt"][..], &["response.create"]]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_open_item_settles_the_completed_usage() {
    interrupted_item(&EVENTS[..OPEN], &[ACCEPTED, DISCARDED, COMPLETED]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_open_item_settles_the_incomplete_usage() {
    interrupted_item(&EVENTS[..OPEN], &[ACCEPTED, DISCARDED, INCOMPLETE]).await;
}

/// A terminal event without counts leaves those reported before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupted_open_item_settles_usage_reported_before_a_null() {
    const CREATED: [&str; OPEN + 1] = [EVENTS[0], COUNTED, EVENTS[1], EVENTS[2], EVENTS[3]];
    interrupted_item(&CREATED, &[ACCEPTED, DISCARDED, UNCOUNTED]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_interrupt_without_an_open_item_settles_usage_reported_before_a_null() {
    const CREATED: [&str; EVENTS.len()] = [
        EVENTS[0], COUNTED, EVENTS[1], EVENTS[2], EVENTS[3], EVENTS[4], EVENTS[5], EVENTS[6],
    ];
    interrupted_item(&CREATED, &[ACCEPTED, UNCOUNTED]).await;
}

/// The whole error of a response that upstream ends with an item open. It carries no usage.
fn assert_truncated(mut failed: Value) {
    let id = failed["response"]["id"].take();
    assert!(id.as_str().unwrap().starts_with("resp_"), "{id}");
    assert_eq!(
        failed,
        json!({"type": "response.failed", "sequence_number": 5, "response": {
            "id": null, "object": "response", "created_at": 1, "model": "gpt-5.4", "status": "failed",
            "output": [{"type": "message", "id": "msg_1", "status": "in_progress", "role": "assistant",
                "content": [{"type": "output_text", "text": "hi", "annotations": []}]}],
            "parallel_tool_calls": true, "tool_choice": "auto", "tools": [], "instructions": null,
            "error": {"code": "server_error", "message": "Response failed"},
            "access_programs": null, "incomplete_details": null, "metadata": null,
            "temperature": 1.0, "top_p": 1.0
        }})
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_http_clients_truncated_response_fails_uncharged() {
    let script = Script {
        answer: &EVENTS[..OPEN],
        released: &[COMPLETED],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", false, script).await;
    let reply = wreq::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("content-type", "application/json")
        .body(json!({"model":"fast","input":"hi","store":false,"stream":true}).to_string())
        .send()
        .await
        .unwrap();
    mock.release.notify_one();
    let body = reply.text().await.unwrap();
    let failed = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "response.failed")
        .unwrap_or_else(|| panic!("{body}"));
    assert_truncated(failed);
    assert_eq!(service.remaining(), 30);
    assert!(service.terminate().success());
}

/// A connected client still gets the error of a response that ends with an item open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_connected_socket_clients_truncated_response_fails_uncharged() {
    let script = Script {
        created: &EVENTS[..OPEN],
        released: &[COMPLETED],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    let mut ws = socket(service.port).await;
    ws.send(wreq::ws::message::Message::text(create().to_string()))
        .await
        .unwrap();
    read_to(&mut ws, "response.output_text.delta").await;
    mock.release.notify_one();
    let failed = read_to(&mut ws, "response.failed").await;
    assert_truncated(failed);
    drop(ws);
    assert_eq!(service.remaining(), 30);
    assert!(service.terminate().success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_left_before_its_response_id_is_interrupted_when_it_arrives() {
    let script = Script {
        released: &EVENTS[..1],
        interrupted: &[ACCEPTED, COMPLETED],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    leave(&mock, &service, None).await;
    mock.release.notify_one();
    charged_once(&mock, &mut service, &["response.create", "response.interrupt"]).await;
}

/// The client of a turn over an HTTP upstream leaves before the answer's headers.
async fn left_before_the_answer(provider: &str, model: &'static str, answer: &'static [&'static str]) {
    let script = Script {
        held: true,
        answer,
        ..Script::default()
    };
    let (mock, mut service) = fixture(provider, model, false, script).await;
    leave(&mock, &service, None).await;
    mock.release.notify_one();
    service.wait_remaining(22);
    assert!(service.terminate().success());
    assert_eq!(service.saved_remaining(), 22, "the 8 reported tokens settle once");
    assert_eq!(*mock.sockets.lock().unwrap(), [["POST"]]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_codex_turn_over_http_settles_when_its_client_left_before_the_answer() {
    left_before_the_answer("codex", "gpt-5.4", &EVENTS).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claude_turn_settles_when_its_client_left_before_the_answer() {
    left_before_the_answer("claude", "claude-sonnet-4-5-20250929", &CLAUDE).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gemini_turn_settles_when_its_client_left_before_the_answer() {
    left_before_the_answer("gemini", "gemini-2.5-flash", &[GEMINI]).await;
}

/// A control: the turn was never sent before the drain existed either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_left_while_its_socket_is_dialed_is_never_sent() {
    let script = Script {
        held: true,
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    leave(&mock, &service, None).await;
    mock.release.notify_one();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(service.terminate().success());
    assert_eq!(service.saved_remaining(), 30);
    assert!(mock.sockets.lock().unwrap().concat().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_does_not_wait_for_a_departed_clients_turn() {
    let script = Script {
        created: &EVENTS[..OPEN],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    leave(&mock, &service, Some("response.output_text.delta")).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), mock.closed.notified())
            .await
            .is_err(),
        "the turn is still read"
    );
    let started = Instant::now();
    assert!(service.terminate().success());
    assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    assert_eq!(service.saved_remaining(), 30);
}

const POLICY_REFUSAL: &str = r#"{"type":"error","status":400,"error":{"type":"invalid_request_error","code":"cyber_policy","message":"The test policy refused this request.","param":"input","request_id":"req_hidden"}}"#;
const PROMPT_REFUSAL: &str = r#"{"type":"response.failed","response":{"id":"up_1","status":"failed","output":[],"error":{"type":"invalid_request_error","code":"invalid_prompt","message":"The test prompt was invalid.","param":"input"}}}"#;
const RATE_LIMIT: &str = r#"{"type":"error","status":429,"error":{"type":"rate_limit_error","code":"rate_limit_exceeded","message":"private rate account"}}"#;
const SERVICE_ERROR: &str = r#"{"type":"response.failed","response":{"id":"up_1","status":"failed","output":[],"error":{"status":500,"type":"server_error","code":"server_error","message":"private service account"}}}"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_socket_refusal_after_created_keeps_its_reason() {
    let script = Script {
        created: &EVENTS[..1],
        released: &[POLICY_REFUSAL],
        ..Script::default()
    };
    let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
    let mut ws = socket(service.port).await;
    ws.send(wreq::ws::message::Message::text(create().to_string()))
        .await
        .unwrap();
    let created = read_to(&mut ws, "response.created").await;
    assert_ne!(created["response"]["id"], "up_1");
    mock.release.notify_one();
    let error = read_to(&mut ws, "failure").await;
    assert_eq!(
        error,
        json!({"type":"error","sequence_number":1,"code":"cyber_policy",
        "message":"The test policy refused this request.","param":"input"})
    );
    let failed = read_to(&mut ws, "response.failed").await;
    assert_eq!(
        failed["response"]["error"],
        json!({"code":"cyber_policy","message":"The test policy refused this request."})
    );
    assert_failure_log(
        &service,
        400,
        "cyber_policy",
        "invalid_request_error",
        "The test policy refused",
    );
    drop(ws);
    assert!(service.terminate().success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_socket_failure_after_text_only_explains_request_faults() {
    for (status, released, log_code, kind, message) in [
        (
            400,
            &[PROMPT_REFUSAL][..],
            "invalid_prompt",
            "invalid_request_error",
            "The test prompt was invalid.",
        ),
        (
            429,
            &[RATE_LIMIT][..],
            "rate_limit_exceeded",
            "rate_limit_error",
            "private rate account",
        ),
        (
            500,
            &[SERVICE_ERROR][..],
            "server_error",
            "server_error",
            "private service account",
        ),
    ] {
        let script = Script {
            created: &EVENTS[..OPEN],
            released,
            ..Script::default()
        };
        let (mock, mut service) = fixture("codex", "gpt-5.4", true, script).await;
        let mut ws = socket(service.port).await;
        ws.send(wreq::ws::message::Message::text(create().to_string()))
            .await
            .unwrap();
        let mut delta = read_to(&mut ws, "response.output_text.delta").await;
        if delta["delta"] == "" {
            delta = read_to(&mut ws, "response.output_text.delta").await;
        }
        assert_eq!(delta["delta"], "hi");
        mock.release.notify_one();
        let terminal = read_to(&mut ws, "failure").await;
        let failed = if status == 400 {
            assert_eq!(terminal["type"], "error", "{terminal}");
            assert_eq!(terminal["code"], log_code);
            assert_eq!(terminal["message"], message);
            assert_eq!(terminal["param"], "input");
            read_to(&mut ws, "response.failed").await
        } else {
            assert_eq!(terminal["type"], "response.failed", "{terminal}");
            terminal
        };
        let expected = if status == 400 {
            json!({"code":log_code,"message":message})
        } else {
            json!({"code":"server_error","message":"Response failed"})
        };
        assert_eq!(failed["response"]["error"], expected);
        assert_ne!(failed["response"]["id"], "up_1");
        assert_failure_log(&service, status, log_code, kind, message);
        drop(ws);
        assert!(service.terminate().success());
    }
}

fn assert_failure_log(service: &Service, status: u16, code: &str, kind: &str, message: &str) {
    let lines = service.wait_lines("demo route=", 1);
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line = &lines[0];
    assert!(line.starts_with("cooker: request "), "{line}");
    assert!(line.contains(&format!(" status={status} ")), "{line}");
    assert!(
        line.ends_with(&format!(" upstream_code={code} upstream_type={kind}")),
        "{line}"
    );
    assert!(!line.contains(message), "{line}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_stream_refusal_in_a_buffered_http_answer_keeps_openai_fields() {
    let script = Script {
        answer: &[EVENTS[0], PROMPT_REFUSAL],
        ..Script::default()
    };
    let (_, mut service) = fixture("codex", "gpt-5.4", false, script).await;
    let reply = wreq::Client::new()
        .post(format!("http://127.0.0.1:{}/v1/responses", service.port))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("content-type", "application/json")
        .body(r#"{"model":"fast","input":"hi","store":false}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(reply.status().as_u16(), 400);
    let value: Value = serde_json::from_str(&reply.text().await.unwrap()).unwrap();
    assert_eq!(
        value,
        json!({"error": {"code":"invalid_prompt","type":"invalid_request_error",
        "param":"input","message":"The test prompt was invalid."}})
    );
    assert!(service.terminate().success());
}
