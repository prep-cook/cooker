use super::*;

/// Go's non-stream native path: a reply whose OAuth tool alias cannot be restored
/// returns before ParseClaudeUsage, so the deferred TrackFailure publishes no tokens
/// even though the upstream body (and its model) was observed.
#[tokio::test]
async fn unrestorable_tool_alias_publishes_no_tokens() {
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
    let body = Bytes::from_static(
        br#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}],"tools":[{"name":"mcp__srv1__query","input_schema":{"type":"object"}},{"name":"mcp__srv2__query","input_schema":{"type":"object"}},{"name":"other","input_schema":{"type":"object"}}]}"#,
    );
    let usage = Arc::new(Usage::default());
    let req = enrich(ExecRequest {
        operation: Operation::Generate,
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: "claude-sonnet-4-6".into(),
        model: "claude-sonnet-4-6".into(),
        original_body: body.clone(),
        body,
        stream: false,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: crate::exec::UsageSink::new(usage.clone()),
        request_path: String::new(),
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client".into(),
            source: "authorization",
            provider: String::new(),
        },
    });
    let cfg = Config::parse("").unwrap();
    let error = executor.execute(&credential, req, &cfg).await.err().unwrap();
    let message = String::from_utf8_lossy(&error.body).into_owned();
    assert!(
        message.starts_with("restore Claude OAuth tool name from response: "),
        "{message}"
    );
    assert_eq!(
        usage.kinds(),
        ["request", "round_trip_started", "first_byte", "body", "publish_failure"]
    );
    let reports = usage.0.lock().unwrap();
    assert_eq!(
        reports.last().unwrap().2,
        format!("0 {message}"),
        "Go's plain error has no status"
    );
}

/// Go's reporter calls on each Claude path (claude_executor_execute.go and
/// claude_executor_stream.go): native Execute publishes, translated Execute and
/// ExecuteStream require usage (no EnsurePublished), the TTFT marks bracket the round
/// trip, a renamed upstream model is reported, and a refused `responses/compact` reports
/// nothing (owner question 7).
#[tokio::test]
async fn usage_reports_follow_go_reporter_calls() {
    let base = usage_upstream().await;
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap();
    credential
        .attributes
        .insert("api_key".into(), "fake-gateway-key".into());
    credential.attributes.insert("base_url".into(), base);
    let cfg = Config::parse("").unwrap();
    let run = |source: Format, stream: bool, alt: Option<&str>, delegation: Delegation| {
        let usage = Arc::new(Usage::default());
        let req = usage_case_request(source, stream, alt, &usage);
        let (executor, credential, cfg) = (&executor, &credential, &cfg);
        async move {
            let response = executor.execute_delegated(credential, req, cfg, delegation).await;
            if let Ok(ExecResponse {
                body: ResponseBody::Stream(events),
                ..
            }) = response
            {
                let _: Vec<_> = events.collect().await;
            }
            usage
        }
    };
    let without_lines = |usage: &Usage| usage.kinds().into_iter().filter(|k| *k != "line").collect::<Vec<_>>();
    // Native Execute: reporter.Publish(ParseClaudeUsage(data)).
    let usage = run(Format::Claude, false, None, Delegation::default()).await;
    assert_eq!(
        usage.kinds(),
        ["request", "round_trip_started", "first_byte", "body", "publish"]
    );
    // Translated Execute: streamUsage.Publish only, so usage is required.
    let usage = run(Format::OpenAI, false, None, Delegation::default()).await;
    assert_eq!(
        without_lines(&usage),
        ["request", "round_trip_started", "first_byte", "usage_required"]
    );
    assert!(usage.kinds().contains(&"line"));
    // ExecuteStream, native and translated: deferred streamUsage.Publish only.
    for source in [Format::Claude, Format::OpenAI] {
        let usage = run(source, true, None, Delegation::default()).await;
        assert_eq!(
            without_lines(&usage),
            ["request", "round_trip_started", "first_byte", "usage_required"],
            "{source:?}"
        );
    }
    // A delegation renaming the model: reporter.SetUpstreamModel.
    let renamed = Delegation {
        upstream_model: Some(|base| format!("{base}-upstream")),
        ..Default::default()
    };
    let usage = run(Format::Claude, false, None, renamed).await;
    assert_eq!(usage.kinds()[0], "upstream_model");
    assert_eq!(usage.0.lock().unwrap()[0].2, "claude-sonnet-4-6-upstream");
    // responses/compact is refused before the reporter exists.
    let usage = run(
        Format::OpenAIResponse,
        false,
        Some("responses/compact"),
        Delegation::default(),
    )
    .await;
    assert_eq!(usage.kinds(), ["discard"]);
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

fn usage_case_request(source: Format, stream: bool, alt: Option<&str>, usage: &Arc<Usage>) -> ExecRequest {
    let body = if source == Format::Claude {
        Bytes::from_static(
            br#"{"model":"claude-sonnet-4-6","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#,
        )
    } else {
        Bytes::from_static(br#"{"model":"claude-sonnet-4-6","messages":[{"role":"user","content":"hi"}]}"#)
    };
    ExecRequest {
        operation: Operation::Generate,
        source_format: source,
        response_format: source,
        requested_model: "claude-sonnet-4-6".into(),
        model: "claude-sonnet-4-6".into(),
        original_body: body.clone(),
        body,
        stream,
        alt: alt.map(str::to_owned),
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: crate::exec::UsageSink::new(usage.clone()),
        request_path: String::new(),
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client".into(),
            source: "x-api-key",
            provider: String::new(),
        },
    }
}

/// Go's request-log sites in claude_executor_execute.go, _stream.go and _tokens.go:
/// RecordAPIRequest before each send (executor-built headers, provider and
/// AccountInfo), RecordAPIResponseMetadata with Go's canonical header names, the whole
/// body (Execute, count_tokens, error bodies) or each scanner line (ExecuteStream) as
/// chunks, and RecordAPIResponseError on transport failures.
#[tokio::test]
async fn request_logs_follow_go_capture_sites() {
    let (base, wire) = capture_upstream().await;
    let closed = {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", probe.local_addr().unwrap())
    };
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let cfg = Config::parse("").unwrap();
    let run = |base_url: String, text: &'static str, operation: Operation, stream: bool, delegation: Delegation| {
        run_capture_case(&executor, &cfg, base_url, text, operation, stream, delegation)
    };
    let logged_match_wire = |event: &str| assert_logged_headers_match_wire(&wire, event);
    let metadata = "metadata 200 Content-Type,X-Dup,X-Dup,Content-Length,Date";
    // Execute: the whole decoded body as one chunk.
    let events = run(base.clone(), "hi", Operation::Generate, false, Delegation::default()).await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(
        events[0].starts_with(&capture_request_line("v1/messages", "claude")),
        "{events:?}"
    );
    logged_match_wire(&events[0]);
    assert_eq!(events[1], metadata);
    assert!(events[2].starts_with(r#"chunk {"id":"m""#), "{events:?}");
    // ExecuteStream: every scanner line, blank lines included, up to message_stop.
    let events = run(base.clone(), "hi", Operation::Generate, true, Delegation::default()).await;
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
    let events = run(
        base.clone(),
        "rate me",
        Operation::Generate,
        false,
        Delegation::default(),
    )
    .await;
    assert_eq!(events[1], metadata.replace("200", "429"));
    assert!(events[2].starts_with(r#"chunk {"type":"error""#), "{events:?}");
    // Kimi's embedded executor counts upstream and logs provider kimi.
    let kimi = Delegation {
        count_upstream: true,
        request_log_provider: Some("kimi"),
        ..Default::default()
    };
    let events = run(base.clone(), "hi", Operation::CountTokens, false, kimi).await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert!(
        events[0].starts_with(&capture_request_line("v1/messages/count_tokens", "kimi")),
        "{events:?}"
    );
    logged_match_wire(&events[0]);
    assert_eq!(
        events[1..],
        [metadata.to_owned(), r#"chunk {"input_tokens":4}"#.to_owned()]
    );
    // A transport failure: the request, then the error.
    let events = run(closed, "hi", Operation::Generate, false, Delegation::default()).await;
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
    let mut c = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude.json"),
        serde_json::json!({"type":"claude"}).as_object().unwrap().clone(),
    )
    .unwrap();
    c.label = "fixture-label".into();
    c.attributes.insert("api_key".into(), " fake-gateway-key ".into());
    c.attributes.insert("base_url".into(), base_url.to_owned());
    c
}

async fn run_capture_case(
    executor: &ClaudeExecutor,
    cfg: &Config,
    base_url: String,
    text: &'static str,
    operation: Operation,
    stream: bool,
    delegation: Delegation,
) -> Vec<String> {
    let captured = Arc::new(Captured::default());
    let body = Bytes::from(format!(
        r#"{{"model":"claude-sonnet-4-6","max_tokens":8,"stream":{stream},"messages":[{{"role":"user","content":"{text}"}}]}}"#
    ));
    let req = ExecRequest {
        operation,
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: "claude-sonnet-4-6".into(),
        model: "claude-sonnet-4-6".into(),
        original_body: body.clone(),
        body,
        stream,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: crate::exec::UsageSink::default().with_capture(crate::exec::CaptureSink::new(captured.clone())),
        request_path: String::new(),
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client".into(),
            source: "x-api-key",
            provider: String::new(),
        },
    };
    let credential = capture_credential(&base_url);
    if let Ok(ExecResponse {
        body: ResponseBody::Stream(events),
        ..
    }) = executor.execute_delegated(&credential, req, cfg, delegation).await
    {
        let _: Vec<_> = events.collect().await;
    }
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
        let mut c = Credential::from_file(
            Path::new("/fake"),
            &Path::new("/fake").join(file),
            meta.as_object().unwrap().clone(),
        )
        .unwrap();
        if let Some(key) = key {
            c.attributes.insert("api_key".into(), key.into());
        }
        c.attributes.insert("base_url".into(), base.clone());
        c
    };
    let request = || {
        let body = Bytes::from_static(br#"{"model":"m","max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#);
        let mut headers = http::HeaderMap::new();
        headers.insert("user-agent", "claude-cli/2.1.220 (external, cli)".parse().unwrap());
        ExecRequest {
            operation: Operation::Generate,
            source_format: Format::Claude,
            response_format: Format::Claude,
            requested_model: "m".into(),
            model: "m".into(),
            original_body: body.clone(),
            body,
            stream: false,
            alt: None,
            session: None,
            execution_session: None,
            derived_session: None,
            resolved_model: None,
            usage: Default::default(),
            request_path: String::new(),
            headers,
            caller: Caller {
                principal: "fake-client".into(),
                source: "x-api-key",
                provider: String::new(),
            },
        }
    };
    let cfg = Config::parse("").unwrap();
    let api_key = credential(
        "refused-api-key.json",
        serde_json::json!({"type":"claude"}),
        Some("fake-gateway-key"),
    );
    executor.execute(&api_key, request(), &cfg).await.unwrap();
    assert!(
        !profile::refused_logged(&api_key.id),
        "API-key requests do not use the Claude client identity"
    );
    let mut meta = Value::Object(harness_credential().metadata.clone());
    meta["access_token"] = "sk-ant-oat01-FAKE".into();
    let oauth = credential("refused-oauth.json", meta, None);
    executor.execute(&oauth, request(), &cfg).await.unwrap();
    assert!(
        profile::refused_logged(&oauth.id),
        "the baseline identity went upstream"
    );
}
