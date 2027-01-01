use super::*;

const COMPACT: &str = "/v1/responses/compact";
const COUNT: &str = "/v1/responses/input_tokens";
const ALIAS: &str = "summary-test";
const REPLAY: &str = "Context summary from previous turns:\n";
const GEMINI_TEXT: &str = "A summary from the Gemini route.";
const META_MODEL: &str = "muse-spark-1.3";

#[derive(Clone, Copy)]
enum Route {
    Messages,
    Chat,
    Meta,
}

const SUMMARY_ROUTES: [Route; 3] = [Route::Messages, Route::Chat, Route::Meta];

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
            Self::Meta => format!(
                "meta:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}]",
                upstream.url()
            ),
        };
        let model = self.model();
        crate::testing::runtime(&format!(
            "access: {{api-keys: [demo-key]}}\nrouting: {{cooldown: {{disable-cooling: true}}}}\napi-keys:\n  {entry}, models: [{{name: {model}, alias: {ALIAS}}}]}}\n{extra}"
        )).await
    }

    fn model(self) -> &'static str {
        match self {
            Self::Meta => META_MODEL,
            _ => "relay-model",
        }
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
            Self::Meta => json!({"id":"resp_1","object":"response","model":META_MODEL,"status":"completed",
                "output":[{"id":"reason_1","type":"reasoning","summary":[{"type":"summary_text","text":"private"}]},
                    {"id":"msg_1","type":"message","status":"completed","role":"assistant",
                        "content":[{"type":"output_text","text":SUMMARY,"annotations":[]}]}],
                "usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7,
                    "input_tokens_details":{"cached_tokens":2},"output_tokens_details":{"reasoning_tokens":1}}}),
        }
    }

    fn reply(self, response: Value) -> Reply {
        if !matches!(self, Self::Meta) {
            return Reply::json(response.to_string());
        }
        let created = json!({"type":"response.created","response":{"id":response["id"],
            "model":META_MODEL,"status":"in_progress","output":[],"usage":null}});
        let kind = match response["status"].as_str() {
            Some("incomplete") => "response.incomplete",
            Some("failed") => "response.failed",
            _ => "response.completed",
        };
        let terminal = json!({"type":kind,"response":response});
        Reply::sse(format!("data: {created}\n\ndata: {terminal}\n\ndata: [DONE]\n\n"))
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
            Self::Meta => self.reply(json!({"id":"resp_2","object":"response","model":META_MODEL,
                "status":"completed","output":[{"id":"msg_2","type":"message","status":"completed","role":"assistant",
                    "content":[{"type":"output_text","text":"ok","annotations":[]}]}]})),
        }
    }

    fn history(self, upload: &Value) -> &Value {
        &upload[if matches!(self, Self::Meta) {
            "input"
        } else {
            "messages"
        }]
    }

    fn assert_upload(self, captured: &super::super::stream_upstream::Captured) -> Value {
        let path = match self {
            Self::Messages => "/v1/messages",
            Self::Chat => "/v1/chat/completions",
            Self::Meta => "/responses",
        };
        assert!(
            captured.path.split('?').next().unwrap().ends_with(path),
            "{}",
            captured.path
        );
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(body["stream"] == true, matches!(self, Self::Meta), "{body}");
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
            self.history(&body)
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
    for route in SUMMARY_ROUTES {
        let upstream = StreamUpstream::start([(); 3].map(|()| route.reply(route.summary()))).await;
        let rt = route.runtime(&upstream, "").await;
        for (path, stream) in [(RESPONSES, false), (RESPONSES, true), (COMPACT, false)] {
            let mut request = if path == COMPACT {
                json!({"model":ALIAS,"input":"history"})
            } else {
                relay_trigger(stream)
            };
            if matches!(route, Route::Meta) {
                request["reasoning"] = json!({"effort":"high"});
            }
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
            assert!(route.history(&body).to_string().contains("history"), "{body}");
            if matches!(route, Route::Meta) {
                assert!(body.get("max_output_tokens").is_none(), "{body}");
                assert_eq!(body["reasoning"]["effort"], "high", "{body}");
            }
        }
    }
}

#[tokio::test]
async fn relay_and_gemini_items_replay_before_continuation_and_count() {
    let gemini = gemini_item().await;
    for route in SUMMARY_ROUTES {
        let upstream = StreamUpstream::start([
            route.reply(route.summary()),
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
                if path == COUNT && !matches!(route, Route::Messages) {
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
        assert_replay_uploads(route, &upstream.captured());
        if matches!(route, Route::Meta) {
            assert_replays_on_gemini(&local).await;
        }
    }
}

fn assert_replay_uploads(route: Route, sent: &[super::super::stream_upstream::Captured]) {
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
                    .any(|m| m["role"] == "developer" && m["content"] == summary),
                "{body}"
            );
        }
    }
}

async fn assert_replays_on_gemini(item: &Value) {
    let upstream =
        StreamUpstream::start([Reply::json(answer().to_string()), Reply::json(r#"{"totalTokens":9}"#)]).await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", gemini(&upstream))).await;
    for path in [RESPONSES, COUNT] {
        let (status, body) = post(
            &rt,
            path,
            json!({"model":MODEL,"input":[item,{"role":"user","content":"next"}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
    }
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    for (index, captured) in sent.iter().enumerate() {
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        let request = if index == 0 {
            &body
        } else {
            &body["generateContentRequest"]
        };
        assert_eq!(
            request["systemInstruction"]["parts"][0]["text"],
            format!("{REPLAY}{SUMMARY}"),
            "{body}"
        );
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
    for route in SUMMARY_ROUTES {
        let upstream = StreamUpstream::start([route.reply(route.summary())]).await;
        let rt = route.runtime(&upstream, "").await;
        let (status, body) = post(&rt, RESPONSES, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let sent = upstream.captured();
        assert_eq!(sent.len(), 1);
        let upload = route.assert_upload(&sent[0]);
        let messages = route.history(&upload);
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
            Route::Meta => {
                assert_eq!(messages[1]["type"], "function_call", "{messages}");
                assert_eq!(messages[1]["name"], "lookup", "{messages}");
                assert_eq!(messages[2]["type"], "function_call_output", "{messages}");
                assert_eq!(messages[2]["call_id"], "call_1", "{messages}");
                assert_eq!(messages[2]["output"], "found", "{messages}");
            }
        }
    }
}

#[tokio::test]
async fn relays_reject_unusable_summaries_and_unreadable_items() {
    for route in SUMMARY_ROUTES {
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
            Route::Meta => {
                thought["output"].as_array_mut().unwrap().pop();
                truncated["status"] = json!("incomplete");
                truncated["incomplete_details"] = json!({"reason":"max_output_tokens"});
                tool["output"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"id":"tool_1","type":"function_call",
                    "name":"lookup","call_id":"call_1","arguments":"{}"}));
            }
        }
        let upstream = StreamUpstream::start([thought, truncated, tool].map(|v| route.reply(v))).await;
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
            Route::Chat | Route::Meta => &["cpa-ag-compact-v1:AA", "gAAAA-fixture"],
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
                assert!(!body.contains("no token-counting endpoint"), "{path}: {body}");
            }
        }
        assert_eq!(upstream.requests(), 3);
    }
}

#[tokio::test]
async fn payload_rules_cannot_enable_tools_or_change_summary_stream_mode() {
    for route in SUMMARY_ROUTES {
        let upstream = StreamUpstream::start([]).await;
        for params in [
            "tools: [{type: function, name: injected}]",
            "tool_choice: auto",
            if matches!(route, Route::Meta) {
                "stream: false"
            } else {
                "stream: true"
            },
        ] {
            let rt = route.runtime(&upstream, &format!(
                "requests:\n  payload:\n    override:\n      - models: [{{name: {}}}]\n        params: {{{params}}}\n",
                route.model(),
            )).await;
            let (status, body) = post(&rt, RESPONSES, relay_trigger(true)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{params}: {body}");
            assert!(body.contains("without tools"), "{params}: {body}");
            assert_eq!(upstream.requests(), 0);
        }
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

#[tokio::test]
async fn meta_sign_in_summary_charges_once() {
    let route = Route::Meta;
    let upstream = StreamUpstream::start([route.reply(route.summary())]).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(
        &dir,
        "observability: {usage: {usage-statistics-enabled: true}}\n",
        "meta",
    )
    .await;
    let login = json!({"type":"meta","access_token":"fake-access","expired":"2099-01-01T00:00:00Z",
        "base_url":upstream.url()});
    let auth = &rt.config().auth_dir;
    let credential = ck_provider::credentials::from_file(auth, &auth.join("meta.json"), login.to_string().as_bytes());
    assert!(rt.store().add_runtime(credential.unwrap().unwrap()));
    rt.usage_queue().configure(true, &rt.config());
    let mut request = trigger(false);
    request["model"] = json!(META_MODEL);
    let (status, body) = post(&rt, RESPONSES, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        result["usage"]["output_tokens_details"]["reasoning_tokens"], 1,
        "{result}"
    );
    check_summary(result, "response.compaction");
    rt.tasks.close();
    rt.tasks.wait().await;
    let records = rt.usage_queue().pop_oldest(2);
    assert_eq!(records.len(), 1);
    let record: Value = serde_json::from_slice(&records[0]).unwrap();
    assert_eq!(record["tokens"]["total_tokens"], 7);
    assert_eq!(record["failed"], false);
    assert_eq!(upstream.requests(), 1);
    assert_seven_tokens_are_saved(&counts, writer).await;
}

#[tokio::test]
async fn meta_summary_preserves_failure_classification() {
    let route = Route::Meta;
    let mut response = route.summary();
    response["status"] = json!("failed");
    response["error"] = json!({"code":429,"message":"subscription quota exhausted"});
    let upstream = StreamUpstream::start([(); 2].map(|()| route.reply(response.clone()))).await;
    let rt = route.runtime(&upstream, "").await;
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    for request in [json!({"model":ALIAS,"input":"history"}), relay_trigger(false)] {
        let (status, body) = post(&rt, RESPONSES, request).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert!(!body.contains("encrypted_content"), "{body}");
    }
    rt.tasks.close();
    rt.tasks.wait().await;
    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(
        matches!(&results[..], [(true, Selected::Failure(ordinary)), (true, Selected::Failure(summary))]
        if ordinary == summary && summary.status == 429 && summary.credential_scoped),
        "{results:?}"
    );
    assert_eq!(upstream.requests(), 2);
}
