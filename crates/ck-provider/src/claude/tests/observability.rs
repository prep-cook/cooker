use super::*;

/// A buffered reply whose OAuth tool alias cannot be restored ends the body with an error
/// before the response ingress reads any of it, so its usage is not counted.
#[tokio::test]
async fn an_unrestorable_tool_alias_fails_the_body() {
    use axum::response::IntoResponse;
    let router = axum::Router::new().fallback(|body: String| async move {
        // The client tool `other` went upstream as mcp__<virtual server>__<word>_other;
        // `query` under that server matches both passthrough MCP tools.
        let sent: Value = serde_json::from_str(&body).unwrap();
        let alias = sent["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .find(|n| n.ends_with("_other"))
            .unwrap()
            .to_owned();
        let server = alias.split("__").nth(1).unwrap();
        let reply = serde_json::json!({
            "id": "msg_r", "type": "message", "role": "assistant", "model": "claude-upstream",
            "content": [{"type": "tool_use", "id": "toolu_1", "name": format!("mcp__{server}__query"), "input": {}}],
            "stop_reason": "tool_use", "usage": {"input_tokens": 11, "output_tokens": 3},
        });
        ([(http::header::CONTENT_TYPE, "application/json")], reply.to_string()).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = harness_credential();
    credential.attributes.insert("base_url".into(), base);
    let usage = Arc::new(Usage::default());
    let req = ClientRequest {
        principal: "fake-client".into(),
        usage: crate::exec::UsageSink::new(usage.clone()),
        ..ClientRequest::new(r#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"mcp__srv1__query","input_schema":{"type":"object"}},{"name":"mcp__srv2__query","input_schema":{"type":"object"}},{"name":"other","input_schema":{"type":"object"}}]}"#)
    }
    .enriched();
    let cfg = Config::parse("").unwrap();
    let answer = answer(&executor, &credential, &cfg, &req, Delegation::default())
        .await
        .unwrap();
    assert!(answer.body.is_empty());
    let message = String::from_utf8_lossy(&answer.error.unwrap().body).into_owned();
    assert!(
        message.starts_with("restore Claude OAuth tool name from response: "),
        "{message}"
    );
    assert_eq!(usage.kinds(), ["request", "round_trip_started", "first_byte"]);
}

/// What the executor reports besides the canonical stream: the TTFT marks bracket the round
/// trip, a stream requires usage, and a renamed upstream model is named first.
#[tokio::test]
async fn usage_reports_bracket_the_round_trip() {
    let base = usage_upstream().await;
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = crate::credentials::from_document(
        Path::new("/fake"),
        Path::new("/fake/claude.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap();
    credential
        .attributes
        .insert("api_key".into(), "fake-gateway-key".into());
    credential.attributes.insert("base_url".into(), base);
    let cfg = Config::parse("").unwrap();
    let run = |stream: bool, delegation: Delegation| {
        let usage = Arc::new(Usage::default());
        let req = ClientRequest {
            stream,
            usage: crate::exec::UsageSink::new(usage.clone()),
            ..ClientRequest::new(
                r#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
            )
        };
        let (executor, credential, cfg) = (&executor, &credential, &cfg);
        async move {
            answer(executor, credential, cfg, &req, delegation).await.unwrap();
            usage
        }
    };
    let usage = run(false, Delegation::default()).await;
    assert_eq!(usage.kinds(), ["request", "round_trip_started", "first_byte"]);
    let usage = run(true, Delegation::default()).await;
    assert_eq!(
        usage.kinds(),
        ["request", "round_trip_started", "first_byte", "usage_required"]
    );
    let renamed = Delegation {
        upstream_model: Some(|base| format!("{base}-upstream")),
        ..Default::default()
    };
    let usage = run(false, renamed).await;
    assert_eq!(usage.kinds()[0], "upstream_model");
    assert_eq!(usage.0.lock().unwrap()[0].2, "claude-sonnet-4-6-upstream");
}

async fn usage_upstream() -> String {
    use axum::response::IntoResponse;
    let router = axum::Router::new().fallback(|body: String| async move {
        let model = rawjson::get(&body, "model").str().to_owned();
        if rawjson::get(&body, "stream").bool() {
            let events = format!(
                "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_u\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"{model}\",\"content\":[],\"usage\":{{\"input_tokens\":3,\"output_tokens\":1}}}}}}\n\n\
                 event: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":2}}}}\n\n\
                 event: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n"
            );
            ([(http::header::CONTENT_TYPE, "text/event-stream")], events).into_response()
        } else {
            let reply = format!(
                r#"{{"id":"msg_u","type":"message","role":"assistant","model":"{model}","content":[{{"type":"text","text":"ok"}}],"stop_reason":"end_turn","usage":{{"input_tokens":3,"output_tokens":2}}}}"#
            );
            ([(http::header::CONTENT_TYPE, "application/json")], reply).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}

/// What the request log records, as Go's executor did: each request before it is sent
/// (executor-built headers, provider and account), the answer's status and headers under Go's
/// canonical names, a buffered or error body as read or each line of a stream, and a
/// transport failure's error.
#[tokio::test]
async fn request_logs_follow_go_capture_sites() {
    let (base, wire) = capture_upstream().await;
    let closed = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", probe.local_addr().unwrap())
    };
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let cfg = Config::parse("").unwrap();
    let run = |base_url: String, text: &'static str, count: bool, stream: bool, delegation: Delegation| {
        run_capture_case(&executor, &cfg, base_url, text, (count, stream), delegation)
    };
    let logged_match_wire = |event: &str| assert_logged_headers_match_wire(&wire, event);
    let metadata = "metadata 200 Content-Type,X-Dup,X-Dup,Content-Length,Date";
    // Execute: the whole decoded body, in the chunks it was read in.
    let events = run(base.clone(), "hi", false, false, Delegation::default()).await;
    assert!(events[2..].iter().all(|e| e.starts_with("chunk ")), "{events:?}");
    assert!(
        events[0].starts_with(&capture_request_line("v1/messages", "claude")),
        "{events:?}"
    );
    logged_match_wire(&events[0]);
    assert_eq!(events[1], metadata);
    let body = events[2..].concat().replace("chunk ", "");
    assert!(
        body.starts_with(r#"{"id":"m","#) && body.ends_with(r#""output_tokens":1}}"#),
        "{events:?}"
    );
    // ExecuteStream: every scanner line, blank lines included, up to message_stop.
    let events = run(base.clone(), "hi", false, true, Delegation::default()).await;
    assert!(
        events[0].starts_with(&capture_request_line("v1/messages", "claude")),
        "{events:?}"
    );
    logged_match_wire(&events[0]);
    assert!(events[1].starts_with("metadata 200 Content-Type"), "{events:?}");
    assert_eq!(
        events[2..],
        [
            "chunk event: message_start\n",
            "chunk data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n",
            "chunk \n",
            "chunk event: message_stop\n",
            "chunk data: {\"type\":\"message_stop\"}\n",
            "chunk \n",
        ]
    );
    // An upstream error: its metadata, then the error body.
    let events = run(base.clone(), "rate me", false, false, Delegation::default()).await;
    assert_eq!(events[1], metadata.replace("200", "429"));
    assert!(events[2].starts_with(r#"chunk {"type":"error""#), "{events:?}");
    // Kimi's embedded executor counts upstream and logs provider kimi.
    let kimi = Delegation {
        count_upstream: true,
        request_log_provider: Some("kimi"),
        ..Default::default()
    };
    let events = run(base.clone(), "hi", true, false, kimi).await;
    assert!(
        events[0].starts_with(&capture_request_line("v1/messages/count_tokens", "kimi")),
        "{events:?}"
    );
    logged_match_wire(&events[0]);
    assert_eq!(events[1], metadata);
    assert_eq!(events[2..].concat().replace("chunk ", ""), r#"{"input_tokens":4}"#);
    // A transport failure: the request, then the error.
    let events = run(closed, "hi", false, false, Delegation::default()).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[1].starts_with("error "), "{events:?}");
}

async fn capture_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::response::IntoResponse;
    let wire: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen = wire.clone();
    let router = axum::Router::new().fallback(move |uri: http::Uri, sent: http::HeaderMap, body: String| async move {
        *seen.lock().unwrap() = sent.keys().map(|k| k.as_str().to_owned()).collect();
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.append("x-dup", "one".parse().unwrap());
        headers.append("x-dup", "two".parse().unwrap());
        if uri.path().ends_with("count_tokens") {
            return (headers, r#"{"input_tokens":4}"#.to_owned()).into_response();
        }
        if body.contains("rate me") {
            return (
                http::StatusCode::TOO_MANY_REQUESTS,
                headers,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"}}"#.to_owned(),
            )
                .into_response();
        }
        if rawjson::get(&body, "stream").bool() {
            let events = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"usage\":{\"input_tokens\":1}}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
            return ([(http::header::CONTENT_TYPE, "text/event-stream")], events.to_owned()).into_response();
        }
        (headers, r#"{"id":"m","type":"message","role":"assistant","model":"claude-sonnet-4-6","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#.to_owned()).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, wire)
}

fn capture_credential(base_url: &str) -> Credential {
    Credential {
        id: "claude.json".into(),
        provider: "claude".into(),
        source: crate::credential::Source::Runtime,
        disabled: false,
        label: "fixture-label".into(),
        attributes: [
            ("api_key".into(), " fake-gateway-key ".into()),
            ("base_url".into(), base_url.to_owned()),
        ]
        .into(),
        metadata: Default::default(),
        group_prices: None,
        revision: 0,
    }
}

async fn run_capture_case(
    executor: &ClaudeExecutor,
    cfg: &Config,
    base_url: String,
    text: &'static str,
    (count, stream): (bool, bool),
    delegation: Delegation,
) -> Vec<String> {
    let captured = Arc::new(Captured::default());
    let req = ClientRequest {
        count,
        usage: crate::exec::UsageSink::default().with_capture(crate::exec::CaptureSink::new(captured.clone())),
        ..ClientRequest::new(format!(
            r#"{{"model":"claude-sonnet-4-6","max_tokens":8,"stream":{stream},"messages":[{{"role":"user","content":"{text}"}}]}}"#
        ))
    };
    let credential = capture_credential(&base_url);
    let _ = answer(executor, &credential, cfg, &req, delegation).await;
    std::mem::take(&mut *captured.0.lock().unwrap())
}

fn capture_request_line(path: &str, provider: &str) -> String {
    format!(
        "request POST {path}?beta=true provider={provider} id=claude.json label=fixture-label type=api_key value=fake-gateway-key body=true headers="
    )
}

// The logged headers are exactly the executor's own headers on the wire: everything
// the upstream received except what the transport adds (Host, Content-Length).
fn assert_logged_headers_match_wire(wire: &std::sync::Mutex<Vec<String>>, event: &str) {
    let mut logged: Vec<String> = event
        .rsplit_once("headers=")
        .unwrap()
        .1
        .split(',')
        .map(GoStr::go_lower)
        .collect();
    let mut sent: Vec<String> = wire
        .lock()
        .unwrap()
        .iter()
        .filter(|k| !matches!(k.as_str(), "host" | "content-length"))
        .cloned()
        .collect();
    logged.sort();
    sent.sort();
    assert_eq!(logged, sent, "{event}");
}

/// The refused-version line applies only to the Claude client identity, not cooker.
#[tokio::test]
async fn refused_versions_log_only_when_the_identity_is_replaced() {
    let router = axum::Router::new().fallback(|| async {
        (
            [("content-type", "application/json")],
            r#"{"id":"msg_q","type":"message","role":"assistant","model":"m","content":[],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let credential = |file: &str, meta: Value, key: Option<&str>| {
        let mut c = crate::credentials::from_document(
            Path::new("/fake"),
            &Path::new("/fake").join(file),
            meta.as_object().unwrap().clone(),
        )
        .unwrap()
        .unwrap();
        if let Some(key) = key {
            c.attributes.insert("api_key".into(), key.into());
        }
        c.attributes.insert("base_url".into(), base.clone());
        c
    };
    let mut request = ClientRequest::new(r#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#);
    request
        .headers
        .insert("user-agent", "claude-cli/2.1.220 (external, cli)".parse().unwrap());
    let cfg = Config::parse("").unwrap();
    let api_key = credential(
        "refused-api-key.json",
        serde_json::json!({"type":"claude"}),
        Some("fake-gateway-key"),
    );
    answer(&executor, &api_key, &cfg, &request, Delegation::default())
        .await
        .unwrap();
    assert!(
        !profile::refused_logged(&api_key.id),
        "API-key requests do not use the Claude client identity"
    );
    let mut meta = Value::Object(harness_credential().metadata.clone());
    meta["access_token"] = "sk-ant-oat01-FAKE".into();
    let oauth = credential("refused-oauth.json", meta, None);
    answer(&executor, &oauth, &cfg, &request, Delegation::default())
        .await
        .unwrap();
    assert!(
        profile::refused_logged(&oauth.id),
        "the baseline identity went upstream"
    );
}
