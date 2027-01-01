use super::*;

const CHAT_ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const COMPACT_ANSWER: &str = r#"{"id":"c","object":"response.compaction","created_at":4,"model":"up-model","output":[{"id":"i","type":"compaction","encrypted_content":"opaque"}]}"#;

fn history(protocol: &str) -> Value {
    match protocol {
        "chat" => json!({"model":"client-model","messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","tool_calls":[{"id":"c1","type":"function","function":{"name":"get","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"ok"},
            {"role":"assistant","content":"done"}
        ]}),
        "responses" => json!({"model":"client-model","input":[
            {"role":"user","content":"hi"},
            {"type":"function_call","call_id":"c1","name":"get","arguments":"{}"},
            {"type":"function_call_output","call_id":"c1","output":"ok"},
            {"role":"assistant","content":"done"}
        ]}),
        "anthropic" => json!({"model":"client-model","max_tokens":64,"messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"get","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","content":"ok"}]},
            {"role":"assistant","content":"done"}
        ]}),
        "gemini" => json!({"contents":[
            {"role":"user","parts":[{"text":"hi"}]},
            {"role":"model","parts":[{"functionCall":{"id":"c1","name":"get","args":{}}}]},
            {"role":"user","parts":[{"functionResponse":{"id":"c1","name":"get","response":{"output":"ok"}}}]},
            {"role":"model","parts":[{"text":"done"}]}
        ]}),
        _ => unreachable!(),
    }
}

fn chat_accepts(body: &[u8]) -> bool {
    let body: Value = serde_json::from_slice(body).unwrap();
    body["reasoning_effort"] == "none"
        || body["messages"].as_array().unwrap().iter().all(|message| {
            !message["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
                || message["reasoning_content"].is_string()
        })
}

/// What the endpoint answered on 2027-01-02: text that is not empty, before the first
/// message or call of the turn.
fn responses_accepts(body: &[u8]) -> bool {
    let body: Value = serde_json::from_slice(body).unwrap();
    if body["reasoning"]["effort"] == "none" {
        return true;
    }
    let (mut spoken, mut reasoned) = (false, false);
    for item in body["input"].as_array().unwrap() {
        match item["type"].as_str() {
            Some("reasoning") => {
                reasoned |= !spoken && item["content"][0]["text"].as_str().is_some_and(|t| !t.is_empty())
            }
            Some("function_call") if !reasoned => return false,
            Some("function_call") => spoken = true,
            _ if item["role"] == "assistant" => spoken = true,
            _ => (spoken, reasoned) = (false, false),
        }
    }
    true
}

fn chat_reply(stream: bool) -> Reply {
    if stream {
        Reply::sse(sse())
    } else {
        Reply::json(CHAT_ANSWER)
    }
}

fn responses_reply(stream: bool) -> Reply {
    let response = json!({"id":"r","object":"response","created_at":1,"model":"up-model","status":"completed","output":[
        {"type":"message","id":"m","role":"assistant","status":"completed","content":[{"type":"output_text","text":"hello","annotations":[]}]}
    ]});
    if stream {
        let created = json!({"type":"response.created","response":{"id":"r","object":"response","created_at":1,"model":"up-model","status":"in_progress","output":[]}});
        let completed = json!({"type":"response.completed","response":response});
        Reply::sse(format!(
            "event: response.created\ndata: {created}\n\nevent: response.completed\ndata: {completed}\n\n"
        ))
    } else {
        Reply::json(response.to_string())
    }
}

async fn send(
    replies: Vec<Reply>,
    model: &str,
    protocol: &str,
    operation: Operation,
    body: &Value,
    mode: BodyMode,
) -> Vec<Captured> {
    let upstream = StreamUpstream::start(replies).await;
    let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
    exchange.model = model.into();
    let (started, id, _request) = run(
        &streams,
        &exchange,
        protocol,
        operation,
        body.to_string().as_bytes(),
        64,
    )
    .await;
    let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    if operation == Operation::Generate {
        let output = egress(&streams, protocol, &mut stream, id, mode).await;
        assert!(!output.is_empty(), "{protocol}");
    }
    upstream.captured()
}

#[tokio::test]
async fn tool_histories_from_all_clients_get_chat_reasoning() {
    for protocol in ["chat", "responses", "anthropic", "gemini"] {
        for (stream, mode) in [(false, BodyMode::Buffered), (true, BodyMode::Streaming)] {
            let mut body = history(protocol);
            if protocol != "gemini" {
                body["stream"] = json!(stream);
            }
            // This executor reads Gemini's upstream in streaming mode for either client framing.
            let mut replies = vec![chat_reply(stream || protocol == "gemini").require_body(chat_accepts)];
            if protocol == "responses" {
                replies.insert(
                    0,
                    Reply::status(404, "application/json", r#"{"error":{"message":"no route"}}"#),
                );
            }
            let calls = send(replies, "deepseek-flash", protocol, Operation::Generate, &body, mode).await;
            let chat = calls.last().unwrap();
            assert_eq!(chat.path, "/v1/chat/completions");
            let sent = json_body(chat);
            let assistants: Vec<_> = sent["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] == "assistant")
                .collect();
            assert_eq!(assistants.len(), 2, "{protocol}: {sent}");
            assert_eq!(assistants[0]["reasoning_content"], "", "{protocol}: {sent}");
            assert!(assistants[1].get("reasoning_content").is_none(), "{protocol}: {sent}");
        }
    }
}

#[tokio::test]
async fn native_responses_and_compact_get_reasoning_only_for_tool_turns() {
    for (operation, stream, mode, path) in [
        (Operation::Generate, false, BodyMode::Buffered, "/v1/responses"),
        (Operation::Generate, true, BodyMode::Streaming, "/v1/responses"),
        (Operation::Compact, false, BodyMode::Buffered, "/v1/responses/compact"),
    ] {
        let mut body = history("responses");
        let said = json!({"role":"assistant","content":"I look."});
        body["input"].as_array_mut().unwrap().insert(1, said);
        if operation == Operation::Generate {
            body["stream"] = json!(stream);
        }
        let reply = if operation == Operation::Compact {
            Reply::json(COMPACT_ANSWER)
        } else {
            responses_reply(stream)
        };
        let calls = send(
            vec![reply.require_body(responses_accepts)],
            "deepseek-v4-pro",
            "responses",
            operation,
            &body,
            mode,
        )
        .await;
        assert_eq!(calls[0].path, path);
        let sent = json_body(&calls[0]);
        let items = sent["input"].as_array().unwrap();
        let kinds: Vec<_> = items.iter().filter(|item| item["type"] == "reasoning").collect();
        assert_eq!((items.len(), kinds.len()), (6, 1), "{sent}");
        assert_eq!(items[1]["content"][0]["text"], " ", "{sent}");
    }
}

#[tokio::test]
async fn history_stays_as_sent_when_thinking_is_off() {
    for (protocol, reply) in [
        ("chat", chat_reply(false).require_body(chat_accepts)),
        ("responses", responses_reply(false).require_body(responses_accepts)),
    ] {
        let mut body = history(protocol);
        body["reasoning_effort"] = json!("none");
        body["reasoning"] = json!({"effort":"none"});
        let calls = send(
            vec![reply],
            "deepseek-flash",
            protocol,
            Operation::Generate,
            &body,
            BodyMode::Buffered,
        )
        .await;
        let sent = json_body(&calls[0]).to_string();
        assert!(sent.contains("\"none\""), "{sent}");
        assert!(
            !sent.contains("reasoning_content") && !sent.contains("reasoning_text"),
            "{sent}"
        );
    }
}

#[tokio::test]
async fn reasoning_text_survives_and_foreign_encryption_stays_out() {
    let mut body = history("anthropic");
    body["messages"][1]["content"].as_array_mut().unwrap().insert(
        0,
        json!({"type":"thinking","thinking":"plan\nfrom another model","signature":""}),
    );
    let calls = send(
        vec![chat_reply(false).require_body(chat_accepts)],
        "deepseek-flash",
        "anthropic",
        Operation::Generate,
        &body,
        BodyMode::Buffered,
    )
    .await;
    assert_eq!(
        json_body(&calls[0])["messages"][1]["reasoning_content"],
        "plan\nfrom another model"
    );

    let body = json!({"model":"client-model","input":[
        {"role":"user","content":"hi"},
        {"type":"reasoning","summary":[{"type":"summary_text","text":"summary"}],
         "content":[{"type":"reasoning_text","text":"plan\nfrom another model"}]},
        {"type":"function_call","call_id":"c1","name":"get","arguments":"{}"},
        {"type":"function_call","call_id":"c2","name":"get","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"ok"},
        {"type":"function_call_output","call_id":"c2","output":"ok"},
        {"type":"reasoning","summary":[],"encrypted_content":"opaque-from-another-provider"},
        {"type":"function_call","call_id":"c3","name":"get","arguments":"{}"},
        {"type":"function_call_output","call_id":"c3","output":"ok"}
    ]});
    let calls = send(
        vec![responses_reply(false).require_body(responses_accepts)],
        "deepseek-v4-pro",
        "responses",
        Operation::Generate,
        &body,
        BodyMode::Buffered,
    )
    .await;
    let sent = json_body(&calls[0]);
    let items = sent["input"].as_array().unwrap();
    assert_eq!(items[1], body["input"][1], "{sent}");
    assert_eq!(items[2]["call_id"], "c1", "{sent}");
    assert_eq!(items[3]["call_id"], "c2", "{sent}");
    assert!(
        items.iter().all(|item| item.get("encrypted_content").is_none()),
        "{sent}"
    );
    let third = items.iter().position(|item| item["call_id"] == "c3").unwrap();
    assert_eq!(items[third - 2]["content"][0]["text"], " ", "{sent}");
}

#[tokio::test]
async fn other_relays_do_not_get_deepseek_history() {
    for (protocol, reply) in [("chat", chat_reply(false)), ("responses", responses_reply(false))] {
        let mut body = history(protocol);
        body["model"] = json!("deepseek-client-alias");
        let calls = send(
            vec![reply],
            "up-model",
            protocol,
            Operation::Generate,
            &body,
            BodyMode::Buffered,
        )
        .await;
        let sent = json_body(&calls[0]);
        if protocol == "chat" {
            assert!(sent["messages"][1].get("reasoning_content").is_none(), "{sent}");
        } else {
            assert_eq!(sent["input"][1]["type"], "function_call", "{sent}");
        }
    }
}

#[tokio::test]
async fn the_effort_after_suffix_and_payload_rules_decides() {
    let upstream = StreamUpstream::start((0..3).map(|_| chat_reply(false).require_body(chat_accepts))).await;
    let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
    exchange.model = "deepseek-flash(max)".into();
    let mut body = history("chat");
    body["reasoning_effort"] = json!("high");
    let body = body.to_string();
    for override_effort in [None, Some("max"), Some("none")] {
        if let Some(effort) = override_effort {
            exchange.cfg = Config::parse(&format!(
                "requests:\n  payload:\n    override:\n      - models: [{{name: deepseek-flash}}]\n        params: {{reasoning_effort: {effort}}}\n"
            ))
            .unwrap();
        }
        let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, body.as_bytes(), 64).await;
        finish(&streams, started.unwrap(), id).await.0.unwrap();
    }
    let calls = upstream.captured();
    for call in &calls[..2] {
        let enabled = json_body(call);
        assert_eq!(enabled["reasoning_effort"], "max", "{enabled}");
        assert_eq!(enabled["messages"][1]["reasoning_content"], "", "{enabled}");
    }
    let disabled = json_body(&calls[2]);
    assert_eq!(disabled["reasoning_effort"], "none", "{disabled}");
    assert!(disabled["messages"][1].get("reasoning_content").is_none(), "{disabled}");
}
