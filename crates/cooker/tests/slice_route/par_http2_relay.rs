//! The AI Studio browser session.

use futures_util::StreamExt as _;
use serde_json::{Value, json};
use wreq::ws::message::Message;

use super::par_http2::*;
use crate::*;

const ANSWER: &str = r#"{"candidates":[{"content":{"parts":[{"text":"ok"}],"role":"model"},"finishReason":"STOP"}],"modelVersion":"gemini-2.5-flash"}"#;
const PATH: &str = "/v1beta/models/gemini-2.5-flash:generateContent";

async fn next_text(socket: &mut wreq::ws::WebSocket) -> String {
    let frame = tokio::time::timeout(WAIT, socket.next())
        .await
        .expect("a frame in time");
    frame.unwrap().unwrap().to_text().unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn par_http2_a_browser_session_serves_until_it_leaves() {
    let service = serve(
        "oauth:\n  providers:\n    aistudio:\n      relay-keys: [relay-key]\n",
        1000,
    );
    let mut socket = wreq::Client::new()
        .websocket(format!("ws://127.0.0.1:{}/v1/ws", service.port))
        .header("authorization", "Bearer relay-key")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    // The session registers after the upgrade answer.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let url = format!("http://127.0.0.1:{}{PATH}", service.port);
    let call = wreq::Client::new()
        .post(url)
        .header("authorization", format!("Bearer {CLIENT_KEY}"))
        .header("content-type", "application/json")
        .body(r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#)
        .send();
    let call = tokio::spawn(call);
    let frame = next_text(&mut socket).await;
    assert!(frame.ends_with('\n'), "the frame ends with a newline");
    let request: Value = serde_json::from_str(&frame).unwrap();
    assert_eq!(request["type"], "http_request");
    assert_eq!(
        request["payload"]["url"],
        format!("https://generativelanguage.googleapis.com{PATH}")
    );
    let reply = json!({"id":request["id"],"type":"http_response",
        "payload":{"status":200,"headers":{"Content-Type":["application/json"]},"body":ANSWER}});
    socket.send(Message::text(reply.to_string())).await.unwrap();
    let response = call.await.unwrap().unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let answered = response.text().await.unwrap();
    let value: Value = serde_json::from_str(&answered).unwrap();
    assert_eq!(value, serde_json::from_str::<Value>(ANSWER).unwrap(), "{answered}");
    socket
        .send(Message::text(r#"{"id":"p1","type":"ping"}"#))
        .await
        .unwrap();
    assert_eq!(next_text(&mut socket).await, "{\"id\":\"p1\",\"type\":\"pong\"}\n");

    // Leaving removes the credential: the model has no provider left.
    socket.close(1000u16, "bye").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = post(
        &service,
        PATH,
        r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#,
    )
    .await;
    assert_eq!(got.status, 404, "{}", got.text);
    let error = got.json();
    assert_eq!(error["error"]["code"], 404, "{error}");
    assert_eq!(error["error"]["status"], "NOT_FOUND", "{error}");
}
