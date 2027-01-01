use super::*;

/// The text/search/text recording in fixtures/pairs/openai-response-claude.json, with
/// the citation attached to the open text block, not the already closed search block.
fn answer_body(mode: BodyMode, content: Value) -> String {
    let start = json!({"type":"message","role":"assistant","id":"msg_order","model":"claude-test","content":[],"usage":{"input_tokens":1,"output_tokens":0}});
    let call = json!({"type":"server_tool_use","id":"srvtoolu_order","name":"web_search","input":{"query":"query"}});
    let result = json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_order","content":content});
    let citation = json!({"type":"web_search_result_location","cited_text":"Source excerpt","url":"https://example.com/order","title":"T","encrypted_index":"IDX_ORD"});
    let text = |s: &str| json!({"type":"text","text":s});
    if mode == BodyMode::Buffered {
        let mut body = start;
        body["content"] =
            json!([text("Before search."),call,result,{"type":"text","text":"Après search.","citations":[citation]}]);
        body["stop_reason"] = json!("end_turn");
        body["usage"]["output_tokens"] = json!(20);
        return body.to_string();
    }
    let open = |index, value: Value| json!({"type":"content_block_start","index":index,"content_block":value});
    let close = |index| json!({"type":"content_block_stop","index":index});
    let args =
        |s: &str| json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":s}});
    let mut call = call;
    call["input"] = json!({});
    sse(&[
        json!({"type":"message_start","message":start}),
        open(0, text("Before search.")),
        close(0),
        open(1, call),
        args("{\"query\":\"qu"),
        args("ery\"}"),
        close(1),
        open(2, result),
        close(2),
        open(3, json!({"type":"text","text":"","citations":[]})),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"Après "}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":citation}}),
        json!({"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"search."}}),
        close(3),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}),
        json!({"type":"message_stop"}),
    ])
}

fn project(upstream: BodyMode, mode: BodyMode, client: &str) -> Vec<Value> {
    let results = json!([
        {"type":"web_search_result","title":"Other","url":"https://example.com/other"},
        {"type":"web_search_result","title":"T","url":"https://example.com/order","encrypted_content":"ENC_ORD"}
    ]);
    project_result(upstream, mode, client, results)
}

fn project_result(upstream: BodyMode, mode: BodyMode, client: &str, content: Value) -> Vec<Value> {
    project_body(upstream, mode, client, &answer_body(upstream, content))
}

fn project_body(upstream: BodyMode, mode: BodyMode, client: &str, input: &str) -> Vec<Value> {
    let mut m = Mapped::new();
    let ingress = ingress!(m, anthropic, upstream);
    let output = match client {
        "responses" => {
            let egress = responses_client(&mut m, mode);
            answer(&mut m, ingress, input, egress)
        }
        "chat" => {
            let egress = chat_client(&mut m, mode);
            answer(&mut m, ingress, input, egress)
        }
        _ => {
            let egress = ck_translate::gemini::egress::Egress::new(
                &mut m.writer,
                identity(Direction::Response),
                Operation::Generate,
                mode,
                |_| {},
            )
            .unwrap();
            answer(&mut m, ingress, input, egress)
        }
    };
    for absent in [
        "IDX_ORD",
        "ENC_ORD",
        "function_call",
        "functionCall",
        "\"tool_calls\"",
        "functionResponse",
        "web_search_result_location",
    ] {
        assert!(!output.contains(absent), "{client}: {output}");
    }
    records(&output, mode)
}

fn final_response(events: &[Value], mode: BodyMode) -> &Value {
    let last = events.last().unwrap();
    if mode == BodyMode::Buffered {
        last
    } else {
        &last["response"]
    }
}

#[test]
fn responses_items_citations_and_next_turn() {
    for upstream in MODES {
        for mode in MODES {
            let events = project(upstream, mode, "responses");
            let items = &final_response(&events, mode)["output"];
            assert_eq!(items[0]["content"][0]["text"], "Before search.", "{items}");
            assert_eq!(items[1]["type"], "web_search_call", "{items}");
            assert_eq!(items[0]["id"], "msg_test_i0");
            assert_eq!(items[1]["id"], "ws_test_t0");
            assert_eq!(items[2]["id"], "msg_test_t0");
            assert_eq!(items[1]["status"], "completed");
            assert_eq!(items[1]["action"], json!({"type":"search","query":"query"}));
            let citation = json!({"type":"url_citation","url":"https://example.com/order","title":"T","start_index":0,"end_index":13});
            assert_eq!(
                items[2]["content"],
                json!([{"type":"output_text","text":"Après search.","annotations":[citation]}])
            );
            if mode == BodyMode::Streaming {
                let search: Vec<_> = events.iter().filter(|e| e["output_index"] == 1).collect();
                assert_eq!(
                    search.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(),
                    [
                        "response.output_item.added",
                        "response.web_search_call.in_progress",
                        "response.web_search_call.searching",
                        "response.web_search_call.completed",
                        "response.output_item.done",
                    ]
                );
                assert_eq!(search[0]["item"]["action"], json!({"type":"search"}));
                assert!(search[1..4].iter().all(|event| event["item_id"] == items[1]["id"]));
                assert_eq!(search[4]["item"], items[1]);
                assert!(
                    events
                        .iter()
                        .any(|e| e["type"] == "response.output_text.annotation.added" && e["annotation"] == citation)
                );
            }
            replay(items);
        }
    }
}

fn replay(items: &Value) {
    let mut input = vec![json!({"role":"user","content":"search"})];
    input.extend(items.as_array().unwrap().iter().cloned());
    input.push(json!({"role":"user","content":"more"}));
    let body = json!({"model":"m","input":input,"max_output_tokens":1024});
    let mut m = Mapped::new();
    let mut ingress = responses::request::Ingress::new(
        &mut m.writer,
        &m.store,
        identity(Direction::Request),
        Operation::Generate,
        LIMIT,
    )
    .unwrap();
    ingress.advance(&mut m.writer, body.to_string().as_bytes()).unwrap();
    let ready = ingress
        .finish(
            &mut m.writer,
            &codec::anthropic::request::AnthropicCapability::default(),
        )
        .unwrap();
    let wire = codec::anthropic::request::Egress {
        destination: "anthropic",
        upstream_stream: true,
        default_max_tokens: None,
    }
    .encode(&ready, &mut m.writer)
    .unwrap();
    let body = String::from_utf8(bytes(&wire)).unwrap();
    assert!(
        body.contains("Après search.") && !body.contains("web_search") && !body.contains("annotations"),
        "{body}"
    );
}

#[test]
fn chat_citations_and_gemini_grounding() {
    for upstream in MODES {
        for mode in MODES {
            let chat = project(upstream, mode, "chat");
            let field = if mode == BodyMode::Streaming {
                "delta"
            } else {
                "message"
            };
            let citations: Vec<_> = chat
                .iter()
                .filter_map(|e| e["choices"][0][field]["annotations"].as_array())
                .flatten()
                .collect();
            assert_eq!(
                json!(citations),
                json!([{"type":"url_citation","url_citation":{
                    "url":"https://example.com/order","title":"T","start_index":14,"end_index":27
                }}])
            );
            let gemini = project(upstream, mode, "gemini");
            let candidate = &gemini.last().unwrap()["candidates"][0];
            let metadata = &candidate["groundingMetadata"];
            assert_eq!(metadata["webSearchQueries"], json!(["query"]), "{gemini:?}");
            assert_eq!(
                metadata["groundingChunks"],
                json!([{"web":{"uri":"https://example.com/other","title":"Other"}},
                    {"web":{"uri":"https://example.com/order","title":"T"}}])
            );
            assert_eq!(metadata["groundingSupports"][0]["groundingChunkIndices"], json!([1]));
            let segment = &metadata["groundingSupports"][0]["segment"];
            if mode == BodyMode::Buffered {
                assert_eq!(segment, &json!({"partIndex":1,"startIndex":0,"endIndex":14}));
                assert_eq!(
                    candidate["content"]["parts"],
                    json!([{"text":"Before search."},{"text":"Après search."}])
                );
            } else {
                let mut text = String::new();
                for (i, frame) in gemini.iter().enumerate() {
                    let candidate = &frame["candidates"][0];
                    assert_eq!(candidate.get("groundingMetadata").is_some(), i + 1 == gemini.len());
                    for part in candidate["content"]["parts"].as_array().unwrap() {
                        text.push_str(part["text"].as_str().unwrap());
                    }
                }
                assert_eq!(text, "Before search.Après search.");
                assert!(segment.get("partIndex").is_none());
                let start = segment["startIndex"].as_u64().unwrap() as usize;
                let end = segment["endIndex"].as_u64().unwrap() as usize;
                assert_eq!(&text[start..end], "Après search.");
            }
        }
    }
}

#[test]
fn responses_search_error_finishes_once_as_failed() {
    let error = json!({"type":"web_search_tool_result_error","error_code":"rate_limited"});
    for content in [json!([error]), error] {
        for upstream in MODES {
            for mode in MODES {
                let events = project_result(upstream, mode, "responses", content.clone());
                let response = final_response(&events, mode);
                let call = &response["output"][1];
                assert_eq!(call["type"], "web_search_call");
                assert_eq!(call["status"], "failed");
                assert_eq!(call["action"], json!({"type":"search","query":"query"}));
                assert_eq!(response["status"], "completed");
                if mode == BodyMode::Streaming {
                    assert!(!events.iter().any(|e| e["type"] == "response.web_search_call.completed"));
                    let done: Vec<_> = events
                        .iter()
                        .filter(|e| e["type"] == "response.output_item.done" && e["output_index"] == 1)
                        .map(|e| &e["item"])
                        .collect();
                    assert_eq!(done, [call]);
                }
            }
        }
    }
}

#[test]
fn gemini_citation_without_a_matching_result_adds_a_chunk() {
    for mode in MODES {
        let events = project_result(BodyMode::Streaming, mode, "gemini", json!([]));
        let metadata = &events.last().unwrap()["candidates"][0]["groundingMetadata"];
        assert_eq!(
            metadata["groundingChunks"],
            json!([{"web":{"uri":"https://example.com/order","title":"T"}}])
        );
        assert_eq!(metadata["groundingSupports"][0]["groundingChunkIndices"], json!([0]));
    }
}

#[test]
fn responses_search_without_result_finishes_before_terminal() {
    let input = sse(&[
        json!({"type":"message_start","message":{"type":"message","id":"msg_cut","model":"m","role":"assistant","content":[],"usage":{"input_tokens":10,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{}}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":r#"{"query":"golang"}"#}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":64000}}),
        json!({"type":"message_stop"}),
    ]);
    for mode in MODES {
        let events = project_body(BodyMode::Streaming, mode, "responses", &input);
        let response = final_response(&events, mode);
        let call = &response["output"][0];
        assert_eq!(response["status"], "incomplete");
        assert_eq!(call["status"], "failed");
        assert_eq!(call["action"], json!({"type":"search","query":"golang"}));
        if mode == BodyMode::Streaming {
            assert_eq!(events.last().unwrap()["type"], "response.incomplete");
            let done = &events[events.len() - 2];
            assert_eq!(done["type"], "response.output_item.done");
            assert_eq!(done["output_index"], 0);
            assert_eq!(&done["item"], call);
        }
    }
}

#[test]
fn responses_mixed_citations_keep_document_location() {
    let mut body: Value = serde_json::from_str(&answer_body(BodyMode::Buffered, json!([]))).unwrap();
    let location = json!({"type":"char_location","document_index":0,"start_char_index":1,"end_char_index":7});
    body["content"][3]["citations"]
        .as_array_mut()
        .unwrap()
        .insert(0, location.clone());
    for mode in MODES {
        let events = project_body(BodyMode::Buffered, mode, "responses", &body.to_string());
        let response = final_response(&events, mode);
        let annotations = &response["output"][2]["content"][0]["annotations"];
        assert_eq!(annotations[0], location);
        assert_eq!(annotations[1]["type"], "url_citation");
        if mode == BodyMode::Streaming {
            assert_annotation_order(&events, annotations);
        }
    }
}

#[test]
fn responses_streamed_citations_publish_in_index_order() {
    let stream = BodyMode::Streaming;
    let mut input = records(&answer_body(stream, json!([])), stream);
    let web = input
        .iter()
        .position(|e| e["delta"]["type"] == "citations_delta")
        .unwrap();
    let location = json!({"type":"char_location","document_index":0,"start_char_index":1,"end_char_index":7});
    input.insert(
        web + 1,
        json!({"type":"content_block_delta","index":3,
        "delta":{"type":"citations_delta","citation":location}}),
    );
    let events = project_body(stream, stream, "responses", &sse(&input));
    let annotations = &final_response(&events, stream)["output"][2]["content"][0]["annotations"];
    assert_eq!(annotations[0]["type"], "url_citation");
    assert_eq!(annotations[1], location);
    assert_annotation_order(&events, annotations);
}

fn assert_annotation_order(events: &[Value], annotations: &Value) {
    let added: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "response.output_text.annotation.added")
        .collect();
    assert_eq!(added.len(), 2);
    for (i, event) in added.iter().enumerate() {
        assert_eq!(event["annotation_index"], i);
        assert_eq!(event["annotation"], annotations[i]);
    }
}
