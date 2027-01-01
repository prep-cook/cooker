use super::*;

const URL: &str = "https://example.invalid/article";

fn search_item(action: Value, results: Value) -> Value {
    json!({"type":"web_search_call","id":"ws_1","status":"completed","action":action,"results":results})
}

fn answer_part(text: &str, annotations: Vec<Value>) -> Value {
    json!({"type":"output_text","text":text,"annotations":annotations,"logprobs":[]})
}

fn reply(status: &str, output: Vec<Value>) -> Value {
    json!({"id":"resp_1","object":"response","created_at":1,"status":status,"model":"m","output":output,
        "usage":{"input_tokens":5,"output_tokens":3,"total_tokens":8}})
}

fn text_item(status: &str, content: Vec<Value>) -> Value {
    json!({"type":"message","id":"msg_1","role":"assistant","status":status,"content":content})
}

fn streamed_answer(search: &Value, text: &Value, citation: &Value) -> String {
    let mut opened_search = search.clone();
    opened_search["status"] = json!("in_progress");
    opened_search["action"] = Value::Null;
    opened_search["results"] = Value::Null;
    let head = |kind| json!({"type":kind,"output_index":1,"item_id":"msg_1","content_index":0});
    let mut part = head("response.content_part.added");
    part["part"] = answer_part("", vec![]);
    let mut first = head("response.output_text.delta");
    first["delta"] = json!("前");
    let mut annotated = head("response.output_text.annotation.added");
    annotated["annotation_index"] = json!(0);
    annotated["annotation"] = citation.clone();
    let mut rest = head("response.output_text.delta");
    rest["delta"] = json!("🙂引用!");
    [
        json!({"type":"response.created","response":reply("in_progress", vec![])}),
        json!({"type":"response.output_item.added","output_index":0,"item":opened_search}),
        json!({"type":"response.output_item.done","output_index":0,"item":search}),
        json!({"type":"response.output_item.added","output_index":1,"item":text_item("in_progress", vec![])}),
        part,
        first,
        annotated,
        rest,
        json!({"type":"response.output_item.done","output_index":1,"item":text}),
        json!({"type":"response.completed","response":reply("completed", vec![search.clone(), text.clone()])}),
    ]
    .iter()
    .map(|row| format!("event: {}\ndata: {row}\n\n", row["type"].as_str().unwrap()))
    .collect()
}

#[test]
fn messages_projects_responses_search_tools_and_cited_text() {
    let cited = json!({"type":"url_citation","url":URL,"title":"Article","start_index":1,"end_index":4});
    let file = json!({"type":"file_citation","url":URL,"file_id":"file_1","filename":"notes","index":0});
    let text = text_item("completed", vec![answer_part("前🙂引用!", vec![cited.clone(), file])]);
    let source = json!({"type":"url","url":URL,"title":"Article","vendor":true});
    let query = "a \"question\"";
    for (action, results) in [
        (json!({"type":"search","query":query,"sources":[source]}), Value::Null),
        (json!({"query":query}), json!([source])),
    ] {
        let search = search_item(action, results);
        let buffer = reply("completed", vec![search.clone(), text.clone()]).to_string();
        let stream = streamed_answer(&search, &text, &cited);
        let expected = json!([
            {"type":"server_tool_use","id":"srvtoolu_ws_1","name":"web_search","input":{"query":query}},
            {"type":"web_search_tool_result","tool_use_id":"srvtoolu_ws_1","content":[
                {"type":"web_search_result","url":URL,"title":"Article","encrypted_content":"","page_age":null}
            ]},
            {"type":"text","text":"前🙂引用!","citations":[
                {"type":"web_search_result_location","url":URL,"title":"Article","cited_text":"🙂引用","encrypted_index":""}
            ]}
        ]);
        for (upstream, input) in [(BodyMode::Buffered, &buffer), (BodyMode::Streaming, &stream)] {
            for mode in [BodyMode::Buffered, BodyMode::Streaming] {
                let out = run(Source::Responses, upstream, input.as_bytes(), Client::Anthropic, mode);
                super::schema::validate_messages_wire(&out, mode);
                let message: Value = if mode == BodyMode::Buffered {
                    serde_json::from_slice(&out).unwrap()
                } else {
                    accumulate(&out)
                };
                assert_eq!(message["content"], expected);
            }
        }
    }
}

#[test]
fn messages_omit_open_and_find_actions() {
    let citation = json!({"type":"url_citation","url":URL,"start_index":1,"end_index":4});
    let text = text_item("completed", vec![answer_part("前🙂引用!", vec![citation.clone()])]);
    for action in [
        json!({"type":"open_page","url":URL}),
        json!({"type":"find_in_page","url":URL,"pattern":"answer"}),
    ] {
        let search = search_item(action.clone(), Value::Null);
        let buffer = reply("completed", vec![search.clone(), text.clone()]).to_string();
        let stream = streamed_answer(&search, &text, &citation);
        for (upstream, input) in [(BodyMode::Buffered, &buffer), (BodyMode::Streaming, &stream)] {
            for mode in [BodyMode::Buffered, BodyMode::Streaming] {
                let out = run(Source::Responses, upstream, input.as_bytes(), Client::Anthropic, mode);
                let message: Value = if mode == BodyMode::Buffered {
                    serde_json::from_slice(&out).unwrap()
                } else {
                    accumulate(&out)
                };
                let content = message["content"].as_array().unwrap();
                assert_eq!(content.len(), 1, "{action} {upstream:?} {mode:?}: {content:?}");
                assert_eq!(content[0]["text"], "前🙂引用!");
                assert_eq!(content[0]["citations"][0]["cited_text"], "🙂引用");
            }
        }
    }
}

#[test]
fn recorded_openai_search_sources_and_citation_reach_messages() {
    let input = fixture("openai-web-search.sse");
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        let out = run(Source::Responses, BodyMode::Streaming, &input, Client::Anthropic, mode);
        let message: Value = if mode == BodyMode::Buffered {
            serde_json::from_slice(&out).unwrap()
        } else {
            accumulate(&out)
        };
        let content = &message["content"];
        assert_eq!(
            content[0]["input"]["query"],
            "site:blog.rust-lang.org newest stable Rust release"
        );
        assert_eq!(content[1]["content"].as_array().unwrap().len(), 12);
        assert_eq!(
            content[1]["content"][0]["url"],
            "https://blog.rust-lang.org/2026/10/15/Rust-1.99.1/"
        );
        assert_eq!(content[2]["citations"][0]["type"], "web_search_result_location");
        assert_eq!(
            content[2]["citations"][0]["title"],
            "Announcing Rust 1.101.0 | Rust Blog"
        );
    }
}

#[test]
fn recorded_codex_and_xai_search_results_reach_messages() {
    let recording: Value = serde_json::from_str(include_str!("../fixtures/pairs/claude-codex.json")).unwrap();
    let rows = recording["fixtures"].as_array().unwrap();
    for (name, query, results) in [
        (
            "TestConvertCodexResponseToClaudeNonStream_WebSearchCallEmitsServerToolBlocks:1191#2",
            "search weather",
            json!([]),
        ),
        (
            "TestConvertCodexResponseToClaudeNonStream_WebSearchCallActionSources:1277#2",
            "xAI web search docs",
            json!([
                {"type":"web_search_result","url":"https://docs.x.ai/developers/tools/web-search","title":"xAI Docs","page_age":null,"encrypted_content":""},
                {"type":"web_search_result","url":"https://example.com/notitle","title":"https://example.com/notitle","page_age":null,"encrypted_content":""}
            ]),
        ),
    ] {
        let fixture = rows.iter().find(|row| row["name"] == name).unwrap();
        let terminal: Value = serde_json::from_str(fixture["input"].as_str().unwrap()).unwrap();
        let input = terminal["response"].to_string();
        for mode in [BodyMode::Buffered, BodyMode::Streaming] {
            let out = run(
                Source::Responses,
                BodyMode::Buffered,
                input.as_bytes(),
                Client::Anthropic,
                mode,
            );
            let message: Value = if mode == BodyMode::Buffered {
                serde_json::from_slice(&out).unwrap()
            } else {
                accumulate(&out)
            };
            let content = &message["content"];
            assert_eq!(
                content[0],
                json!({"type":"server_tool_use","id":"srvtoolu_ws_123","name":"web_search","input":{"query":query}})
            );
            assert_eq!(
                content[1],
                json!({"type":"web_search_tool_result","tool_use_id":"srvtoolu_ws_123","content":results})
            );
            assert_eq!(content[2]["type"], "text");
            super::schema::validate_messages_wire(&out, mode);
        }
    }
}

#[test]
fn native_messages_keep_search_references_and_foreign_clients_do_not_get_them() {
    let content = json!([
        {"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"q"}},
        {"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[
            {"type":"web_search_result","url":URL,"title":"Article","encrypted_content":"fixture_result","page_age":null}
        ]},
        {"type":"text","text":"answer","cache_control":{"type":"ephemeral"},"web_citations":true,"citations":[
            {"type":"web_search_result_location","url":URL,"title":"Article","cited_text":"answer","encrypted_index":"fixture_location"}
        ]}
    ]);
    let raw =
        json!({"type":"message","id":"m","model":"m","role":"assistant","content":content,"stop_reason":"end_turn"})
            .to_string();
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        let native = run(
            Source::Anthropic,
            BodyMode::Buffered,
            raw.as_bytes(),
            Client::Anthropic,
            mode,
        );
        let message: Value = if mode == BodyMode::Buffered {
            serde_json::from_slice(&native).unwrap()
        } else {
            accumulate(&native)
        };
        assert_eq!(message["content"], content);

        let foreign = run(
            Source::Anthropic,
            BodyMode::Buffered,
            raw.as_bytes(),
            Client::Responses,
            mode,
        );
        let wire = std::str::from_utf8(&foreign).unwrap();
        assert!(wire.contains("answer"), "{wire}");
        for field in [
            "cache_control",
            "web_citations",
            "encrypted_index",
            "cited_text",
            "web_search_result_location",
            "encrypted_content",
        ] {
            assert!(!wire.contains(field), "{field}: {wire}");
        }
    }
}

#[test]
fn standalone_document_citations_do_not_reach_responses() {
    let location = json!({"type":"char_location","document_index":0,"start_char_index":0,"end_char_index":6});
    let buffered = json!({"type":"message","id":"m","model":"m","role":"assistant","stop_reason":"end_turn",
        "content":[{"type":"text","text":"answer","citations":[location]}]})
    .to_string();
    let streamed = [
        json!({"type":"message_start","message":{"id":"m","model":"m","role":"assistant","content":[]}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"answer"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"citations_delta","citation":location}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|row| format!("event: {}\ndata: {row}\n\n", row["type"].as_str().unwrap()))
    .collect::<String>();
    for (upstream, input) in [(BodyMode::Buffered, &buffered), (BodyMode::Streaming, &streamed)] {
        for mode in [BodyMode::Buffered, BodyMode::Streaming] {
            let out = run(Source::Anthropic, upstream, input.as_bytes(), Client::Responses, mode);
            let wire = std::str::from_utf8(&out).unwrap();
            assert!(wire.contains("answer"), "{wire}");
            assert!(!wire.contains("char_location"), "{wire}");
            assert!(!wire.contains("response.output_text.annotation.added"), "{wire}");
        }
    }
}

#[test]
fn messages_maps_refusals_and_omits_unmapped_responses_blocks() {
    let item = text_item(
        "completed",
        vec![
            json!({"type":"vendor_part","payload":"not a Messages block"}),
            json!({"type":"refusal","refusal":"I cannot answer."}),
        ],
    );
    let input = reply("completed", vec![item]).to_string();
    for mode in [BodyMode::Buffered, BodyMode::Streaming] {
        let out = run(
            Source::Responses,
            BodyMode::Buffered,
            input.as_bytes(),
            Client::Anthropic,
            mode,
        );
        let message: Value = if mode == BodyMode::Buffered {
            serde_json::from_slice(&out).unwrap()
        } else {
            accumulate(&out)
        };
        assert_eq!(message["content"], json!([{"type":"text","text":"I cannot answer."}]));
    }
}
