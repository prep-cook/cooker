use super::*;

#[tokio::test]
async fn realtime_websockets_match_go() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("../fixtures/codex_live_ws_go.json")).unwrap();
    let (mock, proxy, client, secret) = golden_ws_runtime().await;
    let authorization = |principal: &str| match principal {
        "owner" => "Bearer owner-key".to_owned(),
        "other" => "Bearer other-key".to_owned(),
        _ => format!("Bearer {secret}"),
    };
    // Go stores each call just before its case; here the proxy creates it through the
    // calls endpoint, and the sideband must reuse whichever credential created it.
    let setup: BTreeMap<&str, (&str, &str)> = [
        ("live_sideband_relays", ("call-live", "owner")),
        ("calls_sideband_client_close", ("call-calls", "owner")),
        ("query_sideband", ("call-query", "owner")),
        ("sideband_other_principal", ("call-scope", "owner")),
        ("sideband_secret_owner", ("call-secret", "secret")),
        ("sideband_secret_wrong_call", ("call-secret2", "owner")),
        ("sideband_upstream_401", ("call-401", "owner")),
        ("live_sideband_upstream_401", ("live-401", "owner")),
        ("sideband_upstream_404", ("call-404", "owner")),
        ("live_sideband_upstream_404", ("live-404", "owner")),
        ("sideband_upstream_429", ("call-429", "owner")),
        ("live_sideband_upstream_429", ("live-429", "owner")),
        ("sideband_upstream_selects_no_protocol", ("call-noselect", "owner")),
    ]
    .into();
    let mut creators: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        if let Some((call_id, principal)) = setup.get(name) {
            let path = if *principal == "secret" {
                "/v1/realtime/calls"
            } else {
                "/v1/live"
            };
            let created = client
                .post(format!("{proxy}{path}"))
                .header("authorization", authorization(principal))
                .header("content-type", "application/json")
                .header("thread-id", *call_id)
                .body(r#"{"sdp":"v=0"}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(created.status().as_u16(), 201, "{name}: creating {call_id}");
            let creator = mock.lock().unwrap().created.pop().unwrap();
            creators.insert((*call_id).to_owned(), creator);
        }
        let mut problems = exchange(&client, &proxy, case, &mock, &authorization).await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        check_upstream(case, &mock, &creators, &mut problems);
        if !problems.is_empty() {
            failures.push(format!("{name}:\n    {}", problems.join("\n    ")));
        }
    }
    // Pinning must hold even when rotation would pick the other credential.
    let tokens: std::collections::BTreeSet<&str> = creators.values().map(|(t, _)| t.as_str()).collect();
    assert_eq!(tokens.len(), 2, "calls were created with both credentials");
    assert!(
        failures.is_empty(),
        "{} cases differ from Go:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

async fn golden_ws_runtime() -> (WsShared, String, wreq::Client, String) {
    let mock = WsShared::default();
    let upstream_url = serve(axum::Router::new().fallback(ws_upstream).with_state(mock.clone())).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(
            format!("{upstream_url}/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas"),
            format!("ws{}/v1", upstream_url.trim_start_matches("http")),
        );
    let credentials = vec![
        credential(
            "a-other-oauth",
            serde_json::json!({"type":"codex","access_token":"other-token","account_id":"other-account"}),
            &[],
        ),
        credential(
            "b-pinned-oauth",
            serde_json::json!({"type":"codex","access_token":"pinned-token","account_id":"pinned-account"}),
            &[("header:X-Operator", "op-value")],
        ),
    ];
    let rt = ck_server::realtime_test_runtime(
        Config::parse("access: {api-keys: [owner-key, other-key]}").unwrap(),
        credentials,
        executor,
    )
    .await;
    let proxy = serve(router(rt)).await;
    let client = wreq::Client::new();
    let secret = client
        .post(format!("{proxy}/v1/realtime/client_secrets"))
        .header("authorization", "Bearer owner-key")
        .body(r#"{"session":{"type":"realtime","model":"gpt-realtime","instructions":"<be brief>","voice":"alloy"}}"#)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["value"]
        .as_str()
        .unwrap()
        .to_owned();
    (mock, proxy, client, secret)
}

async fn exchange(
    client: &wreq::Client,
    proxy: &str,
    case: &Value,
    mock: &WsShared,
    authorization: &impl Fn(&str) -> String,
) -> Vec<String> {
    let path = case["path"].as_str().unwrap();
    let principal = case["principal"].as_str().unwrap();
    let done = Arc::new(tokio::sync::Notify::new());
    {
        let mut mock = mock.lock().unwrap();
        mock.seen = None;
        mock.done = Some(done.clone());
    }
    let ws_url = format!("ws{}{path}", proxy.trim_start_matches("http"));
    let mut builder = client
        .websocket(&ws_url)
        .header("authorization", authorization(principal));
    if let Some(headers) = case["headers"].as_object() {
        for (header, values) in headers {
            let value = values[0].as_str().unwrap();
            // A raw offer, so wreq's strict negotiation cannot hide what the proxy did.
            builder = builder.header(header.as_str(), value);
        }
    }
    let mut problems = Vec::new();
    let response = builder.send().await.unwrap();
    let status = response.status().as_u16();
    if status != case["status"].as_u64().unwrap() as u16 {
        problems.push(format!("status {status}, Go {}", case["status"]));
    }
    let headers = response.headers().clone();
    for (name, values) in case["response_headers"].as_object().unwrap() {
        if name == "Upgrade" {
            continue;
        }
        let ours: Vec<&str> = headers
            .get_all(name.as_str())
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        let theirs: Vec<&str> = values.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        if ours != theirs {
            problems.push(format!("response header {name} {ours:?}, Go {theirs:?}"));
        }
    }
    if headers.contains_key("x-other") {
        problems.push("upstream X-Other leaked".into());
    }
    let received = read_exchange(case, status, response, done, &mut problems).await;
    let want_received: Vec<Frame> = case["received"]
        .as_array()
        .map(|r| r.iter().map(frame).collect())
        .unwrap_or_default();
    if received != want_received {
        problems.push(format!("client received {received:?}, Go {want_received:?}"));
    }
    problems
}

async fn read_exchange(
    case: &Value,
    status: u16,
    mut response: wreq::ws::WebSocketResponse,
    done: Arc<tokio::sync::Notify>,
    problems: &mut Vec<String>,
) -> Vec<Frame> {
    let mut received = vec![];
    if status == 101 {
        let protocol = response
            .headers_mut()
            .remove("sec-websocket-protocol")
            .map(|p| p.to_str().unwrap().to_owned());
        let mut socket = response.into_websocket().await.unwrap();
        if protocol.as_deref() != case["protocol"].as_str() {
            problems.push(format!("protocol {protocol:?}, Go {:?}", case["protocol"]));
        }
        received = script_frames(case, &mut socket).await;
        drop(socket);
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), done.notified()).await;
    } else {
        let inner = std::mem::replace(
            &mut *response,
            wreq::Response::from(axum::http::Response::new(Vec::<u8>::new())),
        );
        let body = inner.text().await.unwrap();
        if body != case["body"].as_str().unwrap_or_default() {
            problems.push(format!("body {body:?}, Go {:?}", case["body"]));
        }
    }
    received
}

async fn script_frames(case: &Value, socket: &mut wreq::ws::WebSocket) -> Vec<Frame> {
    let mut received = Vec::new();
    use wreq::ws::message::{CloseFrame, Message};
    for step in case["send"].as_array().unwrap() {
        let data = step["data"].as_str().unwrap_or_default().to_owned();
        let message = match step["kind"].as_str().unwrap() {
            "read" => None,
            "text" => Some(Message::text(data)),
            "binary" => Some(Message::binary(data.into_bytes())),
            "ping" => {
                socket.send(Message::ping(data.into_bytes())).await.unwrap();
                continue;
            }
            _ => Some(Message::Close(Some(CloseFrame {
                code: (step["code"].as_u64().unwrap() as u16).into(),
                reason: data.into(),
            }))),
        };
        if let Some(message) = message {
            let _ = socket.send(message).await;
        }
        let got = loop {
            match tokio::time::timeout(std::time::Duration::from_secs(2), socket.recv()).await {
                Ok(Some(Ok(Message::Text(t)))) => break Frame::Text(t.as_str().into()),
                Ok(Some(Ok(Message::Binary(b)))) => break Frame::Binary(b.to_vec()),
                Ok(Some(Ok(Message::Close(f)))) => break Frame::Close(f.map_or(1005, |f| u16::from(f.code))),
                Ok(Some(Ok(_))) => continue,
                _ => break Frame::Gone,
            }
        };
        let stop = matches!(got, Frame::Close(_) | Frame::Gone);
        received.push(got);
        if stop {
            break;
        }
    }
    received
}

fn check_upstream(
    case: &Value,
    mock: &WsShared,
    creators: &BTreeMap<String, (String, String)>,
    problems: &mut Vec<String>,
) {
    let seen = mock.lock().unwrap().seen.take();
    match (seen, case.get("upstream").filter(|u| !u.is_null())) {
        (None, None) => {}
        (Some(seen), Some(want)) => {
            if seen.target != want["target"].as_str().unwrap() {
                problems.push(format!("upstream target {}, Go {}", seen.target, want["target"]));
            }
            let call_id = case["path"].as_str().unwrap().rsplit(['/', '=']).next().unwrap();
            for (name, values) in want["headers"].as_object().unwrap() {
                let mut theirs: Vec<String> = values
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect();
                // Sidebands are pinned to the call's creator; Go stored its calls on
                // "pinned". Direct sessions take any OAuth credential.
                let creator = creators.get(call_id);
                match (name.as_str(), creator) {
                    ("Authorization", Some((token, _))) => theirs = vec![token.clone()],
                    ("Chatgpt-Account-Id", Some((_, account))) => theirs = vec![account.clone()],
                    _ => {}
                }
                let ours: Vec<String> = seen
                    .headers
                    .get_all(name.as_str())
                    .iter()
                    .map(|v| v.to_str().unwrap().to_owned())
                    .collect();
                let direct = creator.is_none() && matches!(name.as_str(), "Authorization" | "Chatgpt-Account-Id");
                let ok = if direct {
                    ours.len() == 1 && (ours[0].contains("other") || ours[0].contains("pinned"))
                } else {
                    ours == theirs
                };
                if !ok {
                    problems.push(format!("upstream header {name} {ours:?}, Go {theirs:?}"));
                }
            }
            for absent in ["x-not-forwarded", "openai-alpha"] {
                if seen.headers.contains_key(absent)
                    && !want["headers"]
                        .as_object()
                        .unwrap()
                        .keys()
                        .any(|k| k.eq_ignore_ascii_case(absent))
                {
                    problems.push(format!("upstream got {absent}"));
                }
            }
            let theirs: Vec<Frame> = want["received"].as_array().unwrap().iter().map(frame).collect();
            if seen.received != theirs {
                problems.push(format!("upstream received {:?}, Go {theirs:?}", seen.received));
            }
        }
        (seen, want) => problems.push(format!("upstream socket {}, Go {}", seen.is_some(), want.is_some())),
    }
}
