use super::*;

/// Go's in-process compat replay across two requests (store, then restore), replayed
/// through `execute()` against a local upstream that answers like Go's capture.
#[tokio::test]
async fn compat_replay_sequence_matches_go() {
    let fixture: Value = serde_json::from_str(include_str!("../testdata/go_executor.json")).unwrap();
    let steps: Vec<&Value> = fixture["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["name"].as_str().unwrap().starts_with("replay-"))
        .collect();
    assert_eq!(steps.len(), 6);
    let (base, captured) = replay_upstream(&steps).await;
    // The mock is an HTTP proxy, so the credential keeps Go's gateway base URL (the
    // config key match that binds is-compat uses it).
    let client = wreq::Client::builder()
        .proxy(wreq::Proxy::http(base.as_str()).unwrap())
        .build()
        .unwrap();
    let executor = ClaudeExecutor::with_client(client, DEFAULT_BASE_URL);
    let usage = Arc::new(Usage::default());
    let root = std::env::temp_dir().join(format!("cooker-claude-replay-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    for (step, scenario) in steps.iter().enumerate() {
        assert_compat_replay_step(&executor, &root, &usage, &captured, step, scenario).await;
    }
    let _ = std::fs::remove_dir_all(root);
}

async fn replay_upstream(steps: &[&Value]) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::response::IntoResponse;
    // Replies in the order requests reach upstream (steps Go failed locally send none).
    let replies: Vec<(u16, String)> = steps
        .iter()
        .filter(|s| s["upstream"].as_array().is_some_and(|u| !u.is_empty()))
        .map(|s| {
            (
                s["reply"]["status"].as_u64().unwrap() as u16,
                s["reply"]["body"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let captured: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let seen = captured.clone();
    let router = axum::Router::new().fallback(move |body: String| {
        let seen = seen.clone();
        let replies = replies.clone();
        async move {
            let mut seen = seen.lock().unwrap();
            let (status, reply) = replies[seen.len()].clone();
            seen.push(body);
            (
                http::StatusCode::from_u16(status).unwrap(),
                [(http::header::CONTENT_TYPE, "application/json")],
                reply,
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, captured)
}

async fn assert_compat_replay_step(
    executor: &ClaudeExecutor,
    root: &Path,
    usage: &Arc<Usage>,
    captured: &std::sync::Mutex<Vec<String>>,
    step: usize,
    scenario: &Value,
) {
    let (cfg, credential, req) = compat_replay_request(root, usage, scenario);
    usage.0.lock().unwrap().clear();
    let sent = captured.lock().unwrap().len();
    let result = executor.execute(&credential, req, &cfg).await;
    match scenario["error_status"].as_u64() {
        Some(status) => match result {
            Err(error) => assert_eq!(u64::from(error.status), status, "step {step}"),
            Ok(_) => panic!("step {step}: Go failed with {status}"),
        },
        None => assert_eq!(result.map(|r| r.status).unwrap(), 200, "step {step}"),
    }
    let go = scenario["upstream"][0]["body"].as_str();
    let rust = captured.lock().unwrap().get(sent).cloned();
    assert_eq!(rust.is_some(), go.is_some(), "step {step}: upstream request");
    if let (Some(rust), Some(go)) = (rust.clone(), go) {
        assert_eq!(normalize_replay(&rust), normalize_replay(go), "step {step}");
    }
    // Go's usage reporter reads the body sent upstream (SetTranslatedReasoningEffort)
    // and the upstream reply as received (ParseClaudeUsage, ObserveResponseModel).
    let reports = usage.0.lock().unwrap().clone();
    let mut want = Vec::new();
    if let Some(sent) = rust {
        let reply = scenario["reply"]["body"].as_str().unwrap().to_owned();
        want.push(("request", Format::Claude, sent));
        want.push(("round_trip_started", Format::Claude, String::new()));
        if !reply.is_empty() {
            want.push(("first_byte", Format::Claude, String::new()));
        }
        // Native Execute publishes ParseClaudeUsage of the body; errors leave the
        // failure to the server (Go's deferred TrackFailure).
        if scenario["error_status"].is_null() {
            want.push(("body", Format::Claude, reply));
            want.push(("publish", Format::Claude, String::new()));
        }
    }
    assert_eq!(reports, want, "step {step}: usage reports");
}

fn compat_replay_request(root: &Path, usage: &Arc<Usage>, scenario: &Value) -> (Config, Credential, ExecRequest) {
    let text = scenario["config"]
        .as_str()
        .unwrap()
        .replace("AUTH_DIR", root.to_str().unwrap());
    let mut cfg = Config::parse(&text).unwrap();
    cfg.auth_dir = root.to_path_buf();
    let credential = crate::credentials::load(&cfg)
        .into_iter()
        .find(|c| c.provider == "claude")
        .unwrap();
    let body = Bytes::from(scenario["body"].as_str().unwrap().to_owned());
    let headers: http::HeaderMap = scenario["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h[0].as_str().unwrap().parse().unwrap(),
                h[1].as_str().unwrap().parse().unwrap(),
            )
        })
        .collect();
    let req = enrich(ExecRequest {
        operation: Operation::Generate,
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: scenario["requested_model"].as_str().unwrap().into(),
        model: scenario["model"].as_str().unwrap().into(),
        original_body: body.clone(),
        body,
        stream: false,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: resolved(scenario),
        usage: crate::exec::UsageSink::new(usage.clone()),
        request_path: String::new(),
        headers,
        caller: Caller {
            principal: scenario["client_key"].as_str().unwrap().into(),
            source: "authorization",
            provider: String::new(),
        },
    });
    (cfg, credential, req)
}

/// [`normalize_random`] plus the values a cloaked request derives from the wall clock
/// and a fresh fake user ID.
fn normalize_replay(text: &str) -> String {
    let date = regex::Regex::new(r"Today's date is \d{4}-\d{2}-\d{2}").unwrap();
    let user = regex::Regex::new(r#"("user_id":")(?:[^"\\]|\\.)*""#).unwrap();
    let text = normalize_random(text);
    let text = date.replace_all(&text, "Today's date is <date>");
    user.replace_all(&text, "${1}<user>\"").into_owned()
}
