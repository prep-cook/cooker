use super::*;

/// Call state across requests (sideband.go `sessionStore`, `HandleHangup`): one sideband
/// at a time, a hangup ends a running sideband and forgets the call, and a call whose
/// credential disappeared cannot borrow another one.
#[tokio::test]
async fn sideband_claims_and_hangup_teardown() {
    use wreq::ws::message::Message;
    let mock = WsShared::default();
    let upstream_url = serve(axum::Router::new().fallback(ws_upstream).with_state(mock.clone())).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(
            format!("{upstream_url}/backend-api/codex/realtime/calls"),
            format!("ws{}/v1", upstream_url.trim_start_matches("http")),
        );
    let rt = ck_server::realtime_test_runtime(
        Config::parse("access: {api-keys: [owner-key]}").unwrap(),
        vec![credential(
            "only-oauth",
            serde_json::json!({"type":"codex","access_token":"only-token"}),
            &[],
        )],
        executor,
    )
    .await;
    let proxy = serve(router(rt.clone())).await;
    let client = wreq::Client::new();
    let create = |call_id: &'static str| {
        client
            .post(format!("{proxy}/v1/live"))
            .header("authorization", "Bearer owner-key")
            .header("thread-id", call_id)
            .body(r#"{"sdp":"v=0"}"#)
            .send()
    };
    let join = |call_id: &'static str| {
        client
            .websocket(format!(
                "ws{}/v1/realtime/calls/{call_id}",
                proxy.trim_start_matches("http")
            ))
            .header("authorization", "Bearer owner-key")
            .send()
    };
    assert_eq!(create("call-a").await.unwrap().status().as_u16(), 201);
    let first = join("call-a").await.unwrap();
    assert_eq!(first.status().as_u16(), 101);
    let mut first = first.into_websocket().await.unwrap();
    let clear = r#"{"type":"input_audio_buffer.clear"}"#;
    first.send(Message::text(clear)).await.unwrap();
    let echoed = tokio::time::timeout(std::time::Duration::from_secs(2), first.recv()).await;
    assert!(matches!(echoed, Ok(Some(Ok(Message::Text(t)))) if t.as_str() == format!("echo:{clear}")));

    let second = join("call-a").await.unwrap();
    assert_eq!(second.status().as_u16(), 409, "one sideband per call");

    let hangup = client
        .post(format!("{proxy}/v1/realtime/calls/call-a/hangup"))
        .header("authorization", "Bearer owner-key")
        .send()
        .await
        .unwrap();
    assert_eq!(hangup.status().as_u16(), 201, "upstream status passes through");
    let ended = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            match first.recv().await {
                Some(Ok(Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_))) => continue,
                other => return other,
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "hangup ends the running sideband");
    let again = join("call-a").await.unwrap();
    assert_eq!(again.status().as_u16(), 404, "the call is forgotten");

    // The call stays pinned: once its credential is gone, no other one stands in.
    assert_eq!(create("call-b").await.unwrap().status().as_u16(), 201);
    rt.store().reconcile(vec![]);
    let orphan = join("call-b").await.unwrap();
    assert_eq!(orphan.status().as_u16(), 503);
}

/// gorilla's downstream handshake checks (`Upgrader.Upgrade`), from
/// `codex_live_ws_raw_go.json`: raw requests no WebSocket client library would send. A
/// rejected upgrade releases the call; an accepted one consumes it when it ends.
#[tokio::test]
async fn raw_handshakes_match_gorilla() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let cases: Vec<Value> = serde_json::from_str(include_str!("../fixtures/codex_live_ws_raw_go.json")).unwrap();
    let mock = WsShared::default();
    let upstream_url = serve(axum::Router::new().fallback(ws_upstream).with_state(mock.clone())).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(
            format!("{upstream_url}/backend-api/codex/realtime/calls"),
            format!("ws{}/v1", upstream_url.trim_start_matches("http")),
        );
    let rt = ck_server::realtime_test_runtime(
        Config::parse("access: {api-keys: [owner-key]}").unwrap(),
        vec![credential(
            "only-oauth",
            serde_json::json!({"type":"codex","access_token":"only-token"}),
            &[],
        )],
        executor,
    )
    .await;
    let proxy = serve(router(rt)).await;
    let client = wreq::Client::new();
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let call_id = case["call_id"].as_str().unwrap();
        let created = client
            .post(format!("{proxy}/v1/live"))
            .header("authorization", "Bearer owner-key")
            .header("thread-id", call_id)
            .body(r#"{"sdp":"v=0"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(created.status().as_u16(), 201);
        let mut stream = tokio::net::TcpStream::connect(proxy.trim_start_matches("http://"))
            .await
            .unwrap();
        let headers: Vec<&str> = case["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h.as_str().unwrap())
            .collect();
        let request = format!(
            "GET /v1/live/{call_id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer owner-key\r\n{}\r\n\r\n",
            headers.join("\r\n")
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut head = vec![0u8; 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(2), stream.read(&mut head))
            .await
            .unwrap()
            .unwrap();
        let status: u16 = String::from_utf8_lossy(&head[..n])
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        drop(stream);
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        // A kept call can still be joined; a consumed one is gone.
        let rejoin = client
            .websocket(format!("ws{}/v1/live/{call_id}", proxy.trim_start_matches("http")))
            .header("authorization", "Bearer owner-key")
            .send()
            .await
            .unwrap();
        let kept = rejoin.status().as_u16() == 101;
        drop(rejoin);
        if status != case["status"].as_u64().unwrap() as u16 || kept != case["call_kept"].as_bool().unwrap() {
            failures.push(format!(
                "{name}: status {status} kept {kept}, Go {} kept {}",
                case["status"], case["call_kept"]
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// How a sideband ends when the downstream connection fails mid-session
/// (`websocketCloseDetails`), from `codex_live_ws_end_go.json`: the close frame the
/// upstream receives after a protocol violation, an abrupt close or a reset.
#[tokio::test]
async fn relay_end_close_codes_match_gorilla() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("../fixtures/codex_live_ws_end_go.json")).unwrap();
    let mock = WsShared::default();
    let upstream_url = serve(axum::Router::new().fallback(ws_upstream).with_state(mock.clone())).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(
            format!("{upstream_url}/backend-api/codex/realtime/calls"),
            format!("ws{}/v1", upstream_url.trim_start_matches("http")),
        );
    let rt = ck_server::realtime_test_runtime(
        Config::parse("access: {api-keys: [owner-key]}").unwrap(),
        vec![credential(
            "only-oauth",
            serde_json::json!({"type":"codex","access_token":"only-token"}),
            &[],
        )],
        executor,
    )
    .await;
    let proxy = serve(router(rt)).await;
    let client = wreq::Client::new();
    let mut failures = Vec::new();
    for case in &cases {
        let action = case["name"].as_str().unwrap();
        let call_id = format!("call-end-{action}");
        let created = client
            .post(format!("{proxy}/v1/live"))
            .header("authorization", "Bearer owner-key")
            .header("thread-id", &call_id)
            .body(r#"{"sdp":"v=0"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(created.status().as_u16(), 201);
        mock.lock().unwrap().seen = None;
        close_raw_sideband(&proxy, &call_id, action).await;
        let want: Vec<Frame> = case["upstream_received"]
            .as_array()
            .unwrap()
            .iter()
            .map(frame)
            .collect();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let got = loop {
            let seen = mock
                .lock()
                .unwrap()
                .seen
                .as_ref()
                .filter(|s| s.target.contains(&call_id))
                .map(|s| s.received.clone());
            if let Some(got) = seen {
                break got;
            }
            if tokio::time::Instant::now() > deadline {
                break vec![];
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        };
        if got != want {
            failures.push(format!("{action}: upstream received {got:?}, Go {want:?}"));
        }
    }
    assert_eq!(cases.len(), 3);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Go `PrepareHttpRequest` refuses a Sign in with ChatGPT credential without its token
/// with status 401 before dialling; the direct Realtime route keeps that status
/// (`HTTPStatusFromErrorOr(errDial, 502)`) and nothing reaches the upstream.
#[tokio::test]
async fn direct_realtime_refuses_a_siwc_credential_without_its_token_with_401() {
    let mock = Shared::default();
    let siwc = credential(
        "siwc",
        serde_json::json!({"type":"codex","use_siwc":true,"access_token":"outer-token","siwc":{"refresh_token":"rt"}}),
        &[],
    );
    let proxy = proxy(vec![siwc], mock.clone()).await;
    let mut response = wreq::Client::new()
        .websocket(format!(
            "ws{}/v1/realtime?model=gpt-realtime",
            proxy.trim_start_matches("http")
        ))
        .header("authorization", "Bearer good-key")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    let inner = std::mem::replace(
        &mut *response,
        wreq::Response::from(axum::http::Response::new(Vec::<u8>::new())),
    );
    assert_eq!(
        inner.json::<Value>().await.unwrap(),
        serde_json::json!({"error": {"message": "Codex Realtime WebSocket upstream unavailable",
            "type": "authentication_error", "param": null, "code": "realtime_upstream_unauthorized"}})
    );
    assert!(mock.lock().unwrap().seen.is_empty());
}

async fn close_raw_sideband(proxy: &str, call_id: &str, action: &str) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let stream = tokio::net::TcpStream::connect(proxy.trim_start_matches("http://"))
        .await
        .unwrap();
    let mut stream = stream;
    let request = format!(
        "GET /v1/live/{call_id} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer owner-key\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    assert!(
        head.starts_with(b"HTTP/1.1 101"),
        "{action}: {}",
        String::from_utf8_lossy(&head)
    );
    match action {
        "rsv1" => {
            let mask = [1u8, 2, 3, 4];
            let mut frame = vec![0x80 | 0x40 | 0x1, 0x80 | 1];
            frame.extend_from_slice(&mask);
            frame.push(b'x' ^ mask[0]);
            stream.write_all(&frame).await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(stream);
        }
        "abrupt" => drop(stream),
        _ => {
            #[allow(deprecated)]
            stream.set_linger(Some(std::time::Duration::ZERO)).unwrap();
            drop(stream);
        }
    }
}
