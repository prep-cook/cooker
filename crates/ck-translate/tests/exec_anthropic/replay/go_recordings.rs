//! Recorded Go replay sequences and old-route wire parity.

use super::*;

/// The old route's normalizers still shape a replayed request (sampling, thinking history): the
/// contract path sends it upstream exactly as the old arm did.
#[tokio::test]
async fn a_replayed_request_reaches_the_upstream_as_the_old_route_sent_it() {
    let body = json!({"model": "m", "max_tokens": 64, "temperature": 0.5, "top_p": 0.9, "messages": [
        {"role": "user", "content": "hi"},
        {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "unsigned", "signature": ""}, {"type": "text", "text": "ok"}]},
        {"role": "user", "content": "more"},
    ]});
    let bytes = serde_json::to_vec(&body).unwrap();
    let upstream = StreamUpstream::start([Reply::json(MESSAGE), Reply::json(MESSAGE)]).await;
    let fixture = session_fixture(&upstream, SONNET, "5a1f3c2e-0009-4222-8333-444455556666");
    let key = ReplayKey::new(&fixture);
    let mut old = fixture.old_request(&bytes, OldOperation::Generate, UsageSink::default());
    old.resolved_model = Some(key.compat.clone());
    let cfg = &fixture.exchange.cfg;
    fixture.executors.claude.execute(&key.key, old, cfg).await.unwrap();
    turn(&fixture, &key.attempt(&fixture), &bytes).await.unwrap();
    let captured = upstream.captured();
    let (old, new) = (&captured[0], &captured[1]);
    assert_eq!(String::from_utf8_lossy(&new.body), String::from_utf8_lossy(&old.body));
    let sent: Value = serde_json::from_slice(&new.body).unwrap();
    assert_ne!(
        sent["messages"], body["messages"],
        "the old route sanitized the history: {sent}"
    );
}

/// Replaces values Go and Rust generate independently (random device/session IDs in non-CLI
/// fake user IDs, the CCH over them, the date and a fresh fake user ID) with fixed markers.
fn normalize_replay(text: &str) -> String {
    let device = regex::Regex::new(r#"(device_id\\?":\\?")[0-9a-f]{64}"#).unwrap();
    let session = regex::Regex::new(r#"(session_id\\?":\\?")[0-9a-f-]{36}"#).unwrap();
    let cch = regex::Regex::new(r"cch=[0-9a-f]{5};").unwrap();
    let date = regex::Regex::new(r"Today's date is \d{4}-\d{2}-\d{2}").unwrap();
    let user = regex::Regex::new(r#"("user_id":")(?:[^"\\]|\\.)*""#).unwrap();
    let text = device.replace_all(text, "${1}<device>");
    let text = session.replace_all(&text, "${1}<session>");
    let text = cch.replace_all(&text, "cch=<cch>;");
    let text = date.replace_all(&text, "Today's date is <date>");
    user.replace_all(&text, "${1}<user>\"").into_owned()
}

/// Go's in-process compat replay across six requests (store, restore, store cloaked, a local
/// refusal that keeps the cache, an upstream refusal that clears it, then nothing restored),
/// through the contract path against a local upstream that answers like Go's capture: each
/// request reaches the upstream exactly as Go sent it.
#[tokio::test]
async fn the_go_replay_sequence_reaches_the_upstream_as_go_sent_it() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../ck-provider/src/claude/testdata/go_executor.json"
    ))
    .unwrap();
    let steps: Vec<&Value> = fixture["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["name"].as_str().unwrap().starts_with("replay-"))
        .collect();
    assert_eq!(steps.len(), 6);
    let replies: Vec<Reply> = steps
        .iter()
        .filter(|s| s["upstream"].as_array().is_some_and(|u| !u.is_empty()))
        .map(|s| {
            let status = s["reply"]["status"].as_u64().unwrap() as u16;
            Reply::status(
                status,
                "application/json",
                s["reply"]["body"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    let upstream = StreamUpstream::start(replies).await;
    // The upstream is an HTTP proxy, so the credential keeps Go's gateway base URL (the config
    // key match that binds is-compat uses it).
    let client = wreq::Client::builder()
        .proxy(wreq::Proxy::http(upstream.url().as_str()).unwrap())
        .build()
        .unwrap();
    let root = std::env::temp_dir().join(format!("cooker-claude-replay-contract-{}", std::process::id()));
    std::fs::create_dir_all(&root).unwrap();
    let executors = || ck_provider::Executors {
        claude: ClaudeExecutor::with_client(client.clone(), ck_provider::claude::DEFAULT_BASE_URL),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    };
    for (step, scenario) in steps.iter().enumerate() {
        let (exchange, body) = replay_exchange(scenario, &root);
        let info = scenario["resolved_info"].as_object().unwrap().clone();
        let resolved = ResolvedModel {
            info: ck_provider::registry::ModelInfo::from_raw(info).unwrap(),
            source: ResolvedSource::ApiKey,
        };
        let fixture = Fixture {
            streams: Streams::new(),
            exchange,
            executors: executors(),
        };
        let attempt = Attempt {
            resolved_model: Some(&resolved),
            ..fixture.exchange.attempt()
        };
        let sent = upstream.requests();
        let mut request = fixture.streams.request();
        let outcome = replay_outcome(&fixture, &attempt, &mut request, body).await;
        assert_go_scenario(scenario, step, outcome, &upstream, sent);
    }
    let _ = std::fs::remove_dir_all(root);
}

fn assert_go_scenario(
    scenario: &Value,
    step: usize,
    outcome: Result<(), String>,
    upstream: &StreamUpstream,
    sent: usize,
) {
    match scenario["error_status"].as_u64() {
        Some(status) => {
            let error = outcome.expect_err("Go failed this step");
            assert!(
                error == format!("status {status}") || error.starts_with("fence:"),
                "step {step}: {error}"
            );
        }
        None => outcome.unwrap_or_else(|e| panic!("step {step}: {e}")),
    }
    let go = scenario["upstream"][0]["body"].as_str();
    let rust = upstream
        .captured()
        .get(sent)
        .map(|c| String::from_utf8(c.body.clone()).unwrap());
    assert_eq!(rust.is_some(), go.is_some(), "step {step}: upstream request");
    if let (Some(rust), Some(go)) = (rust, go) {
        assert_eq!(normalize_replay(&rust), normalize_replay(go), "step {step}");
    }
}

fn replay_exchange<'a>(scenario: &'a Value, root: &std::path::Path) -> (Exchange, &'a [u8]) {
    let text = scenario["config"]
        .as_str()
        .unwrap()
        .replace("AUTH_DIR", root.to_str().unwrap());
    let mut cfg = ck_config::Config::parse(&text).unwrap();
    cfg.auth_dir = root.to_path_buf();
    let credential = ck_provider::credentials::load(&cfg)
        .into_iter()
        .find(|c| c.provider == "claude")
        .unwrap();
    let body = scenario["body"].as_str().unwrap().as_bytes();
    let mut exchange = Exchange::new(credential, scenario["model"].as_str().unwrap(), MESSAGES);
    exchange.cfg = cfg;
    exchange.headers = scenario["headers"]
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
    exchange.caller.principal = scenario["client_key"].as_str().unwrap().into();
    // The server's session facts (old `enrich`).
    {
        use ck_provider::session::{self as shared, Meta};
        let scope = shared::caller_scope(&exchange.caller.principal);
        exchange.derived_session = shared::derived_id(
            ck_provider::format::Format::Claude,
            &exchange.headers,
            body,
            None,
            &scope,
        );
        let meta = Meta {
            execution_session: None,
            derived: exchange.derived_session.as_deref(),
        };
        let id = shared::extract_session_id(&exchange.headers, body, &meta);
        exchange.session = (!id.is_empty()).then(|| shared::bound_session_identity(&id));
    }
    (exchange, body)
}

async fn replay_outcome(
    fixture: &Fixture,
    attempt: &Attempt<'_>,
    request: &mut Writer,
    body: &[u8],
) -> Result<(), String> {
    let (store, id) = (&fixture.streams.store, identity(Direction::Request));
    let mut ingress = anthropic::request::Ingress::new(request, store, id, Operation::Generate, LIMIT).unwrap();
    ingress.advance(request, body).unwrap();
    let fenced = ingress
        .finish(request, &ck_provider::codec::ClientCapability)
        .and_then(|fenced| fixture.executors.refence(attempt, fenced.view()));
    match fenced {
        // The fence refuses what Go refused locally.
        Err(error) => Err(format!("fence: {error:?}")),
        Ok(validated) => {
            let mut handle = fixture.exchange.request_with(validated, body);
            let response = fixture.streams.response(request);
            let readers = fixture.streams.readers(response.id());
            match fixture
                .executors
                .start(attempt, &mut handle, request, response, readers)
                .await
            {
                Ok(started) => started
                    .producer
                    .await
                    .unwrap()
                    .map_err(|e| format!("status {}", e.status)),
                Err(error) => Err(format!("status {}", error.status)),
            }
        }
    }
}

/// The content blocks an Anthropic SSE body completes, folded as a client SDK folds them.
fn folded_content(body: &str) -> Value {
    let mut blocks: Vec<Value> = Vec::new();
    let mut arguments: Vec<String> = Vec::new();
    for (name, data) in sse(body) {
        match name.as_str() {
            "content_block_start" => {
                blocks.push(data["content_block"].clone());
                arguments.push(String::new());
            }
            "content_block_delta" => {
                let index = data["index"].as_u64().unwrap() as usize;
                let delta = &data["delta"];
                match delta["type"].as_str().unwrap() {
                    "input_json_delta" => arguments[index].push_str(delta["partial_json"].as_str().unwrap()),
                    kind => {
                        let field = match kind {
                            "text_delta" => "text",
                            "thinking_delta" => "thinking",
                            _ => "signature",
                        };
                        let text = blocks[index][field].as_str().unwrap_or_default().to_owned();
                        blocks[index][field] = json!(text + delta[field].as_str().unwrap());
                    }
                }
            }
            "content_block_stop" => {
                let index = data["index"].as_u64().unwrap() as usize;
                if !arguments[index].is_empty() {
                    blocks[index]["input"] = serde_json::from_str(&arguments[index]).unwrap();
                }
            }
            _ => {}
        }
    }
    json!(blocks)
}

/// Every replay execution Go recorded (`claude_thinking_replay_test.go`: seven buffered calls,
/// two streamed ones that end with `message_stop` and no `message_delta`) on the contract arm:
/// each reaches the upstream with the history Go restored, ends as Go's ended, renders to the
/// Anthropic client the message Go relayed (every other client egress reads it too), and
/// reports no usage, as the recordings carry none.
#[tokio::test]
async fn the_recorded_go_replay_executions_restore_and_render_as_go_did() {
    let data: Value =
        serde_json::from_str(include_str!("../../../../ck-provider/src/claude/testdata/go_unit.json")).unwrap();
    let tests = data["files"]["claude_thinking_replay_test.go"].as_object().unwrap();
    let mut ran = 0;
    for (test, records) in tests {
        let records: Vec<&Value> = records
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| matches!(r["fn"].as_str(), Some("execute" | "execute_stream")))
            .collect();
        let replies: Vec<Reply> = records
            .iter()
            .flat_map(|r| r["exchanges"]["exchanges"].as_array().unwrap())
            .map(|x| {
                let body = x["response_body"].as_str().unwrap().to_owned();
                let kind = if body.contains("event: ") {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                Reply::status(recorded_status(&x["status"]) as u16, kind, body)
            })
            .collect();
        let upstream = StreamUpstream::start(replies).await;
        let fixture = session_fixture(&upstream, "claude-synthetic-4772", &format!("go-replay-{test}"));
        let key = ReplayKey::new(&fixture);
        let attempt = key.attempt(&fixture);
        for (i, record) in records.iter().enumerate() {
            ran += 1;
            assert_recorded_turn(&upstream, &fixture, &attempt, record, &format!("{test}/{i}")).await;
        }
    }
    assert_eq!(ran, 9);
}

fn recorded_status(value: &Value) -> u64 {
    value
        .as_u64()
        .unwrap_or_else(|| value.as_str().unwrap().parse().unwrap())
}

async fn assert_recorded_turn(
    upstream: &StreamUpstream,
    fixture: &Fixture,
    attempt: &Attempt<'_>,
    record: &Value,
    at: &str,
) {
    let stream = record["fn"] == "execute_stream";
    // The unit vectors leave out the client envelope; a valid one is added.
    let mut body: Value = serde_json::from_str(record["request"]["payload"].as_str().unwrap()).unwrap();
    body["model"] = json!(fixture.exchange.model);
    body["max_tokens"] = json!(100);
    body["stream"] = json!(stream);
    let sent = upstream.requests();
    let (outcome, id, stream_out) = turn_kept(fixture, attempt, &serde_json::to_vec(&body).unwrap()).await;
    let exchange = &record["exchanges"]["exchanges"][0];
    let go: Value = serde_json::from_str(exchange["body"].as_str().unwrap()).unwrap();
    let rust: Value = serde_json::from_slice(&upstream.captured()[sent].body).unwrap();
    assert_eq!(rust["messages"], go["messages"], "{at}: the history Go restored");
    match record["result"]["error"].as_object() {
        Some(error) => {
            let error_out = outcome.expect_err(at);
            assert_eq!(u64::from(error_out.status), recorded_status(&error["status"]), "{at}");
            let message: Value = serde_json::from_str(error["message"].as_str().unwrap()).unwrap();
            let body: Value = serde_json::from_slice(&error_out.body).unwrap();
            assert_eq!(body, message, "{at}");
        }
        None => {
            outcome.unwrap_or_else(|e| panic!("{at}: {} {}", e.status, String::from_utf8_lossy(&e.body)));
            let mut stream_out = stream_out.expect(at);
            let rendered = fixture.egress(id, &mut stream_out, BodyMode::Buffered).await;
            let usage = settled_usage(fixture, &stream_out, id).await;
            assert!(usage.is_none(), "{at}: no usage is made up: {usage:?}");
            let rendered: Value = serde_json::from_slice(&rendered).unwrap();
            if stream {
                let relayed = exchange["response_body"].as_str().unwrap();
                assert_eq!(rendered["content"], folded_content(relayed), "{at}");
                // No stop reason came: the client reads the ordinary end of turn.
                assert_eq!(rendered["stop_reason"], "end_turn", "{at}");
            } else {
                let relayed: Value = serde_json::from_str(record["result"]["payload"].as_str().unwrap()).unwrap();
                for member in ["id", "model", "content", "stop_reason"] {
                    assert_eq!(rendered[member], relayed[member], "{at}: {member}");
                }
            }
        }
    }
}
