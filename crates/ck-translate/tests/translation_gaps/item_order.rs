use super::*;

fn messages_wire(mode: BodyMode, blocks: &[Value]) -> String {
    let mut message = json!({"type":"message","role":"assistant","id":"msg_test","model":"m","content":[],
        "stop_reason":null,"usage":{"input_tokens":1,"output_tokens":1}});
    let stop = if blocks.iter().any(|block| block["type"] == "tool_use") {
        "tool_use"
    } else {
        "end_turn"
    };
    if mode == BodyMode::Buffered {
        message["content"] = json!(blocks);
        message["stop_reason"] = json!(stop);
        return message.to_string();
    }
    let mut events = vec![json!({"type":"message_start","message":message})];
    for (index, block) in blocks.iter().enumerate() {
        let mut block = block.clone();
        let delta = match block["type"].as_str().unwrap() {
            "text" => {
                let text = std::mem::replace(&mut block["text"], json!(""));
                Some(json!({"type":"text_delta","text":text}))
            }
            "tool_use" | "server_tool_use" => {
                let input = std::mem::replace(&mut block["input"], json!({}));
                Some(json!({"type":"input_json_delta","partial_json":input.to_string()}))
            }
            _ => None,
        };
        events.push(json!({"type":"content_block_start","index":index,"content_block":block}));
        if let Some(delta) = delta {
            events.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}));
    events.push(json!({"type":"message_stop"}));
    sse(&events)
}

fn messages_order(blocks: &[Value], upstream: BodyMode, downstream: BodyMode) -> Vec<Value> {
    let mut m = Mapped::new();
    let ingress = ingress!(m, anthropic, upstream);
    let egress = responses_client(&mut m, downstream);
    let output = answer(&mut m, ingress, &messages_wire(upstream, blocks), egress);
    records(&output, downstream)
}

#[test]
fn messages_close_each_responses_item_before_the_next() {
    let text = |s| json!({"type":"text","text":s});
    let call = |id| json!({"type":"tool_use","id":id,"name":"lookup","input":{"n":1}});
    let thinking = json!({"type":"thinking","thinking":"Plan.","signature":"sig"});
    let search = json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"query"}});
    let result = json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[
        {"type":"web_search_result","title":"Source","url":"https://example.test","encrypted_content":"opaque"}]});
    let citation = json!({"type":"web_search_result_location","cited_text":"Source","url":"https://example.test",
        "title":"Source","encrypted_index":"opaque"});
    let cited = json!({"type":"text","text":"Cited.","citations":[citation]});
    for (blocks, types) in [
        (
            vec![text("Before."), call("a"), call("b")],
            ["message", "function_call", "function_call"],
        ),
        (
            vec![text("Before."), text("Again."), call("a"), text("After.")],
            ["message", "function_call", "message"],
        ),
        (
            vec![thinking.clone(), text("Before."), call("a")],
            ["reasoning", "message", "function_call"],
        ),
        (
            vec![text("Before."), thinking, text("After.")],
            ["message", "reasoning", "message"],
        ),
        (
            vec![search, result, cited, call("a")],
            ["web_search_call", "message", "function_call"],
        ),
    ] {
        let buffered = messages_order(&blocks, BodyMode::Buffered, BodyMode::Buffered);
        let items = buffered[0]["output"].as_array().unwrap();
        assert_eq!(
            items
                .iter()
                .map(|item| item["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            types
        );
        for upstream in MODES {
            let events = messages_order(&blocks, upstream, BodyMode::Streaming);
            assert_responses_order(&events, items);
        }
        if blocks.get(1).is_some_and(|block| block["text"] == "Again.") {
            assert_eq!(items[0]["content"][0]["text"], "Before.");
            assert_eq!(items[0]["content"][1]["text"], "Again.");
            assert_eq!(items[2]["content"][0]["text"], "After.");
            assert_ne!(items[0]["id"], items[2]["id"]);
        }
        if types[0] == "web_search_call" {
            assert_eq!(items[0]["action"]["query"], "query");
            assert_eq!(
                items[1]["content"][0]["annotations"],
                json!([
                {"type":"url_citation","url":"https://example.test","title":"Source","start_index":0,"end_index":6}])
            );
        }
    }
}

fn assert_responses_order(events: &[Value], items: &[Value]) {
    let mut lifecycle = events.iter().enumerate().filter(|(_, event)| {
        matches!(
            event["type"].as_str(),
            Some("response.output_item.added" | "response.output_item.done")
        )
    });
    for (index, item) in items.iter().enumerate() {
        let (start, added) = lifecycle.next().unwrap();
        let (end, done) = lifecycle.next().unwrap();
        assert_eq!(added["type"], "response.output_item.added", "{events:?}");
        assert_eq!(added["output_index"], index);
        assert_eq!(added["item"]["id"], item["id"]);
        assert_eq!(done["type"], "response.output_item.done", "{events:?}");
        assert_eq!(done["output_index"], index);
        assert_eq!(&done["item"], item);
        if item["type"] == "message" {
            let parts = events[start..end]
                .iter()
                .filter(|event| event["type"] == "response.content_part.done");
            assert_eq!(parts.count(), item["content"].as_array().unwrap().len());
        }
    }
    assert!(lifecycle.next().is_none());
    assert_eq!(events.last().unwrap()["type"], "response.completed");
    assert_eq!(events.last().unwrap()["response"]["output"], json!(items));
}

#[test]
fn chat_tool_start_does_not_close_text_that_is_still_arriving() {
    let input = sse(&[
        json!({"id":"c","choices":[{"index":0,"delta":{"content":"Before "},"finish_reason":null}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"lookup","arguments":"{"}}]},"finish_reason":null}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"content":"and after"},"finish_reason":null}]}),
        json!({"id":"c","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}),
    ]) + "data: [DONE]\n\n";
    let mut m = Mapped::new();
    let ingress = chat_upstream(&mut m, BodyMode::Streaming);
    let egress = responses_client(&mut m, BodyMode::Streaming);
    let output = answer(&mut m, ingress, &input, egress);
    let events = records(&output, BodyMode::Streaming);
    let items = events.last().unwrap()["response"]["output"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["content"][0]["text"], "Before and after");
    assert_eq!(items[1]["arguments"], "{}");
}

fn gemini_from_chat(input: &str, mode: BodyMode) -> Vec<Value> {
    let mut m = Mapped::new();
    let ingress = chat_upstream(&mut m, mode);
    let egress = ck_translate::gemini::egress::Egress::new(
        &mut m.writer,
        identity(Direction::Response),
        Operation::Generate,
        mode,
        |_| {},
    )
    .unwrap();
    let output = answer(&mut m, ingress, input, egress);
    records(&output, mode)
        .iter()
        .flat_map(|event| {
            event["candidates"][0]["content"]["parts"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

#[test]
fn gemini_chat_reasoning_precedes_the_answer() {
    let streamed = sse(&[
        json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"reasoning_content":"Plan."},"finish_reason":null}]}),
        json!({"id":"c","model":"m","choices":[{"index":0,"delta":{"content":"43"},"finish_reason":null}]}),
        json!({"id":"c","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
    ]);
    let streamed = streamed + "data: [DONE]\n\n";
    assert_eq!(
        gemini_from_chat(&streamed, BodyMode::Streaming),
        [json!({"text":"Plan.","thought":true}), json!({"text":"43"})]
    );
    for text in ["43".to_owned(), "x".repeat(2050)] {
        let input = format!(
            r#"{{"id":"c","model":"m","choices":[{{"index":0,"message":{{"role":"assistant","content":"{text}","reasoning_content":"Plan."}},"finish_reason":"stop"}}]}}"#
        );
        assert_eq!(
            gemini_from_chat(&input, BodyMode::Buffered),
            [json!({"text":"Plan.","thought":true}), json!({"text":text})]
        );
    }
}
