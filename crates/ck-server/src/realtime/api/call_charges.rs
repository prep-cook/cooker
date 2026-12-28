use super::*;
use axum::extract::ws::{Message, WebSocketUpgrade};
use wreq::ws::message::Message as Wire;

const CREATE: &str = r#"{"type":"response.create"}"#;
const DONE: &str = r#"{"type":"response.done","response":{"id":"resp_1","usage":{"total_tokens":15}}}"#;
const LIMITED: &str = "access: {api-keys: [{key: owner, limit: {tokens: 10, reset: never}}, other]}";

pub(super) async fn sideband(ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(|mut socket| async move {
        while let Some(Ok(Message::Text(text))) = socket.recv().await {
            if text.as_str() == CREATE {
                socket.send(Message::Text(DONE.into())).await.unwrap();
            }
        }
    })
}

async fn call(yaml: &str) -> (String, Arc<Runtime>, Peers, Seen) {
    offer(
        yaml,
        r#"{"sdp":"v=0","session":{"type":"realtime","model":"gpt-realtime"}}"#,
    )
    .await
}

async fn offer(yaml: &str, body: &'static str) -> (String, Arc<Runtime>, Peers, Seen) {
    let relay = fake(None, None);
    let peers = relay.session.with_events();
    let (proxy, _, seen, rt) = start_runtime(Some(relay), 201, Some("/v1/live/call-charges"), yaml).await;
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/realtime/calls"))
        .bearer_auth("owner")
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201);
    response.text().await.unwrap();
    (proxy, rt, peers, seen)
}

async fn report(peers: &mut Peers) {
    let done = Frame::Text(DONE.into());
    peers.upstream.send(done.clone()).await.unwrap();
    assert_eq!(peers.to_client.recv().await, Some(done));
}

#[tokio::test]
async fn sideband_and_media_share_one_charge() {
    let (proxy, rt, mut peers, _) = call("access: {api-keys: [owner, other]}").await;
    add_limit(&rt);
    let update = tokio::time::timeout(std::time::Duration::from_secs(5), peers.to_upstream.recv())
        .await
        .unwrap();
    assert!(
        matches!(update, Some(Frame::Text(text)) if String::from_utf8_lossy(&text).contains(r#""create_response":false"#))
    );
    let url = format!("ws{}/v1/realtime/calls/call-charges", proxy.trim_start_matches("http"));
    let mut socket = wreq::Client::new()
        .websocket(url)
        .bearer_auth("owner")
        .send()
        .await
        .unwrap()
        .into_websocket()
        .await
        .unwrap();
    socket.send(Wire::text(CREATE)).await.unwrap();
    assert!(matches!(socket.recv().await, Some(Ok(Wire::Text(text))) if text.as_str() == DONE));
    report(&mut peers).await;
    let used = || rt.control.quota().standing("key-1").unwrap().used;
    assert_eq!(used(), 15);
    peers.client.send(Frame::Text(CREATE.into())).await.unwrap();
    assert!(
        matches!(peers.to_client.recv().await, Some(Frame::Text(text)) if String::from_utf8_lossy(&text).contains("insufficient_quota"))
    );
    socket.send(Wire::Close(None)).await.unwrap();
    super::super::super::quota_tests::until(|| rt.streams().used_frames() == 0).await;
    assert_eq!(used(), 15);
}

#[tokio::test]
async fn exhausted_owner_can_hang_up() {
    let (proxy, rt, mut peers, _) = call(LIMITED).await;
    peers.client.send(Frame::Text(CREATE.into())).await.unwrap();
    assert_eq!(peers.to_upstream.recv().await, Some(Frame::Text(CREATE.into())));
    report(&mut peers).await;
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 15);
    let url = format!("{proxy}/v1/realtime/calls/call-charges/hangup");
    for (key, status) in [("unknown", 401), ("other", 403), ("owner", 201)] {
        let reply = wreq::Client::new().post(&url).bearer_auth(key).send().await.unwrap();
        assert_eq!(reply.status().as_u16(), status);
    }
}

#[tokio::test]
async fn limited_offer_prevents_automatic_responses() {
    let (_, _, _peers, seen) = call(LIMITED).await;
    let body: serde_json::Value = serde_json::from_slice(&seen.lock().unwrap()[0]).unwrap();
    let detection = body
        .pointer("/session/audio/input/turn_detection")
        .expect("provider defaults to automatic turns");
    assert!(detection.is_null() || detection["create_response"] == false);
}

fn add_limit(rt: &Runtime) {
    let mut next = ck_config::Config::parse(LIMITED).unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
}

#[tokio::test]
async fn removal_closes_the_call_channel() {
    let (_, rt, mut peers, _) = call(LIMITED).await;
    report(&mut peers).await;
    rt.store.reconcile(Vec::new());
    tokio::time::timeout(std::time::Duration::from_secs(5), peers.client.closed())
        .await
        .expect("account removal closes the data channel");
    assert!(peers.upstream.is_closed());
}

const OFFER: &str = r#"{"sdp":"v=0","session":{"type":"realtime","model":"gpt-realtime","audio":{"input":{"turn_detection":{"type":"server_vad","threshold":0.8,"interrupt_response":false}}}}}"#;

#[tokio::test]
async fn adding_a_limit_keeps_offer_thresholds() {
    let (_, rt, mut peers, _) = offer("access: {api-keys: [owner, other]}", OFFER).await;
    add_limit(&rt);
    let Some(Frame::Text(update)) = tokio::time::timeout(std::time::Duration::from_secs(5), peers.to_upstream.recv())
        .await
        .unwrap()
    else {
        panic!("missing detection update");
    };
    let event: serde_json::Value = serde_json::from_slice(&update).unwrap();
    assert_eq!(
        event["session"]["audio"]["input"]["turn_detection"],
        serde_json::json!({"type":"server_vad","threshold":0.8,"interrupt_response":false,"create_response":false})
    );
}

#[tokio::test]
async fn adding_a_limit_preserves_push_to_talk() {
    let (_, rt, mut peers, _) = offer("access: {api-keys: [owner, other]}", OFFER).await;
    for text in [
        r#"{"type":"session.update","session":{"type":"realtime","audio":{"input":{"turn_detection":null}}}}"#,
        r#"{"type":"session.update","session":{"type":"realtime"}}"#,
    ] {
        let frame = Frame::Text(text.into());
        peers.client.send(frame.clone()).await.unwrap();
        assert_eq!(peers.to_upstream.recv().await, Some(frame));
    }
    add_limit(&rt);
    peers.client.send(Frame::Text(CREATE.into())).await.unwrap();
    assert_eq!(peers.to_upstream.recv().await, Some(Frame::Text(CREATE.into())));
}
