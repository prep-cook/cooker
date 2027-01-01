use super::*;

const COMPACT: &str = "/v1/responses/compact";
const COUNT: &str = "/v1/responses/input_tokens";
const ALIAS: &str = "summary-test";
const REPLAY: &str = "Context summary from previous turns:\n";
const GEMINI_TEXT: &str = "A summary from the Gemini route.";

#[derive(Clone, Copy)]
enum Route {
    Messages,
    Chat,
}

impl Route {
    async fn runtime(self, upstream: &StreamUpstream, extra: &str) -> Arc<Runtime> {
        let entry = match self {
            Self::Messages => format!(
                "claude:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}]",
                upstream.url()
            ),
            // The loopback mock is the HTTP proxy and answers without connecting to the host.
            Self::Chat => format!(
                "openai-compatibility:\n    - {{name: relay, base-url: 'http://api.deepseek.com/v1', keys: [{{api-key: fixture, proxy-url: '{}'}}]",
                upstream.url()
            ),
        };
        crate::testing::runtime(&format!(
            "access: {{api-keys: [demo-key]}}\nrouting: {{cooldown: {{disable-cooling: true}}}}\napi-keys:\n  {entry}, models: [{{name: relay-model, alias: {ALIAS}}}]}}\n{extra}"
        )).await
    }

    fn summary(self) -> Value {
        match self {
            Self::Messages => json!({"id":"msg_1","type":"message","role":"assistant","model":"relay-model",
                "content":[{"type":"text","text":SUMMARY}],"stop_reason":"end_turn",
                "usage":{"input_tokens":3,"cache_read_input_tokens":2,"output_tokens":2}}),
            Self::Chat => json!({"id":"chat_1","object":"chat.completion","model":"relay-model",
                "choices":[{"index":0,"message":{"role":"assistant","content":SUMMARY},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,
                    "prompt_tokens_details":{"cached_tokens":2}}}),
        }
    }

    fn next_reply(self) -> Reply {
        match self {
            Self::Messages => Reply::sse(concat!(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_2\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"relay-model\",\"content\":[],\"usage\":{\"input_tokens\":5,\"output_tokens\":0}}}\n\n",
                "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
                "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
                "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
                "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            )),
            Self::Chat => Reply::json(
                r#"{"id":"resp_2","object":"response","created_at":5,"model":"relay-model","status":"completed","output":[{"id":"msg_2","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[]}]}]}"#,
            ),
        }
    }

    fn assert_upload(self, captured: &super::super::stream_upstream::Captured) -> Value {
        let path = match self {
            Self::Messages => "/v1/messages",
            Self::Chat => "/v1/chat/completions",
        };
        assert!(
            captured.path.split('?').next().unwrap().ends_with(path),
            "{}",
            captured.path
        );
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_ne!(body["stream"], true, "{body}");
        for key in ["tools", "tool_choice", "response_format", "metadata", "compaction"] {
            assert!(body.get(key).is_none(), "{key}: {body}");
        }
        assert!(
            !captured
                .body
                .windows(b"compaction_trigger".len())
                .any(|w| w == b"compaction_trigger")
        );
        assert!(
            body["messages"]
                .to_string()
                .contains("Please provide a concise and comprehensive summary"),
            "{body}"
        );
        body
    }
}

async fn gemini_item() -> Value {
    let mut summary = answer();
    summary["candidates"][0]["content"]["parts"][0]["text"] = json!(GEMINI_TEXT);
    let upstream = StreamUpstream::start([Reply::json(summary.to_string())]).await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", gemini(&upstream))).await;
    let (status, body) = post(&rt, RESPONSES, trigger(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str::<Value>(&body).unwrap()["output"][0].clone()
}

fn relay_trigger(stream: bool) -> Value {
    let mut body = trigger(stream);
    body["model"] = json!(ALIAS);
    body
}

fn check_summary(result: Value, object: &str) -> Value {
    assert_eq!(result["object"], object, "{result}");
    assert_eq!(result["output"].as_array().unwrap().len(), 1, "{result}");
    assert_eq!(result["usage"]["input_tokens"], 5, "{result}");
    assert_eq!(result["usage"]["output_tokens"], 2, "{result}");
    assert_eq!(result["usage"]["total_tokens"], 7, "{result}");
    assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 2, "{result}");
    let item = &result["output"][0];
    assert_eq!(item["type"], "compaction", "{result}");
    assert!(item["encrypted_content"].is_string(), "{result}");
    item.clone()
}

#[tokio::test]
async fn triggers_and_compact_return_one_sealed_item_with_usage() {
    for route in [Route::Messages, Route::Chat] {
        let upstream = StreamUpstream::start([(); 3].map(|()| Reply::json(route.summary().to_string()))).await;
        let rt = route.runtime(&upstream, "").await;
        for (path, stream) in [(RESPONSES, false), (RESPONSES, true), (COMPACT, false)] {
            let request = if path == COMPACT {
                json!({"model":ALIAS,"input":"history"})
            } else {
                relay_trigger(stream)
            };
            let (status, body) = post(&rt, path, request).await;
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
            if stream {
                let frames = events(&body);
                assert_eq!(
                    frames.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(),
                    [
                        "response.created",
                        "response.in_progress",
                        "response.output_item.added",
                        "response.output_item.done",
                        "response.completed"
                    ]
                );
                let item = check_summary(frames[4]["response"].clone(), "response");
                assert_eq!(frames[3]["item"], item);
            } else {
                check_summary(serde_json::from_str(&body).unwrap(), "response.compaction");
            }
        }
        let sent = upstream.captured();
        assert_eq!(sent.len(), 3);
        for captured in &sent {
            let body = route.assert_upload(captured);
            assert!(body["messages"].to_string().contains("history"), "{body}");
        }
    }
}

#[tokio::test]
async fn relay_and_gemini_items_replay_before_continuation_and_count() {
    let gemini = gemini_item().await;
    for route in [Route::Messages, Route::Chat] {
        let upstream = StreamUpstream::start([
            Reply::json(route.summary().to_string()),
            route.next_reply(),
            route.next_reply(),
            Reply::json(r#"{"input_tokens":9}"#),
            Reply::json(r#"{"input_tokens":9}"#),
        ])
        .await;
        let rt = route.runtime(&upstream, "").await;
        let (status, body) = post(&rt, RESPONSES, relay_trigger(false)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let local = check_summary(serde_json::from_str(&body).unwrap(), "response.compaction");
        for path in [RESPONSES, COUNT] {
            for item in [&local, &gemini] {
                let (status, body) = post(
                    &rt,
                    path,
                    json!({"model":ALIAS,"input":[item,{"role":"user","content":"continue"}]}),
                )
                .await;
                if path == COUNT && matches!(route, Route::Chat) {
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
                    assert!(body.contains("no token-counting endpoint"), "{body}");
                } else {
                    assert_eq!(status, StatusCode::OK, "{path}: {body}");
                    if path == COUNT {
                        assert_eq!(serde_json::from_str::<Value>(&body).unwrap()["input_tokens"], 9);
                    }
                }
            }
        }
        let sent = upstream.captured();
        assert_eq!(sent.len(), if matches!(route, Route::Messages) { 5 } else { 3 });
        for (index, captured) in sent[1..].iter().enumerate() {
            let body: Value = serde_json::from_slice(&captured.body).unwrap();
            let summary = format!("{REPLAY}{}", if index % 2 == 0 { SUMMARY } else { GEMINI_TEXT });
            if matches!(route, Route::Messages) {
                let system = if index < 2 {
                    &body["system"][0]["text"]
                } else {
                    &body["system"]
                };
                assert_eq!(system, &summary, "{body}");
                assert!(captured.path.split('?').next().unwrap().ends_with(if index < 2 {
                    "/messages"
                } else {
                    "/messages/count_tokens"
                }));
            } else {
                assert!(
                    body["input"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|m| { m["role"] == "developer" && m["content"] == summary }),
                    "{body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn relays_keep_tool_history_without_exposing_callable_tools() {
    let mut request = relay_trigger(true);
    request["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}},
        {"type":"web_search"}]);
    request["tool_choice"] = json!("required");
    request["text"] = json!({"format":{"type":"json_object"}});
    request["input"].as_array_mut().unwrap().splice(
        1..1,
        [
            json!({"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"call_1","output":"found"}),
        ],
    );
    for route in [Route::Messages, Route::Chat] {
        let upstream = StreamUpstream::start([Reply::json(route.summary().to_string())]).await;
        let rt = route.runtime(&upstream, "").await;
        let (status, body) = post(&rt, RESPONSES, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sent = upstream.captured();
        assert_eq!(sent.len(), 1);
        let messages = route.assert_upload(&sent[0])["messages"].clone();
        match route {
            Route::Messages => {
                assert_eq!(messages[1]["content"][0]["name"], "lookup", "{messages}");
                assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1", "{messages}");
                assert!(
                    messages[2]["content"][0]["content"].to_string().contains("found"),
                    "{messages}"
                );
            }
            Route::Chat => {
                assert_eq!(messages[1]["tool_calls"][0]["function"]["name"], "lookup", "{messages}");
                assert_eq!(messages[2]["tool_call_id"], "call_1", "{messages}");
                assert_eq!(messages[2]["content"], "found", "{messages}");
            }
        }
    }
}

#[tokio::test]
async fn relays_reject_unusable_summaries_and_unreadable_items() {
    for route in [Route::Messages, Route::Chat] {
        let mut thought = route.summary();
        let mut truncated = route.summary();
        let mut tool = route.summary();
        match route {
            Route::Messages => {
                thought["content"] = json!([{"type":"thinking","thinking":"private"}]);
                truncated["stop_reason"] = json!("max_tokens");
                tool["content"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type":"tool_use","name":"lookup","id":"tool_1","input":{}}));
            }
            Route::Chat => {
                thought["choices"][0]["message"] =
                    json!({"role":"assistant","reasoning_content":"private","content":" "});
                truncated["choices"][0]["finish_reason"] = json!("length");
                tool["choices"][0]["message"]["tool_calls"] = json!([{"type":"function","function":{"name":"lookup"}}]);
            }
        }
        let upstream = StreamUpstream::start([thought, truncated, tool].map(|v| Reply::json(v.to_string()))).await;
        let rt = route.runtime(&upstream, "").await;
        for (path, stream) in [(RESPONSES, false), (RESPONSES, true), (COMPACT, false)] {
            let request = if path == COMPACT {
                json!({"model":ALIAS,"input":"history"})
            } else {
                relay_trigger(stream)
            };
            let (status, body) = post(&rt, path, request).await;
            assert!(
                status.is_server_error() || body.contains("response.failed"),
                "{path}: {status}: {body}"
            );
            assert!(!body.contains("encrypted_content"), "{body}");
        }
        // A relay to Claude gets foreign items as Anthropic's own address does.
        let unreadable: &[&str] = match route {
            Route::Messages => &["cpa-ag-compact-v1:AA"],
            Route::Chat => &["cpa-ag-compact-v1:AA", "gAAAA-fixture"],
        };
        for encrypted in unreadable {
            for path in [RESPONSES, COMPACT, COUNT] {
                let (status, body) = post(
                    &rt,
                    path,
                    json!({"model":ALIAS,"input":[
                        {"type":"compaction","encrypted_content":encrypted},{"role":"user","content":"next"}
                    ]}),
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
            }
        }
        assert_eq!(upstream.requests(), 3);
    }
}

#[tokio::test]
async fn payload_rules_cannot_enable_tools_or_stream_a_relay_summary() {
    for route in [Route::Messages, Route::Chat] {
        let upstream = StreamUpstream::start([]).await;
        let rt = route
            .runtime(
                &upstream,
                concat!(
                    "requests:\n  payload:\n    override:\n      - models: [{name: relay-model}]\n",
                    "        params: {stream: true, tools: [{type: function, name: injected}]}\n",
                ),
            )
            .await;
        let (status, body) = post(&rt, RESPONSES, relay_trigger(true)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("without tools"), "{body}");
        assert_eq!(upstream.requests(), 0);
    }
}

#[tokio::test]
async fn native_relay_keeps_compaction_on_both_responses_endpoints() {
    let item = json!({"type":"compaction","id":"compact_1","status":"completed","encrypted_content":"upstream-opaque"});
    let native = json!({"id":"resp_1","object":"response.compaction","created_at":5,"model":"relay-model","status":"completed","output":[item]});
    let upstream = StreamUpstream::start([(); 2].map(|()| Reply::json(native.to_string()))).await;
    let rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  openai-compatibility:\n    - {{name: relay, base-url: '{}/v1', keys: [{{api-key: fixture}}], models: [{{name: relay-model, alias: {ALIAS}}}]}}\n",
        upstream.url()
    )).await;
    for (path, request) in [
        (RESPONSES, relay_trigger(false)),
        (
            COMPACT,
            json!({"model":ALIAS,"input":[item,{"role":"user","content":"next"}]}),
        ),
    ] {
        let (status, body) = post(&rt, path, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap()["output"][0]["encrypted_content"],
            "upstream-opaque"
        );
    }
    let sent = upstream.captured();
    assert_eq!(sent[0].path, RESPONSES);
    assert_eq!(
        serde_json::from_slice::<Value>(&sent[0].body).unwrap()["input"][1]["type"],
        "compaction_trigger"
    );
    assert_eq!(sent[1].path, COMPACT);
    assert_eq!(
        serde_json::from_slice::<Value>(&sent[1].body).unwrap()["input"][0]["encrypted_content"],
        "upstream-opaque"
    );
}
