use super::*;

#[tokio::test]
async fn x_search_traces_remain_server_tools() {
    for name in [
        "x_keyword_search",
        "x_semantic_search",
        "x_user_search",
        "x_thread_fetch",
    ] {
        for (kind, field, delta_type) in [
            ("custom_tool_call", "input", "response.custom_tool_call_input.delta"),
            ("function_call", "arguments", "response.function_call_arguments.delta"),
        ] {
            let item = json!({"type":kind,"id":"xs_1","call_id":"xs_call_1","name":name,field:"{\"query\":\"cooker\"}","status":"completed"});
            let body = [
            event(json!({"type":"response.created","response":response("in_progress", json!([]))})),
            event(json!({"type":"response.output_item.added","output_index":0,"item":{"type":kind,"id":"xs_1","call_id":"xs_call_1","name":name,field:"","status":"in_progress"}})),
            event(json!({"type":delta_type,"output_index":0,"item_id":"xs_1","delta":"{\"query\":\"cooker\"}"})),
            event(json!({"type":format!("{}done", delta_type.trim_end_matches("delta")),"output_index":0,"item_id":"xs_1",field:"{\"query\":\"cooker\"}"})),
            event(json!({"type":"response.output_item.done","output_index":0,"item":item})),
            event(json!({"type":"response.completed","response":response("completed", json!([item]))})),
        ].concat();
            let streams = Streams::new();
            let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
            let run = run(
                &streams,
                &upstream,
                Client::Responses,
                r#"{"model":"grok-4.3","input":"search","tools":[{"type":"x_search"}]}"#,
                7,
            )
            .await;
            let (result, published, mut owner) = produce(&streams, run.started.unwrap()).await;
            result.unwrap();
            let canonical = records(&published).join("\n");
            assert!(canonical.contains("\"kind\":\"server\""), "{canonical}");
            let out = responses_json(&streams, &mut owner);
            assert_eq!(out["output"][0]["type"], kind);
            assert_eq!(out["output"][0]["name"], name);
            assert_eq!(out["output"][0][field], item[field]);
            let mut egress = support::responses_egress(&mut owner, Operation::Generate, BodyMode::Streaming).unwrap();
            let text = deliver(&streams, &mut owner, &mut egress);
            assert!(text.contains(delta_type), "{text}");
            let mut egress = ck_translate::chat::egress::Egress::new(
                &mut owner,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Buffered,
                true,
                |_| {},
            )
            .unwrap();
            let out: Value = serde_json::from_str(&deliver(&streams, &mut owner, &mut egress)).unwrap();
            assert!(out["choices"][0]["message"]["tool_calls"].is_null(), "{out}");
            assert_ne!(out["choices"][0]["finish_reason"], "tool_calls");
            let mut egress = gemini::egress::Egress::new(
                &mut owner,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Buffered,
                |_| {},
            )
            .unwrap();
            let out = deliver(&streams, &mut owner, &mut egress);
            assert!(!out.contains("functionCall"), "{out}");
            for mode in [BodyMode::Streaming, BodyMode::Buffered] {
                let mut egress = anthropic::egress::Egress::new(
                    &mut owner,
                    identity(Direction::Response),
                    Operation::Generate,
                    mode,
                    |_| {},
                )
                .unwrap();
                let out = deliver(&streams, &mut owner, &mut egress);
                assert!(!out.contains(name) && !out.contains("tool_use"), "{out}");
                assert!(out.contains("end_turn"), "{out}");
            }
            assert_legacy_server_tools(name, delta_type, body, item).await;
        }
    }
}

async fn assert_legacy_server_tools(name: &str, delta_type: &str, body: String, item: Value) {
    for client in [Client::Responses, Client::Chat] {
        for stream in [false, true] {
            let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
            let request = match client {
                Client::Responses => r#"{"model":"grok-4.3","input":"search","tools":[{"type":"x_search"}]}"#,
                _ => {
                    r#"{"model":"grok-4.3","messages":[{"role":"user","content":"search"}],"search_parameters":{"mode":"on"}}"#
                }
            };
            let out = String::from_utf8(legacy(&upstream, client, request, stream).await.unwrap()).unwrap();
            if matches!(client, Client::Responses) {
                assert!(out.contains(name), "{out}");
                if stream {
                    assert!(out.contains(delta_type), "{out}");
                } else {
                    let out: Value = serde_json::from_str(&out).unwrap();
                    assert_eq!(out["output"][0], item);
                }
            } else {
                assert!(!out.contains(name), "server call became a client tool: {out}");
                assert!(!out.contains("\"finish_reason\":\"tool_calls\""), "{out}");
                let chunks: Vec<Value> = if stream {
                    out.lines()
                        .filter_map(|line| line.strip_prefix("data: "))
                        .filter_map(|data| serde_json::from_str(data).ok())
                        .collect()
                } else {
                    vec![serde_json::from_str(&out).unwrap()]
                };
                for chunk in chunks {
                    assert!(chunk["choices"][0]["delta"]["tool_calls"].is_null(), "{chunk}");
                    assert!(chunk["choices"][0]["message"]["tool_calls"].is_null(), "{chunk}");
                }
            }
        }
    }
}

#[tokio::test]
async fn same_name_client_tools_are_not_hosted_search() {
    for (name, call_id, declared, hosted) in [
        ("x_user_search", "call_9", true, false),
        ("x_user_search", "call_9", false, true),
        ("x_user_search", "xs_call_9", true, true),
        ("my_tool", "call_9", true, false),
    ] {
        let item = json!({"type":"custom_tool_call","id":"fc_1","call_id":call_id,"name":name,"input":"query","status":"completed"});
        let body = event(json!({"type":"response.created","response":response("in_progress", json!([]))}))
            + &event(
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"custom_tool_call","id":"fc_1","call_id":call_id,"name":name,"input":"","status":"in_progress"}}),
            )
            + &event(
                json!({"type":"response.custom_tool_call_input.delta","output_index":0,"item_id":"fc_1","delta":"query"}),
            )
            + &event(
                json!({"type":"response.custom_tool_call_input.done","output_index":0,"item_id":"fc_1","input":"query"}),
            )
            + &event(json!({"type":"response.output_item.done","output_index":0,"item":item}))
            + &event(json!({"type":"response.completed","response":response("completed", json!([item]))}));
        let mut request: Value = serde_json::from_str(CHAT).unwrap();
        request["search_parameters"] = json!({"mode":"on"});
        if declared {
            request["tools"] = json!([{"type":"custom","custom":{"name":name}}]);
        }
        for old in [false, true] {
            let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
            let streams = Streams::new();
            let mut owner = if old {
                None
            } else {
                let run = run(&streams, &upstream, Client::Chat, &request.to_string(), 7).await;
                let (result, _, owner) = produce(&streams, run.started.unwrap()).await;
                result.unwrap();
                Some(owner)
            };
            for mode in [BodyMode::Buffered, BodyMode::Streaming] {
                let text = if let Some(owner) = &mut owner {
                    let mut egress = ck_translate::chat::egress::Egress::new(
                        owner,
                        identity(Direction::Response),
                        Operation::Generate,
                        mode,
                        true,
                        |_| {},
                    )
                    .unwrap();
                    deliver(&streams, owner, &mut egress)
                } else {
                    let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
                    String::from_utf8(
                        legacy(
                            &upstream,
                            Client::Chat,
                            &request.to_string(),
                            mode == BodyMode::Streaming,
                        )
                        .await
                        .unwrap(),
                    )
                    .unwrap()
                };
                assert_eq!(
                    text.contains(name),
                    !hosted,
                    "{name} {call_id} declared={declared} old={old} {mode:?}: {text}"
                );
                assert_eq!(text.contains("query"), !hosted, "{text}");
                assert_eq!(text.contains("\"finish_reason\":\"tool_calls\""), !hosted, "{text}");
            }
        }
    }
}

#[tokio::test]
async fn chat_usage_keeps_cost_and_search_extensions() {
    let extensions = json!({"cost_in_usd_ticks":1234,"cost_in_nano_usd":123,"num_sources_used":3,"num_server_side_tools_used":1,"server_side_tool_usage_details":{"x_search_calls":1,"x_posts_fetched":3}});
    let mut terminal = response("completed", json!([message("hello")]));
    terminal["usage"]
        .as_object_mut()
        .unwrap()
        .extend(extensions.as_object().unwrap().clone());
    let body = message_events() + &event(json!({"type":"response.completed","response":terminal}));
    let streams = Streams::new();
    let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
    let run = run(&streams, &upstream, Client::Chat, CHAT, 7).await;
    let (result, _, mut owner) = produce(&streams, run.started.unwrap()).await;
    result.unwrap();
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        for old in [false, true] {
            let text = if old {
                let upstream = StreamUpstream::start([Reply::sse(body.clone())]).await;
                String::from_utf8(
                    legacy(&upstream, Client::Chat, CHAT, mode == BodyMode::Streaming)
                        .await
                        .unwrap(),
                )
                .unwrap()
            } else {
                let mut egress = ck_translate::chat::egress::Egress::new(
                    &mut owner,
                    identity(Direction::Response),
                    Operation::Generate,
                    mode,
                    true,
                    |_| {},
                )
                .unwrap();
                deliver(&streams, &mut owner, &mut egress)
            };
            let out: Value = if mode == BodyMode::Buffered {
                serde_json::from_str(&text).unwrap()
            } else {
                text.lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .find(|event| event["usage"].is_object())
                    .unwrap()
            };
            for (key, value) in extensions.as_object().unwrap() {
                assert_eq!(&out["usage"][key], value, "{mode:?}: {key}");
            }
        }
    }
}
