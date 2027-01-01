use super::*;
use codec::responses::request::{Egress, ResponsesCapability};

fn as_messages(body: &[u8], mode: BodyMode) -> Vec<u8> {
    let mut m = Mapped::new();
    let id = identity(Direction::Response);
    let mut ingress =
        codec::responses::response::Ingress::new(&mut m.writer, id, Operation::Generate, mode, 1 << 20).unwrap();
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut egress =
        ck_translate::anthropic::egress::Egress::new(&mut m.writer, id, Operation::Generate, mode, |_| {}).unwrap();
    let mut output = Vec::new();
    for chunk in body.chunks(17) {
        ingress.advance(&mut m.writer, chunk).unwrap();
    }
    ingress.finish(&mut m.writer).unwrap();
    while let std::task::Poll::Ready(Some(ck_stream::Read::Record(record))) = reader.try_next() {
        egress
            .advance(&mut m.writer, record, |out| {
                output.extend_from_slice(&bytes(&out));
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    output
}

fn response_with_reasoning(first: &str, second: &str) -> Value {
    json!({"id":"resp_test","model":"gpt-test","object":"response","created_at":42,"status":"completed","output":[
        {"type":"reasoning","id":"rs_missing","summary":[]},
        {"type":"reasoning","id":"rs_empty","summary":[{"type":"summary_text","text":"","annotations":[{"type":"url_citation","url":"https://example.test","title":"source","start_index":0,"end_index":0}]}],"encrypted_content":""},
        {"type":"reasoning","id":"rs_one","summary":[{"type":"summary_text","text":"Part "},{"type":"summary_text","text":"one"}],"encrypted_content":first},
        {"type":"function_call","id":"fc_one","call_id":"call_one","name":"lookup","arguments":"{\"n\":1}","status":"completed"},
        {"type":"reasoning","id":"rs_two","summary":[],"encrypted_content":second},
        {"type":"function_call","id":"fc_two","call_id":"call_two","name":"lookup","arguments":"{}","status":"completed"},
        {"type":"reasoning","id":"rs_three","content":[{"type":"reasoning_text","text":"visible only"}],"summary":[]},
        {"type":"message","id":"msg_done","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}
    ]})
}

fn stream(response: &Value) -> String {
    let mut opening = response.clone();
    opening["output"] = json!([]);
    opening["status"] = json!("in_progress");
    let mut events = vec![json!({"type":"response.created","response":opening})];
    for (i, item) in response["output"].as_array().unwrap().iter().enumerate() {
        let mut added = item.clone();
        if item["id"] == "rs_one" {
            added["encrypted_content"] = json!("");
            added["summary"] = json!([]);
        }
        events.push(json!({"type":"response.output_item.added","output_index":i,"item":added}));
        if item["id"] == "rs_one" {
            events.push(json!({"type":"response.reasoning_summary_part.added","item_id":"rs_one","output_index":i,"summary_index":0,"part":{"type":"summary_text","text":""}}));
            events.push(json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_one","output_index":i,"summary_index":0,"delta":"Part "}));
        }
        events.push(json!({"type":"response.output_item.done","output_index":i,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":response}));
    wire(&events)
}

fn buffered(response: &Value) -> Value {
    serde_json::from_slice::<Value>(&as_messages(response.to_string().as_bytes(), BodyMode::Buffered)).unwrap()
}

#[test]
fn messages_reasoning_stream_and_buffer_keep_one_block_per_nonempty_item() {
    let signatures: Value = serde_json::from_str(include_str!("../fixtures/reasoning-signatures.json")).unwrap();
    let (one, two) = (
        signatures["gpt"].as_str().unwrap(),
        signatures["grok"].as_str().unwrap(),
    );
    let response = response_with_reasoning(one, two);
    let content = buffered(&response)["content"].clone();
    assert_eq!(
        content,
        json!([
            {"type":"thinking","thinking":"Part one","signature":one},
            {"type":"tool_use","id":"call_one","name":"lookup","input":{"n":1}},
            {"type":"thinking","thinking":"","signature":two},
            {"type":"tool_use","id":"call_two","name":"lookup","input":{}},
            {"type":"thinking","thinking":"visible only","signature":""},
            {"type":"text","text":"answer","annotations":[]}
        ])
    );
    let events = super::cross::client_events(&as_messages(stream(&response).as_bytes(), BodyMode::Streaming));
    let mut index = 0;
    let mut open = false;
    let mut signed = Vec::new();
    for (i, event) in events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.get("index").is_some())
    {
        assert_eq!(event["index"], index);
        match event["type"].as_str().unwrap() {
            "content_block_start" => {
                assert!(!open);
                open = true;
                assert_eq!(event["content_block"]["type"], content[index]["type"]);
            }
            "content_block_delta" => {
                assert!(open);
                if event["delta"]["type"] == "signature_delta" {
                    signed.push((index, event["delta"]["signature"].as_str().unwrap()));
                    assert_eq!(events[i + 1]["type"], "content_block_stop");
                }
            }
            "content_block_stop" => {
                assert!(open);
                open = false;
                index += 1;
            }
            other => panic!("{other}"),
        }
    }
    assert!(!open);
    assert_eq!(index, 6);
    assert_eq!(signed, [(0, one), (2, two)]);
}

fn replayed(content: Value, model: &str) -> Value {
    let mut m = Mapped::new();
    let mut ingress = ck_translate::anthropic::request::Ingress::new(
        &mut m.writer,
        &m.store,
        identity(Direction::Request),
        Operation::Generate,
        1 << 20,
    )
    .unwrap();
    let request = json!({"model":model,"max_tokens":2048,"messages":[
        {"role":"user","content":"Question"},
        {"role":"assistant","content":content},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"call_one","content":"one"},
            {"type":"tool_result","tool_use_id":"call_two","content":"two"}
        ]}
    ]});
    ingress.advance(&mut m.writer, request.to_string().as_bytes()).unwrap();
    let ready = ingress.finish(&mut m.writer, &ResponsesCapability).unwrap();
    let upload = Egress {
        destination: "responses",
        upstream_stream: false,
    }
    .encode(&ready, &mut m.writer)
    .unwrap();
    serde_json::from_slice::<Value>(&bytes(&upload)).unwrap()["input"].clone()
}

#[test]
fn messages_reasoning_round_trip_matches_only_the_target_maker() {
    let signatures: Value = serde_json::from_str(include_str!("../fixtures/reasoning-signatures.json")).unwrap();
    for (model, other, family) in [("gpt-test", "grok-test", "gpt"), ("grok-test", "gpt-test", "grok")] {
        let sig = signatures[family].as_str().unwrap();
        let content = buffered(&response_with_reasoning(sig, sig))["content"].clone();
        let input = replayed(content.clone(), model);
        let reasoning = json!({"type":"reasoning","summary":[],"encrypted_content":sig});
        assert_eq!(input[1], reasoning);
        assert_eq!(input[2]["call_id"], "call_one");
        assert_eq!(input[3], reasoning);
        assert_eq!(input[4]["call_id"], "call_two");
        assert_eq!(input[5]["content"][0]["text"], "answer");
        for model in [other, "unknown-model", "claude-test", "gemini-test"] {
            assert!(
                replayed(content.clone(), model)
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|i| i["type"] != "reasoning")
            );
        }
        let mut damaged = content;
        damaged[0]["signature"] = json!(format!("{sig}!"));
        damaged[2]["signature"] = json!("");
        assert!(
            replayed(damaged, model)
                .as_array()
                .unwrap()
                .iter()
                .all(|i| i["type"] != "reasoning")
        );
    }
}

#[test]
fn messages_reasoning_keeps_its_position_between_text_parts() {
    let signatures: Value = serde_json::from_str(include_str!("../fixtures/reasoning-signatures.json")).unwrap();
    let input = replayed(
        json!([
            {"type":"text","text":"before"},
            {"type":"thinking","thinking":"plan","signature":signatures["gpt"]},
            {"type":"text","text":"after"},
            {"type":"tool_use","id":"call_one","name":"lookup","input":{}},
            {"type":"tool_use","id":"call_two","name":"lookup","input":{}}
        ]),
        "gpt-test",
    );
    assert_eq!(input[1]["content"][0]["text"], "before");
    assert_eq!(input[2]["encrypted_content"], signatures["gpt"]);
    assert_eq!(input[3]["content"][0]["text"], "after");
    assert_eq!(input[4]["call_id"], "call_one");
    assert_eq!(input[5]["call_id"], "call_two");
}
