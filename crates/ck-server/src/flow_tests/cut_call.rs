use super::*;

const FIRST: &str = r#"{"path":"story.txt","content":""#;
const SECOND: &str = "Once upon";
const CLAUDE_PARTS: &[&str] = &["", r#"{"path""#, r#": "stor"#, r#"y.txt""#];
const BEFORE: &str = "Here is the story.";
const CLIENTS: [Client; 4] = [Client::Responses, Client::Chat, Client::Claude, Client::Gemini];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wire {
    Claude,
    Responses,
    ResponsesJson,
    Chat,
}

impl Wire {
    fn route(self) -> (&'static str, &'static str) {
        match self {
            Self::Claude => ("claude", NEW),
            Self::Responses => ("xai", "grok-4.7"),
            Self::ResponsesJson => ("openai-compatibility", "native-cut"),
            Self::Chat => ("openai-compatibility", "deepseek-flash"),
        }
    }

    fn reply(self, stream: bool, end: Option<bool>) -> Reply {
        let (_, model) = self.route();
        match self {
            Self::Claude => messages_reply(
                model,
                stream,
                end.map(|cut| if cut { "max_tokens" } else { "tool_use" }),
                CLAUDE_PARTS,
                end != Some(true),
            ),
            Self::Responses => responses_reply(model, end, true, false),
            Self::ResponsesJson => responses_reply(model, end, stream, false),
            Self::Chat => chat_reply(model, stream, end, false, [FIRST, SECOND]),
        }
    }
}

fn sse(events: impl IntoIterator<Item = Value>, done: bool) -> Reply {
    let mut wire = String::new();
    for event in events {
        if let Some(kind) = event["type"].as_str() {
            wire.push_str(&format!("event: {kind}\n"));
        }
        wire.push_str(&format!("data: {event}\n\n"));
    }
    if done {
        wire.push_str("data: [DONE]\n\n");
    }
    Reply::sse(wire)
}

fn messages_reply(model: &str, stream: bool, reason: Option<&str>, parts: &[&str], stopped: bool) -> Reply {
    let mut call = json!({"type":"tool_use","id":"toolu_cut","name":"write_file","input":{}});
    let mut message = json!({"id":"msg_cut","type":"message","role":"assistant","model":model,
        "content":[],"usage":{"input_tokens":5,"output_tokens":0}});
    if !stream {
        call["input"] = json!({"path":"story.txt"});
        message["content"] = json!([call]);
        message["stop_reason"] = json!(reason);
        message["usage"]["output_tokens"] = json!(32);
        return Reply::json(message.to_string());
    }
    let mut events = vec![
        json!({"type":"message_start","message":message}),
        json!({"type":"content_block_start","index":0,"content_block":call}),
        json!({"type":"ping"}),
    ];
    events.extend(parts.iter().map(|piece| {
        json!({"type":"content_block_delta","index":0,
        "delta":{"type":"input_json_delta","partial_json":piece}})
    }));
    if stopped {
        events.push(json!({"type":"content_block_stop","index":0}));
    }
    if let Some(reason) = reason {
        events.push(json!({"type":"message_delta","delta":{"stop_reason":reason,"stop_sequence":null},"usage":{"input_tokens":5,"output_tokens":32}}));
        events.push(json!({"type":"message_stop"}));
    }
    sse(events, false)
}

fn responses_reply(model: &str, end: Option<bool>, stream: bool, custom: bool) -> Reply {
    let (kind, field, event, first) = if custom {
        ("custom_tool_call", "input", "custom_tool_call_input", "Write: ")
    } else {
        ("function_call", "arguments", "function_call_arguments", FIRST)
    };
    let args = format!("{first}{SECOND}");
    let status = if end == Some(true) { "incomplete" } else { "completed" };
    let mut response = json!({"id":"resp_cut","object":"response","status":"in_progress","model":model,
        "created_at":1,"output":[]});
    let mut call = json!({"type":kind,"id":"fc_cut","call_id":"call_cut","name":"write_file",
        "status":"in_progress",(field):""});
    let text = json!({"type":"message","id":"msg_cut","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":BEFORE,"annotations":[]}]});
    let mut events = vec![
        json!({"type":"response.created","response":response}),
        json!({"type":"response.output_item.done","output_index":0,"item":text}),
        json!({"type":"response.output_item.added","output_index":1,"item":call}),
    ];
    events.extend([first, SECOND].map(|piece| {
        json!({"type":format!("response.{event}.delta"),
        "output_index":1,"item_id":"fc_cut","delta":piece})
    }));
    events.push(
        json!({"type":format!("response.{event}.done"),"output_index":1,"item_id":"fc_cut",
        (field):args}),
    );
    if end.is_some() {
        call["status"] = json!(status);
        call[field] = json!(args);
        response["status"] = json!(status);
        response["output"] = json!([text, call]);
        response["usage"] = json!({"input_tokens":5,"output_tokens":32,"total_tokens":37});
        if status == "incomplete" {
            response["incomplete_details"] = json!({"reason":"max_output_tokens"});
        }
        if !stream {
            return Reply::json(response.to_string());
        }
        events.push(json!({"type":"response.output_item.done","output_index":1,"item":call}));
        events.push(json!({"type":format!("response.{status}"),"response":response}));
    }
    sse(events, false)
}

fn chat_reply(model: &str, stream: bool, end: Option<bool>, two: bool, [first, second]: [&str; 2]) -> Reply {
    let reason = end.map(|cut| if cut { "length" } else { "tool_calls" });
    let usage = json!({"prompt_tokens":5,"completion_tokens":32,"total_tokens":37});
    let index = u64::from(two);
    let call = |args: &str| {
        json!({"index":index,"id":"call_cut","type":"function",
        "function":{"name":"write_file","arguments":args}})
    };
    if !stream {
        return Reply::json(
            json!({"id":"chatcmpl_cut","object":"chat.completion","model":model,"created":1,
            "choices":[{"index":0,"message":{"role":"assistant","content":BEFORE,
                "tool_calls":[call(&format!("{first}{second}"))]},"finish_reason":reason}],"usage":usage})
            .to_string(),
        );
    }
    let chunk = |delta: Value, reason: Option<&str>| {
        json!({"id":"chatcmpl_cut","object":"chat.completion.chunk",
        "model":model,"created":1,"choices":[{"index":0,"delta":delta,"finish_reason":reason}]})
    };
    let mut events = vec![
        chunk(json!({"role":"assistant","content":BEFORE}), None),
        chunk(json!({"tool_calls":[call(first)]}), None),
        chunk(
            json!({"tool_calls":[{"index":index,"function":{"arguments":second}}]}),
            None,
        ),
    ];
    if two {
        events.insert(
            1,
            chunk(
                json!({"tool_calls":[{"index":0,"id":"call_complete","type":"function",
            "function":{"name":"write_file","arguments":"{}"}}]}),
                None,
            ),
        );
    }
    if reason.is_some() {
        events.push(chunk(json!({}), reason));
        let mut last = chunk(json!({}), None);
        last["choices"] = json!([]);
        last["usage"] = usage;
        events.push(last);
    }
    sse(events, reason.is_some())
}

async fn setup(
    wire: Wire,
    replies: impl IntoIterator<Item = Reply>,
) -> (StreamUpstream, SocketAddr, tokio::task::JoinHandle<std::io::Result<()>>) {
    let upstream = StreamUpstream::start(replies).await;
    let (family, model) = wire.route();
    let (rt, addr, server) = serving(&format!(
        "access: {{api-keys: [demo-key]}}\nresponses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  {family}:\n    - {{name: cut, base-url: '{}/v1', keys: [{{api-key: fixture}}], models: [{{name: {model}}}]}}\n",
        upstream.url()
    )).await;
    crate::install_registry(&rt);
    (upstream, addr, server)
}

fn request(client: Client, model: &str, stream: bool) -> Value {
    let mut request = client.body(model, stream, &json!({}));
    let parameters = json!({"type":"object","properties":{"path":{"type":"string"},"content":{"type":"string"}}});
    let tool = json!({"name":"write_file","description":"Write a file","parameters":parameters});
    request["tools"] = match client {
        Client::Chat => json!([{"type":"function","function":tool}]),
        Client::Responses => json!([{"type":"function","name":"write_file","parameters":parameters}]),
        Client::Claude => json!([{"name":"write_file","input_schema":parameters}]),
        Client::Gemini => json!([{"functionDeclarations":[tool]}]),
    };
    if client == Client::Chat && stream {
        request["stream_options"] = json!({"include_usage":true});
    }
    request
}

fn read(body: &str, stream: bool) -> Vec<Value> {
    if stream {
        body.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|line| *line != "[DONE]")
            .map(|data| serde_json::from_str(data).unwrap())
            .collect()
    } else {
        vec![serde_json::from_str(body).unwrap()]
    }
}

async fn matrix(wire: Wire) {
    let cases = CLIENTS
        .into_iter()
        .flat_map(|client| [false, true].map(|stream| (client, stream)));
    // The compatible relay tries the native Responses endpoint once before falling back to Chat.
    let missing = (wire == Wire::Chat).then(|| Reply::status(404, "application/json", "{}"));
    let replies = cases.clone().map(|(client, stream)| {
        let upstream_stream = stream || (wire == Wire::Claude && client != Client::Claude) || client == Client::Gemini;
        wire.reply(upstream_stream, Some(true))
    });
    let (upstream, addr, server) = setup(wire, missing.into_iter().chain(replies)).await;
    let (_, model) = wire.route();
    for (client, stream) in cases {
        let (status, body) = client
            .post_body(addr, model, stream, &request(client, model, stream))
            .await;
        let label = format!("{wire:?} to {client:?}, stream={stream}: {body}");
        assert_eq!(
            status,
            200,
            "{label}; upstream: {:?}",
            upstream
                .captured()
                .last()
                .map(|call| (&call.path, String::from_utf8_lossy(&call.body)))
        );
        let (args, parts) = if wire == Wire::Claude {
            (CLAUDE_PARTS.concat(), CLAUDE_PARTS)
        } else {
            assert!(body.contains(BEFORE), "{label}");
            (format!("{FIRST}{SECOND}"), &[FIRST, SECOND][..])
        };
        let events = read(&body, stream);
        match client {
            Client::Responses => assert_responses(&events, stream, &args, &label),
            Client::Chat => assert_chat(&events, stream, &args, &label),
            Client::Claude => assert_messages(&events, stream, parts, "max_tokens", &label),
            Client::Gemini => assert_gemini(&events, false, &label),
        }
    }
    assert_eq!(upstream.requests(), 8 + usize::from(wire == Wire::Chat));
    server.abort();
}

fn assert_responses(events: &[Value], stream: bool, args: &str, label: &str) {
    let mut answer = events.last().unwrap();
    if stream {
        assert_eq!(answer["type"], "response.incomplete", "{label}");
        answer = &answer["response"];
        let done = events
            .iter()
            .position(|e| e["type"] == "response.function_call_arguments.done")
            .unwrap();
        assert_eq!(events[done]["arguments"], args, "{label}");
        assert_eq!(events[done + 1]["type"], "response.output_item.done", "{label}");
        assert_eq!(events[done + 1]["item"]["status"], "incomplete", "{label}");
    }
    assert_eq!(answer["status"], "incomplete", "{label}");
    assert_eq!(answer["incomplete_details"]["reason"], "max_output_tokens", "{label}");
    let call = answer["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call["arguments"], args, "{label}");
    assert_eq!(call["status"], "incomplete", "{label}");
    assert_eq!(answer["usage"]["input_tokens"], 5, "{label}");
    assert_eq!(answer["usage"]["output_tokens"], 32, "{label}");
}

fn assert_chat(events: &[Value], stream: bool, args: &str, label: &str) {
    let field = if stream { "delta" } else { "message" };
    let calls = events
        .iter()
        .filter_map(|e| e["choices"][0][field]["tool_calls"][0]["function"]["arguments"].as_str())
        .collect::<String>();
    assert_eq!(calls, args, "{label}");
    assert!(
        events.iter().any(|e| e["choices"][0]["finish_reason"] == "length"),
        "{label}"
    );
    let usage = &events.last().unwrap()["usage"];
    assert_eq!(usage["prompt_tokens"], 5, "{label}");
    assert_eq!(usage["completion_tokens"], 32, "{label}");
}

fn assert_messages(events: &[Value], stream: bool, sent: &[&str], reason: &str, label: &str) {
    if stream {
        let expected_parts: Vec<_> = sent.iter().copied().filter(|part| !part.is_empty()).collect();
        let parts = events
            .iter()
            .filter_map(|e| e["delta"]["partial_json"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(parts, expected_parts, "{label}");
        let [stop_block, end, stop_message] = &events[events.len() - 3..] else {
            unreachable!()
        };
        assert_eq!(stop_block["type"], "content_block_stop", "{label}");
        assert_eq!(end["type"], "message_delta", "{label}");
        assert_eq!(end["delta"]["stop_reason"], reason, "{label}");
        assert_eq!(end["usage"]["output_tokens"], 32, "{label}");
        let input = end["usage"]["input_tokens"]
            .as_u64()
            .or_else(|| events[0]["message"]["usage"]["input_tokens"].as_u64());
        assert_eq!(input, Some(5), "{label}");
        assert_eq!(stop_message["type"], "message_stop", "{label}");
    } else {
        let answer = &events[0];
        assert_eq!(answer["stop_reason"], reason, "{label}");
        let call = answer["content"].as_array().unwrap().last().unwrap();
        assert_eq!(call["type"], "tool_use", "{label}");
        assert_eq!(call["input"], json!({"path":"story.txt"}), "{label}");
        assert_eq!(answer["usage"]["input_tokens"], 5, "{label}");
        assert_eq!(answer["usage"]["output_tokens"], 32, "{label}");
    }
}

fn assert_gemini(events: &[Value], valid: bool, label: &str) {
    assert!(
        events
            .iter()
            .any(|e| e["candidates"][0]["finishReason"] == "MAX_TOKENS"),
        "{label}"
    );
    let found = events
        .iter()
        .filter_map(|e| e["candidates"][0]["content"]["parts"].as_array())
        .flatten()
        .any(|part| part.get("functionCall").is_some());
    assert_eq!(found, valid, "{label}");
    let usage = &events.last().unwrap()["usageMetadata"];
    assert_eq!(usage["promptTokenCount"], 5, "{label}");
    assert_eq!(usage["candidatesTokenCount"], 32, "{label}");
}

#[tokio::test]
async fn messages_cut_call() {
    matrix(Wire::Claude).await;
}

#[tokio::test]
async fn responses_cut_call() {
    matrix(Wire::Responses).await;
    let wire = Wire::ResponsesJson;
    let (_upstream, addr, server) = setup(wire, [wire.reply(false, Some(true))]).await;
    let (_, model) = wire.route();
    let (status, body) = Client::Responses
        .post_body(addr, model, false, &request(Client::Responses, model, false))
        .await;
    assert_eq!(status, 200, "{body}");
    assert_responses(&read(&body, false), false, &format!("{FIRST}{SECOND}"), &body);
    server.abort();
}

#[tokio::test]
async fn chat_cut_call() {
    matrix(Wire::Chat).await;
}

#[tokio::test]
async fn cut_call_does_not_accept_invalid_completed_or_unterminated_streams() {
    for wire in [Wire::Claude, Wire::Responses, Wire::Chat] {
        // Chat permits opaque argument text, but it must not turn into a completed Messages call.
        let client = if wire == Wire::Chat {
            Client::Claude
        } else {
            Client::Responses
        };
        let replies = [Some(false), None].map(|end| wire.reply(true, end).throttle(64, Duration::from_millis(4)));
        let (_upstream, addr, server) = setup(wire, replies).await;
        let (_, model) = wire.route();
        for end in [Some(false), None] {
            let request = request(client, model, true);
            if client == Client::Claude {
                let result = wreq::Client::new()
                    .post(format!("http://{addr}/v1/messages"))
                    .bearer_auth("demo-key")
                    .json(&request)
                    .timeout(Duration::from_secs(15))
                    .send()
                    .await
                    .unwrap();
                if let Ok(body) = result.text().await {
                    assert!(read(&body, true).iter().any(|event| event["type"] == "error"), "{body}");
                    assert!(!body.contains("event: message_stop"), "{body}");
                }
            } else {
                let (status, body) = client.post_body(addr, model, true, &request).await;
                assert_eq!(status, 200, "{wire:?} {end:?}: {body}");
                let events = read(&body, true);
                assert_eq!(
                    events.last().unwrap()["type"],
                    "response.failed",
                    "{wire:?} {end:?}: {body}"
                );
                assert!(
                    events
                        .iter()
                        .any(|e| e["type"] == "response.function_call_arguments.delta"),
                    "{body}"
                );
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn cut_call_continuation_keeps_the_output_paired_with_valid_arguments() {
    for wire in [Wire::Claude, Wire::Responses] {
        let (upstream, addr, server) = setup(wire, (0..3).map(|_| wire.reply(true, Some(true)))).await;
        let (_, model) = wire.route();
        let mut body = request(Client::Responses, model, false);
        body["store"] = json!(true);
        let (status, answer) = Client::Responses.post_body(addr, model, false, &body).await;
        assert_eq!(status, 200, "{answer}");
        let answer = &read(&answer, false)[0];
        let call = answer["output"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call")
            .unwrap();
        for paired in [true, false] {
            body["previous_response_id"] = answer["id"].clone();
            body["input"] = if paired {
                json!([{"type":"function_call_output","call_id": call["call_id"],"output":"not written"}])
            } else {
                json!("Try again")
            };
            let (status, answer) = Client::Responses.post_body(addr, model, false, &body).await;
            assert_eq!(status, 200, "{wire:?} {paired}: {answer}");
            let sent: Value = serde_json::from_slice(&upstream.captured().last().unwrap().body).unwrap();
            let id = &call["call_id"];
            let actual = match wire {
                Wire::Claude => sent["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|m| m["content"].as_array())
                    .flatten()
                    .find(|part| part["id"] == *id),
                _ => sent["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|item| item["type"] == "function_call" && item["call_id"] == *id),
            };
            if paired {
                let actual = actual.unwrap_or_else(|| panic!("{sent}"));
                if wire == Wire::Claude {
                    assert_eq!(actual["input"], json!({}), "{sent}");
                } else {
                    assert_eq!(actual["arguments"], "{}", "{sent}");
                }
                assert!(sent.to_string().contains("not written"), "{sent}");
            } else {
                assert!(actual.is_none(), "{sent}");
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn cut_custom_call_keeps_its_free_text() {
    for wire in [Wire::Claude, Wire::Responses] {
        let (_, model) = wire.route();
        let reply = if wire == Wire::Claude {
            messages_reply(
                model,
                true,
                Some("max_tokens"),
                &["", r#"{"input":"Write: "#, SECOND],
                false,
            )
        } else {
            responses_reply(model, Some(true), true, true)
        };
        let (_upstream, addr, server) = setup(wire, [reply]).await;
        let mut body = request(Client::Responses, model, true);
        body["tools"] = json!([{"type":"custom","name":"write_file","format":{"type":"text"}}]);
        let (status, answer) = Client::Responses.post_body(addr, model, true, &body).await;
        assert_eq!(status, 200, "{wire:?}: {answer}");
        let events = read(&answer, true);
        let done = events
            .iter()
            .position(|event| event["type"] == "response.custom_tool_call_input.done")
            .unwrap();
        assert_eq!(events[done]["input"], "Write: Once upon", "{wire:?}: {answer}");
        assert_eq!(events[done + 1]["item"]["status"], "incomplete", "{answer}");
        assert_eq!(events.last().unwrap()["type"], "response.incomplete", "{answer}");
        server.abort();
    }
}

#[tokio::test]
async fn cut_call_only_marks_the_last_of_two_calls_incomplete() {
    let wire = Wire::Chat;
    let (_, model) = wire.route();
    let (_upstream, addr, server) = setup(
        wire,
        [
            Reply::status(404, "application/json", "{}"),
            chat_reply(model, true, Some(true), true, [FIRST, SECOND]),
            chat_reply(model, true, Some(true), true, [FIRST, SECOND]),
            chat_reply(model, true, Some(true), true, ["[", "]"]),
        ],
    )
    .await;
    for client in [Client::Responses, Client::Gemini, Client::Gemini] {
        let (status, body) = client.post_body(addr, model, true, &request(client, model, true)).await;
        assert_eq!(status, 200, "{body}");
        let events = read(&body, true);
        if client == Client::Responses {
            let response = &events.last().unwrap()["response"];
            assert_eq!(response["status"], "incomplete", "{body}");
            let calls: Vec<_> = response["output"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["type"] == "function_call")
                .collect();
            assert_eq!(calls.len(), 2, "{body}");
            assert_eq!(calls[0]["status"], "completed", "{body}");
            assert_eq!(calls[0]["arguments"], "{}", "{body}");
            assert_eq!(calls[1]["status"], "incomplete", "{body}");
            assert_eq!(calls[1]["arguments"], format!("{FIRST}{SECOND}"), "{body}");
        } else {
            assert_gemini(&events, true, &body);
            let calls: Vec<_> = events
                .iter()
                .filter_map(|event| event["candidates"][0]["content"]["parts"].as_array())
                .flatten()
                .filter_map(|part| part.get("functionCall"))
                .collect();
            assert_eq!(calls.len(), 1, "{body}");
            assert_eq!(calls[0]["id"], "call_complete", "{body}");
        }
    }
    server.abort();
}

#[tokio::test]
async fn context_limit_cuts_call_like_an_output_limit() {
    let wire = Wire::Claude;
    let (_, model) = wire.route();
    let reply = |stopped| {
        messages_reply(
            model,
            true,
            Some("model_context_window_exceeded"),
            CLAUDE_PARTS,
            stopped,
        )
    };
    let (_upstream, addr, server) = setup(wire, [reply(false), reply(true)]).await;
    for client in [Client::Claude, Client::Responses] {
        let (status, body) = client.post_body(addr, model, true, &request(client, model, true)).await;
        assert_eq!(status, 200, "{body}");
        let events = read(&body, true);
        if client == Client::Claude {
            assert_messages(&events, true, CLAUDE_PARTS, "model_context_window_exceeded", &body);
        } else {
            assert_responses(&events, true, &CLAUDE_PARTS.concat(), &body);
        }
    }
    server.abort();
}
