//! A Realtime session that finds the stream pool full.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::quota_tests::{runtime, socket};

#[tokio::test]
async fn a_full_store_refuses_realtime_before_dialling() {
    let dialled = Arc::new(AtomicBool::new(false));
    let seen = dialled.clone();
    let upstream = axum::Router::new().fallback(move || async move {
        seen.store(true, Ordering::Relaxed);
        axum::http::StatusCode::BAD_GATEWAY
    });
    let (rt, proxy) = runtime(upstream).await;
    let mut waiting = rt.streams().create().unwrap();
    let capacity = rt.streams().capacity_frames() as usize;
    // One free frame fits the start but not the final counters.
    for free in [0, 1] {
        let pin = waiting
            .begin_scratch((capacity - free) * ck_stream::FRAME_BYTES)
            .unwrap();
        let client = wreq::Client::new();
        let direct = client
            .get(format!("{proxy}/v1/realtime?model=gpt-realtime"))
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        let call = client
            .post(format!("{proxy}/v1/realtime/calls"))
            .header("content-type", "application/json")
            .body(r#"{"sdp":"v=0","session":{"type":"realtime","model":"gpt-realtime"}}"#);
        for request in [direct, call] {
            let response = request.bearer_auth("original-key").send().await.unwrap();
            assert!(!dialled.load(Ordering::Relaxed));
            assert_eq!(response.status().as_u16(), 503);
            assert_eq!(response.headers()["retry-after"], "1");
            let body: serde_json::Value = response.json().await.unwrap();
            assert_eq!(body["error"]["code"], "server_busy");
        }
        drop(pin);
        assert_eq!(rt.streams().used_frames(), 0);
    }
    // The upstream rejects the handshake. Its reservation must leave with it.
    let rejected = socket(&proxy, "original-key").await;
    assert_eq!(rejected.status().as_u16(), 502);
    assert!(dialled.load(Ordering::Relaxed));
    assert_eq!(rt.streams().used_frames(), 0);
}
