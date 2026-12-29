use std::net::SocketAddr;

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::stream_upstream::{Reply, StreamUpstream};
use super::websocket_drain::connect;
use super::{Duration, serving};

const WAIT: Duration = Duration::from_secs(10);

fn upstream(details: Value, last: Value) -> Reply {
    let events = refusal_events(details, last);
    Reply::sse(
        events
            .iter()
            .map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap()))
            .collect::<String>(),
    )
}

fn refusal_events(details: Value, last: Value) -> [Value; 3] {
    [
        json!({"type":"message_start","message":{"id":"msg_up","type":"message","role":"assistant",
            "model":"claude-sonnet-4-5-20250929","content":[],"usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"message_delta","delta":{"stop_reason":"refusal","stop_details":details},
            "usage":{"output_tokens":1}}),
        last,
    ]
}

async fn gateway(url: &str) -> (SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (_, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{base-url: '{url}', keys: [{{api-key: sk-up}}], models: [{{name: claude-sonnet-4-5-20250929, alias: fast}}]}}\n"
    )).await;
    (addr, server)
}

async fn post(addr: SocketAddr, stream: bool) -> wreq::Response {
    wreq::Client::new()
        .post(format!("http://{addr}/v1/responses"))
        .bearer_auth("demo-key")
        .json(&json!({"model":"fast","input":"hi","stream":stream,"store":false}))
        .timeout(WAIT)
        .send()
        .await
        .unwrap()
}

async fn response_text(response: wreq::Response) -> String {
    assert_eq!(response.status().as_u16(), 200);
    response.text().await.unwrap()
}

fn events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

fn assert_refusal(response: &Value, error: Value) {
    assert_eq!(response["status"], "incomplete");
    assert_eq!(response["incomplete_details"], json!({"reason":"content_filter"}));
    assert_eq!(response["usage"]["input_tokens"], 3);
    assert_eq!(response["usage"]["output_tokens"], 1);
    assert_eq!(response["error"], error);
}

#[tokio::test]
async fn audio_refusal_sse_preserves_redacted_category_and_explanation() {
    let up = StreamUpstream::start([upstream(
        json!({"category":" access_token=fixture-one ","explanation":" Blocked; Bearer fixture-two "}),
        json!({"type":"message_stop"}),
    )])
    .await;
    let (addr, server) = gateway(&up.url()).await;
    let frames = events(&response_text(post(addr, true).await).await);
    assert_eq!(
        frames.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(),
        ["response.created", "response.in_progress", "response.incomplete"]
    );
    assert_eq!(frames[0]["response"]["error"], Value::Null);
    assert_refusal(
        &frames[2]["response"],
        json!({"code":"access_token=[REDACTED]","message":"Blocked; Bearer [REDACTED]"}),
    );
    server.abort();
}

#[tokio::test]
async fn audio_refusal_buffered_response_defaults_the_message_and_ignores_empty_details() {
    let last = json!({"type":"message_stop"});
    let up = StreamUpstream::start([
        upstream(json!({"category":" policy "}), last.clone()),
        upstream(json!({"category":" ","explanation":null}), last.clone()),
        upstream(Value::Null, last.clone()),
        upstream(json!("policy"), last),
    ])
    .await;
    let (addr, server) = gateway(&up.url()).await;
    for error in [
        json!({"code":"policy","message":"Claude refused the request."}),
        Value::Null,
        Value::Null,
        Value::Null,
    ] {
        assert_refusal(
            &serde_json::from_str(&response_text(post(addr, false).await).await).unwrap(),
            error,
        );
    }
    server.abort();
}

#[tokio::test]
async fn audio_refusal_websocket_defaults_the_code() {
    let up = StreamUpstream::start([upstream(
        json!({"explanation":"Blocked"}),
        json!({"type":"message_stop"}),
    )])
    .await;
    let (addr, server) = gateway(&up.url()).await;
    let mut client = connect(addr).await;
    client
        .send(Message::text(
            r#"{"type":"response.create","model":"fast","input":"hi","store":false}"#,
        ))
        .await
        .unwrap();
    for kind in ["response.created", "response.in_progress", "response.incomplete"] {
        let frame = tokio::time::timeout(WAIT, client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let event: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(event["type"], kind, "{event}");
        if kind == "response.incomplete" {
            assert_refusal(&event["response"], json!({"code":"refusal","message":"Blocked"}));
        }
    }
    server.abort();
}

#[tokio::test]
async fn audio_refusal_explicit_error_takes_precedence() {
    use crate::testing::mock;

    let upstream = mock::Mock::start(vec![mock::Reply::Sse {
        events: refusal_events(
            json!({"category":"policy","explanation":"Blocked"}),
            json!({"type":"error","error":{"type":"invalid_request_error","message":"Explicit failure"}}),
        )
        .iter()
        .map(Value::to_string)
        .collect(),
        hold_before: Some(2),
        truncate: false,
    }]);
    let (addr, server) = gateway(&upstream.base_url()).await;
    let reply = post(addr, true).await;
    upstream.release();
    let frames = events(&response_text(reply).await);
    assert!(frames.iter().all(|e| e["type"] != "response.incomplete"));
    let failed = frames.last().unwrap();
    assert_eq!(failed["type"], "response.failed");
    assert_eq!(failed["response"]["error"]["message"], "Explicit failure");
    server.abort();
}
