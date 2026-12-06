use super::*;

fn request(case: &Value) -> ExecRequest {
    let body = Bytes::from(case["request_body"].as_str().unwrap().to_owned());
    let headers: http::HeaderMap = case["request_headers"]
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
    let count = case["path"].as_str().unwrap().ends_with("count_tokens");
    ExecRequest {
        operation: if count {
            Operation::CountTokens
        } else {
            Operation::Generate
        },
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: "claude-sonnet-4-6".into(),
        model: "claude-sonnet-4-6".into(),
        original_body: body.clone(),
        stream: rawjson::get(&String::from_utf8_lossy(&body), "stream").bool(),
        body,
        alt: None,
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: Default::default(),
        request_path: String::new(),
        headers,
        caller: Caller {
            principal: "fixture-client-key".into(),
            source: "authorization",
            provider: String::new(),
        },
    }
}

#[tokio::test]
async fn messages_effort_precedence_respects_credential_and_identity() {
    for (mode, expected) in [
        ("native", Some("high")),
        ("oauth", None),
        ("bearer", None),
        ("first-party", None),
        ("cloaked", None),
        ("fingerprinted", None),
    ] {
        let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
        let token = if mode == "oauth" {
            "sk-ant-oat01-local-test"
        } else {
            "local-test"
        };
        let mut credential = Credential::from_file(
            Path::new("/auth"),
            Path::new("/auth/fixture.json"),
            serde_json::json!({
                "type":"claude", "access_token":token,
                "account_uuid":"aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
                "claude_device_ids":["0123456789abcdef".repeat(4)]
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .unwrap();
        if !matches!(mode, "oauth" | "bearer") {
            credential.attributes.insert("api_key".into(), token.into());
        }
        if mode != "first-party" {
            credential
                .attributes
                .insert("base_url".into(), "http://127.0.0.1:1".into());
        }
        match mode {
            "cloaked" => {
                credential.attributes.insert("cloak_mode".into(), "always".into());
            }
            "fingerprinted" => {
                credential
                    .attributes
                    .insert("fingerprint_profile".into(), "claude-code-cli".into());
            }
            _ => {}
        }
        let mut req = request(&serde_json::json!({
            "request_body": r#"{"model":"glm-5.3","max_tokens":64,"messages":[{"role":"user","content":"hi"}],"thinking":{"type":"disabled"},"output_config":{"effort":"high"}}"#,
            "request_headers": [], "path": "/v1/messages"
        }));
        req.model = "glm-5.3".into();
        let cfg = Config::parse("").unwrap();
        let ctx = Ctx::new(
            &executor,
            &credential,
            (&req.model, None, None),
            &cfg,
            Default::default(),
        );
        let prepared = ctx
            .prepare_messages(&Input::of(&req), &req.body, &req.original_body, false)
            .await
            .unwrap();
        let body: Value = serde_json::from_str(&prepared.body).unwrap();
        assert_eq!(body["output_config"]["effort"].as_str(), expected, "{mode}");
    }
}

#[tokio::test]
async fn pipeline_reproduces_go_upstream_captures() {
    let captures: Value = serde_json::from_str(include_str!("../testdata/go_captures.json")).unwrap();
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let credential = harness_credential();
    let cfg = Config::parse("").unwrap();
    for case in captures["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let req = enrich(request(case));
        let mut ctx = Ctx::new(
            &executor,
            &credential,
            (
                req.model.as_str(),
                req.resolved_model.as_ref(),
                req.execution_session.as_deref(),
            ),
            &cfg,
            Default::default(),
        );
        ctx.today = "2026-10-02".into();
        let translated =
            translate::request(&req, ctx.codex, &ctx.base_model, ctx.is_compat, ctx.tool_search()).unwrap();
        let prepared = if req.operation == Operation::CountTokens {
            let baseline = translate::count_original(
                &req,
                &translated,
                ctx.codex,
                &ctx.base_model,
                ctx.is_compat,
                ctx.tool_search(),
            )
            .unwrap();
            ctx.prepare_count(&Input::of(&req), &translated, &baseline)
                .await
                .unwrap()
        } else {
            let original = translate::original(
                &req,
                &translated,
                ctx.codex,
                &ctx.base_model,
                ctx.is_compat,
                ctx.tool_search(),
            )
            .unwrap();
            ctx.prepare_messages(&Input::of(&req), &translated, &original, req.stream)
                .await
                .unwrap()
        };
        assert_eq!(prepared.body, case["upstream_body"].as_str().unwrap(), "{name}: body");
        let go: Vec<(String, String)> = case["upstream_headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned()))
            .filter(|(k, _)| k != "Host" && k != "Content-Length")
            .collect();
        let names = |h: &[(String, String)]| h.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>();
        assert_eq!(names(&prepared.headers), names(&go), "{name}: header order and casing");
        for ((k, ours), (_, theirs)) in prepared.headers.iter().zip(&go) {
            if k == "x-client-request-id" {
                assert!(uuid::Uuid::parse_str(ours).is_ok(), "{name}: request id");
                continue;
            }
            assert_eq!(ours, theirs, "{name}: {k}");
        }
        let order: Vec<_> = case["upstream_headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h[0].as_str().unwrap())
            .collect();
        assert_eq!(
            prepared.order, order,
            "{name}: wire order including Host/Content-Length"
        );
    }
}

#[tokio::test]
async fn custom_origin_count_is_refused_without_sending_credentials() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    // A first-party default must not override the credential's custom origin.
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude.json"),
        serde_json::json!({"type":"claude","access_token":"sk-ant-oat-fake"})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    credential.attributes.insert("base_url".into(), base);
    let body = Bytes::from_static(br#"{"model":"claude","messages":[{"role":"user","content":"Hello."}]}"#);
    let req = ExecRequest {
        operation: Operation::CountTokens,
        source_format: Format::Claude,
        response_format: Format::Claude,
        requested_model: "claude".into(),
        model: "claude".into(),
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
        headers: Default::default(),
        caller: Caller {
            principal: "fake-client".into(),
            source: "x-api-key",
            provider: String::new(),
        },
    };
    // No local tokenizer: the destination without a token-counting endpoint refuses.
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        executor.execute(&credential, req, &Config::parse("").unwrap()),
    )
    .await
    .unwrap()
    .err()
    .expect("a refusal");
    assert!(crate::pipeline::refused_local_count(&error), "{error:?}");
    assert!(
        tokio::time::timeout(Duration::from_millis(20), listener.accept())
            .await
            .is_err()
    );
}

/// A cloaked API key keeps the caller's system prompt where the next turn finds it:
/// in a system turn after the first user message, on the first turn and every later
/// one, as for an OAuth login. Go v8.0.27 keeps it top-level while that user message
/// ends the conversation and moves it on the second turn, which then misses the cache
/// from the Claude Code identity block on (docs/DIFFERENCES-FROM-GO.md).
#[tokio::test]
async fn api_key_cloak_keeps_the_caller_prompt_in_place_across_turns() {
    let (base, sent) = recording_upstream().await;
    let executor = ClaudeExecutor::with_client(wreq::Client::new(), DEFAULT_BASE_URL);
    let mut credential = Credential::from_file(
        Path::new("/fake"),
        Path::new("/fake/claude-api-key.json"),
        serde_json::json!({"type": "claude"}).as_object().unwrap().clone(),
    )
    .unwrap();
    for (key, value) in [
        ("api_key", "fake-gateway-key"),
        ("base_url", &base),
        ("cloak_mode", "always"),
    ] {
        credential.attributes.insert(key.into(), value.into());
    }
    let cfg = Config::parse("").unwrap();
    let first = r#"{"role":"user","content":"Port the cache fixes."}"#;
    let second =
        format!(r#"{first},{{"role":"assistant","content":"Half done."}},{{"role":"user","content":"Go on."}}"#);
    let third = format!(r#"{second},{{"role":"assistant","content":"Done."}},{{"role":"user","content":"Report."}}"#);
    for messages in [first, &second, &third] {
        let body = format!(
            r#"{{"model":"claude-opus-5-5","max_tokens":64,"system":"You are a coding agent.","messages":[{messages}]}}"#
        );
        drain(&executor, &credential, &cfg, client_request(body, Default::default())).await;
    }
    let sent = sent.lock().unwrap();
    let [one, two, three] = &sent[..] else {
        panic!("{} requests", sent.len());
    };
    // The system blocks, the first user message and the caller's system turn.
    let prefix = |body: &str| {
        let mut out = rawjson::get(body, "system").json().to_owned();
        for message in rawjson::get(body, "messages").array().iter().take(2) {
            out.push_str(message.json());
        }
        out
    };
    assert_eq!(prefix(two), prefix(one));
    assert_eq!(prefix(three), prefix(one));
    assert_eq!(
        rawjson::get(one, "system").array().len(),
        2,
        "billing and identity only"
    );
    assert_eq!(rawjson::get(one, "messages.1.role").str(), "system");
    assert_eq!(
        rawjson::string(one, "messages.1.content.0.text"),
        "You are a coding agent."
    );
}

/// The old route, which force-mapped aliases still take, invents no `max_tokens` (owner Q-H):
/// only the `model-catalog` default or a registered limit fills a missing one.
#[test]
fn a_missing_max_tokens_takes_only_a_configured_limit() {
    let without = r#"{"model":"m","messages":[]}"#;
    let with = r#"{"model":"m","max_tokens":8,"messages":[]}"#;
    let catalog = "model-catalog: [{match: m, overrides: {default-max-tokens: 4096}}]";
    let other = "model-catalog: [{match: n, overrides: {default-max-tokens: 4096}}]";
    // (body, config, sent max_tokens); the unit test installs no registry.
    let rows = [
        (without, catalog, Some(4096)),
        (without, other, None),
        (without, "", None),
        (with, catalog, Some(8)),
    ];
    for (body, yaml, want) in rows {
        let cfg = Config::parse(yaml).unwrap();
        let catalog = ck_config::model_catalog::catalog(&cfg);
        let got = default_max_tokens(body.to_owned(), || execute::max_tokens_for(&catalog, "m"));
        let got: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(got["max_tokens"].as_i64(), want, "{body} {yaml}");
    }
}
