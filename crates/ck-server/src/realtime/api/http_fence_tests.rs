use super::*;
use std::time::Duration;

/// Signals the test only when the post-admission handler polls the request body.
fn suspended_body() -> (
    Body,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (polled, waiting) = tokio::sync::oneshot::channel();
    let (resume, released) = tokio::sync::oneshot::channel();
    let body = Body::from_stream(futures_util::stream::once(async move {
        polled.send(()).unwrap();
        released.await.unwrap();
        Ok::<_, std::io::Error>(Bytes::from_static(b"v=0\r\no=client-offer\r\n"))
    }));
    (body, waiting, resume)
}

fn post_suspended(rt: &Arc<Runtime>, live: Arc<Live>, uri: &str, body: Body) -> tokio::task::JoinHandle<Response> {
    use tower::ServiceExt;
    let app = super::super::super::routes_with(rt, live).with_state(rt.clone());
    let request = axum::http::Request::post(uri)
        .header(header::AUTHORIZATION, "Bearer original")
        .header(header::CONTENT_TYPE, "application/sdp")
        .body(body)
        .unwrap();
    tokio::spawn(async move { app.oneshot(request).await.unwrap() })
}

/// A build without the relay answers both calls alike; the relay build tells them apart.
#[tokio::test]
async fn realtime_call_keeps_admitted_relay_config_during_body() {
    const NO_RELAY: &str = concat!(
        r#"{"error":{"message":"WebRTC calls are not available on this server; "#,
        r#"connect over the Realtime WebSocket instead","type":"not_supported_error","param":null,"#,
        r#""code":"realtime_capability_not_supported"}}"#,
    );
    let (proxy, live, seen, rt) = start_runtime(None, 201, None, "access: {api-keys: [original]}").await;
    let (body, waiting, resume) = suspended_body();
    let call = post_suspended(&rt, live.clone(), "/v1/live?model=gpt-realtime", body);
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    let mut changed = ck_config::Config::parse(concat!(
        "access: {api-keys: [replacement]}\n",
        "oauth: {providers: {codex: {live-media-relay: {enabled: true, max-sessions: 1}}}}\n",
    ))
    .unwrap();
    changed.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(changed));
    resume.send(()).unwrap();
    let old = call.await.unwrap();
    assert_eq!(old.status().as_u16(), 501, "old relay config was disabled");
    let body = axum::body::to_bytes(old.into_body(), 4096).await.unwrap();
    assert_eq!(body, NO_RELAY.as_bytes());
    // With the only session taken, the enabled relay refuses before it reads the offer.
    #[cfg(feature = "media-relay")]
    let _occupied = {
        assert!(live.relays.current(&rt.config()).is_some());
        live.relays.take_test_slot().unwrap()
    };
    let expected = if cfg!(feature = "media-relay") {
        (
            502,
            r#"{"error":{"message":"Codex live media relay capacity exhausted","type":"api_error","param":null,"code":"realtime_request_failed"}}"#,
        )
    } else {
        (501, NO_RELAY)
    };
    let response = wreq::Client::new()
        .post(format!("{proxy}/v1/live?model=gpt-realtime"))
        .bearer_auth("replacement")
        .header("content-type", "application/sdp")
        .body("v=0\r\no=second-offer\r\n")
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    assert_eq!((status, response.text().await.unwrap().as_str()), expected);
    assert!(seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn realtime_hangup_rechecks_pinned_credential_after_body() {
    let (_, live, seen, rt) = start_runtime(None, 200, None, "access: {api-keys: [original]}").await;
    let mut credential = (**rt.store().snapshot().first().unwrap()).clone();
    credential.id = "runtime-codex".into();
    credential.source = ck_provider::credential::Source::Runtime;
    assert!(rt.store().add_runtime(credential));
    let pinned = live
        .calls
        .put(
            "call-fence",
            super::super::super::calls::Call {
                auth_id: "runtime-codex".into(),
                ..Default::default()
            },
        )
        .unwrap();
    let (body, waiting, resume) = suspended_body();
    let hangup = post_suspended(&rt, live, "/v1/realtime/calls/call-fence/hangup", body);
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    rt.store().remove_runtime(&pinned.auth_id);
    assert!(rt.store().get(&pinned.auth_id).is_none());
    resume.send(()).unwrap();
    assert_eq!(hangup.await.unwrap().status().as_u16(), 503);
    assert!(
        seen.lock().unwrap().is_empty(),
        "revoked credentials must not reach upstream"
    );
}

#[cfg(feature = "media-relay")]
#[tokio::test]
async fn realtime_older_offer_cannot_raise_published_relay_limit() {
    fn limit(n: u8) -> String {
        format!(
            "access: {{api-keys: [original]}}\noauth: {{providers: {{codex: {{live-media-relay: {{enabled: true, max-sessions: {n}}}}}}}}}"
        )
    }
    let (proxy, live, seen, rt) = start_runtime(None, 201, None, &limit(2)).await;
    assert!(live.relays.current(&rt.config()).is_some());
    let occupied = live.relays.take_test_slot().unwrap();
    let (body, waiting, resume) = suspended_body();
    let old = post_suspended(&rt, live.clone(), "/v1/live?model=gpt-realtime", body);
    tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap()
        .unwrap();
    let mut lowered = ck_config::Config::parse(&limit(1)).unwrap();
    lowered.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(lowered));

    let new = wreq::Client::new()
        .post(format!("{proxy}/v1/live?model=gpt-realtime"))
        .bearer_auth("original")
        .header("content-type", "application/sdp")
        .body("v=0\r\no=new-offer\r\n")
        .send()
        .await
        .unwrap();
    assert!(new.text().await.unwrap().contains("capacity exhausted"));
    assert!(live.relays.take_test_slot().is_none());
    resume.send(()).unwrap();
    let old = old.await.unwrap();
    assert!(
        live.relays.take_test_slot().is_none(),
        "old request must not raise the occupied current limit"
    );
    let body = axum::body::to_bytes(old.into_body(), 4096).await.unwrap();
    assert!(String::from_utf8_lossy(&body).contains("capacity exhausted"));
    assert!(seen.lock().unwrap().is_empty());
    drop(occupied);
    assert!(
        live.relays.take_test_slot().is_some(),
        "occupied slot releases normally"
    );
}

/// A call that uses audio alone never opens its data channel; its usage still counts.
#[tokio::test]
async fn realtime_call_without_a_client_channel_is_charged() {
    let relay = fake(None, None);
    let peers = relay.session.with_events();
    relay.session.events.lock().unwrap().as_mut().unwrap().client_open = Arc::default();
    let access = "access: {api-keys: [{key: original, limit: {tokens: 100, reset: never}}]}";
    let (proxy, _live, _, rt) = start_runtime(Some(relay), 201, Some("/v1/live/call-123"), access).await;
    let answer = wreq::Client::new()
        .post(format!("{proxy}/v1/live?model=gpt-realtime"))
        .bearer_auth("original")
        .header("content-type", "application/sdp")
        .body("v=0\r\no=offer\r\n")
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status().as_u16(), 201);
    // More events than the queue to the client holds, before the usage.
    for _ in 0..20 {
        let event = Frame::Text(Bytes::from_static(br#"{"type":"input_audio_buffer.committed"}"#));
        tokio::time::timeout(Duration::from_secs(5), peers.upstream.send(event))
            .await
            .expect("the upstream is read on")
            .unwrap();
    }
    let done =
        br#"{"type":"response.done","response":{"id":"resp_1","status":"completed","usage":{"total_tokens":15}}}"#;
    peers
        .upstream
        .send(Frame::Text(Bytes::from_static(done)))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while rt.control.quota().standing("key-1").unwrap().used != 15 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("charged while the call runs");
}
