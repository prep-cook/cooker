//! Upstream WebSocket: Codex turn and 426 vectors.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt as _;
use serde_json::{Value, json};

use super::service::field;
use super::{CLIENT_KEY, Service};

pub(super) const EVENTS: [&str; 8] = [
    r#"{"type":"response.created","sequence_number":0,"response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"in_progress","output":[]}}"#,
    r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","status":"in_progress","role":"assistant","content":[]}}"#,
    r#"{"type":"response.content_part.added","item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":""}}"#,
    r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hi"}"#,
    r#"{"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"hi"}"#,
    r#"{"type":"response.content_part.done","item_id":"msg_1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"hi","annotations":[]}}"#,
    r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hi","annotations":[]}]}}"#,
    r#"{"type":"response.completed","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.4","status":"completed","store":false,"output":[],"usage":{"input_tokens":7,"output_tokens":1,"total_tokens":8}}}"#,
];

struct Mock {
    provider: &'static str,
    model: &'static str,
    reject_upgrade: bool,
    seen: Mutex<Vec<Seen>>,
}

#[derive(Debug)]
enum Seen {
    Upgrade,
    Socket(Value),
    Http(Value),
}

async fn upstream(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
    body: Bytes,
) -> Response {
    assert_eq!(headers["authorization"], format!("Bearer sk-fixture-{}", mock.provider));
    if let Ok(upgrade) = upgrade {
        mock.seen.lock().unwrap().push(Seen::Upgrade);
        if mock.reject_upgrade {
            return (StatusCode::UPGRADE_REQUIRED, "upgrade required").into_response();
        }
        return upgrade
            .on_upgrade(move |mut ws| async move {
                while let Some(Ok(Message::Text(frame))) = ws.recv().await {
                    let body = serde_json::from_str(frame.as_str()).unwrap();
                    mock.seen.lock().unwrap().push(Seen::Socket(body));
                    for event in EVENTS {
                        let event = event.replace("gpt-5.4", mock.model);
                        if ws.send(Message::Text(event.into())).await.is_err() {
                            return;
                        }
                    }
                }
            })
            .into_response();
    }
    mock.seen
        .lock()
        .unwrap()
        .push(Seen::Http(serde_json::from_slice(&body).unwrap()));
    let sse: String = EVENTS
        .iter()
        .map(|event| format!("data: {}\n\n", event.replace("gpt-5.4", mock.model)))
        .collect();
    ([("content-type", "text/event-stream")], sse).into_response()
}

async fn fixture(provider: &'static str, model: &'static str, reject_upgrade: bool) -> (Arc<Mock>, Service) {
    let mock = Arc::new(Mock {
        provider,
        model,
        reject_upgrade,
        seen: Mutex::default(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = axum::Router::new()
        .route("/v1/responses", axum::routing::any(upstream))
        .with_state(mock.clone());
    tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
    let mut service = Service::with_config_in(Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: dummy-ws-management}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  {provider}:\n    - base-url: http://{addr}/v1\n      models: [{{name: {model}, alias: fast}}]\n      keys: [{{api-key: sk-fixture-{provider}, websockets: true}}]\n",
        )
    });
    service.limit(CLIENT_KEY, 30);
    service.start();
    (mock, service)
}

pub(super) async fn socket(port: u16) -> wreq::ws::WebSocket {
    wreq::Client::new()
        .websocket(format!("ws://127.0.0.1:{port}/v1/responses"))
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap()
}

pub(super) async fn turn(ws: &mut wreq::ws::WebSocket, body: Value) -> String {
    ws.send(wreq::ws::message::Message::text(body.to_string()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut delta = false;
        while let Some(frame) = ws.next().await {
            let frame = frame.unwrap();
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            match value["type"].as_str().unwrap() {
                "response.output_text.delta" => delta |= value["delta"] == "hi",
                "response.completed" => {
                    assert!(delta);
                    return value["response"]["id"].as_str().unwrap().to_owned();
                }
                "error" | "response.failed" => panic!("turn failed: {value}"),
                _ => {}
            }
        }
        panic!("socket ended before the turn completed");
    })
    .await
    .unwrap()
}

async fn two_turns(provider: &'static str, model: &'static str, reject_upgrade: bool) {
    let (mock, mut service) = fixture(provider, model, reject_upgrade).await;
    let mut ws = socket(service.port).await;
    let id = turn(
        &mut ws,
        json!({"type":"response.create","model":"fast","input":"first question","store":false}),
    )
    .await;
    {
        let seen = mock.seen.lock().unwrap();
        assert!(
            matches!(seen.first(), Some(Seen::Upgrade)),
            "expected a real upstream upgrade before any send: {seen:?}"
        );
    }
    let next = turn(&mut ws, json!({"type":"response.create","model":"fast","input":"second question","store":false,"previous_response_id":id})).await;
    assert_ne!(id, next);
    ws.close(1000, "").await.unwrap();
    service.wait_remaining(14);
    assert!(service.terminate().success());
    assert_eq!(
        service.saved_remaining(),
        14,
        "only the two actual 8-token turns settle"
    );
    let seen = mock.seen.lock().unwrap();
    let (first, second) = match (seen.as_slice(), reject_upgrade) {
        ([Seen::Upgrade, Seen::Socket(first), Seen::Socket(second)], false) => (first, second),
        ([Seen::Upgrade, Seen::Http(first), Seen::Upgrade, Seen::Http(second)], true) => (first, second),
        _ => panic!("unexpected upstream transports: {seen:?}"),
    };
    for body in [first, second] {
        assert_eq!(body["model"], model);
        assert_eq!(body["store"], false);
        assert!(body.get("previous_response_id").is_none());
    }
    let input = second["input"].to_string();
    for part in ["first question", "hi", "second question"] {
        assert!(input.contains(part), "missing {part} from full history: {input}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_turns_reuse_the_upstream_socket_and_send_full_history() {
    two_turns("codex", "gpt-5.4", false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_426_falls_back_within_each_attempt() {
    two_turns("codex", "gpt-5.4", true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xai_turns_reuse_the_upstream_socket_without_a_native_reference() {
    two_turns("xai", "grok-4", false).await;
}

/// A turn without a session of the client's is named by the connection's, over either
/// upstream transport.
async fn check_codex_turn_records(reject_upgrade: bool) {
    let (_mock, service) = fixture("codex", "gpt-5.4", reject_upgrade).await;
    let mut ws = socket(service.port).await;
    let create = json!({"type":"response.create","model":"fast","input":"hi","store":false});
    turn(&mut ws, create.clone()).await;
    turn(&mut ws, create).await;
    let url = format!("http://127.0.0.1:{}/admin/v0/usage/queue/drain?count=10", service.port);
    let records = tokio::time::timeout(Duration::from_secs(8), async {
        let mut records: Vec<Value> = Vec::new();
        loop {
            let reply = wreq::Client::new()
                .post(&url)
                .header("authorization", "Bearer dummy-ws-management")
                .send()
                .await
                .unwrap();
            let mut answer: Value = serde_json::from_str(&reply.text().await.unwrap()).unwrap();
            records.extend(serde_json::from_value::<Vec<Value>>(answer["records"].take()).unwrap());
            if records.len() >= 2 {
                return records;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let record = &records[0];
    assert_eq!(record["session_source"], "execution", "{reject_upgrade}: {record}");
    assert!(record["session_id"].is_string(), "{reject_upgrade}: {record}");
    // Both turns are named by the upgrade, whose access log line shows the id's end.
    let id = record["request_id"].as_str().unwrap();
    assert_eq!(records[1]["request_id"], id, "{records:?}");
    assert_eq!(id.len(), 36, "{record}");
    let shown = format!("[{}]", &id[28..]);
    assert!(
        service
            .log()
            .lines()
            .any(|line| line.contains(&shown) && line.contains("\"/v1/responses\"")),
        "{id} not logged:\n{}",
        service.log()
    );
    // The fourth turn spends the quota of 30; the refusal of the fifth names the upgrade too.
    let create = json!({"type":"response.create","model":"fast","input":"hi","store":false});
    turn(&mut ws, create.clone()).await;
    turn(&mut ws, create.clone()).await;
    service.wait_remaining(0);
    let create = wreq::ws::message::Message::text(create.to_string());
    ws.send(create).await.unwrap();
    ws.next().await.unwrap().unwrap();
    let lines = service.wait_lines("demo", 5);
    let refused = lines.iter().find(|line| line.contains("refused=")).unwrap();
    assert_eq!(field(refused, "request_id").as_deref(), Some(id), "{refused}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_websocket_turn_records_name_the_connection() {
    check_codex_turn_records(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_http_turn_records_name_the_connection() {
    check_codex_turn_records(true).await;
}
