use super::*;
use crate::harness::{P, items, translate};

const FIRST: &str = "3ebe644358b246a99e95d61d5962f55c";
const SECOND: &str = "d3cee751d61745a29a66e5c9eff6a37a";

fn answer(source: Source, input: &[u8], client: Client, mode: BodyMode, seed: &str) -> Vec<Value> {
    let identity = Identity {
        request_id: LocalId::new(seed).unwrap(),
        ..identity()
    };
    let id = format!("resp_{seed}");
    let run = run_answer(source, input, client, mode, 13, &id, identity);
    match mode {
        BodyMode::Buffered => vec![serde_json::from_slice(&run.output).unwrap()],
        BodyMode::Streaming => data(&run.output),
    }
}

fn gemini_body() -> Value {
    json!({"modelVersion":"gemini-2.5-flash-lite","candidates":[{
        "index":0,"content":{"role":"model","parts":[{"functionCall":{"name":"lookup","args":{}}}]},
        "finishReason":"STOP"
    }]})
}

fn call_id(frames: &[Value], mode: BodyMode, client: Client) -> &Value {
    let pointer = match (mode, client) {
        (BodyMode::Buffered, Client::Chat) => "/choices/0/message/tool_calls/0/id",
        (BodyMode::Streaming, Client::Chat) => "/choices/0/delta/tool_calls/0/id",
        (BodyMode::Buffered, Client::Anthropic) => "/content/0/id",
        (BodyMode::Streaming, Client::Anthropic) => "/content_block/id",
        (BodyMode::Buffered, Client::Responses) => "/output/0/call_id",
        (BodyMode::Streaming, Client::Responses) => "/response/output/0/call_id",
        (_, Client::Gemini) => unreachable!(),
    };
    frames.iter().find_map(|value| value.pointer(pointer)).unwrap()
}

#[test]
fn gemini_calls_keep_distinct_ids_over_two_turns() {
    let body = gemini_body();
    for (client, prefix) in [
        (Client::Responses, "call"),
        (Client::Chat, "call"),
        (Client::Anthropic, "toolu"),
    ] {
        for mode in [BodyMode::Buffered, BodyMode::Streaming] {
            let raw = if mode == BodyMode::Buffered {
                body.to_string()
            } else {
                format!("data: {body}\n\n")
            };
            let mut ids = Vec::new();
            for seed in [FIRST, SECOND] {
                let frames = answer(Source::Gemini(mode), raw.as_bytes(), client, mode, seed);
                let id = call_id(&frames, mode, client);
                assert_eq!(id, &json!(format!("{prefix}_{seed}_t0")));
                if matches!(client, Client::Responses) && mode == BodyMode::Streaming {
                    assert_response_ids(&frames, &[format!("fc_{seed}_t0")]);
                    for item in frames.iter().filter_map(|frame| frame.get("item")) {
                        assert_eq!(&item["call_id"], id);
                    }
                }
                ids.push(id.clone());
            }
            assert_ne!(ids[0], ids[1]);
            assert_replay(client, &ids);
        }
    }
}

fn replay(client: Client, ids: &[Value]) -> (P, Value) {
    match client {
        Client::Responses => {
            let mut input = vec![json!({"role":"user","content":"look it up"})];
            for (i, id) in ids.iter().enumerate() {
                input.push(json!({"type":"function_call","call_id":id,"name":"lookup","arguments":"{}"}));
                input.push(json!({"type":"function_call_output","call_id":id,"output":format!("result {i}")}));
            }
            (P::Responses, json!({"model":"gemini-2.5-flash-lite","input":input}))
        }
        Client::Chat => {
            let mut messages = vec![json!({"role":"user","content":"look it up"})];
            for (i, id) in ids.iter().enumerate() {
                messages.push(json!({"role":"assistant","tool_calls":[{"id":id,"type":"function","function":{"name":"lookup","arguments":"{}"}}]}));
                messages.push(json!({"role":"tool","tool_call_id":id,"content":format!("result {i}")}));
            }
            (P::Chat, json!({"model":"gemini-2.5-flash-lite","messages":messages}))
        }
        Client::Anthropic => {
            let mut messages = vec![json!({"role":"user","content":"look it up"})];
            for (i, id) in ids.iter().enumerate() {
                messages.push(
                    json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":"lookup","input":{}}]}),
                );
                messages.push(json!({"role":"user","content":[{"type":"tool_result","tool_use_id":id,"content":format!("result {i}")}]}));
            }
            (
                P::Anthropic,
                json!({"model":"gemini-2.5-flash-lite","max_tokens":128,"messages":messages}),
            )
        }
        Client::Gemini => unreachable!(),
    }
}

fn assert_replay(client: Client, ids: &[Value]) {
    let (from, request) = replay(client, ids);
    let gemini = translate(from, P::Gemini, &request).unwrap();
    let claude = translate(from, P::Anthropic, &request).unwrap();
    let openai = translate(from, P::Responses, &request).unwrap();
    let calls = items(&openai, "function_call");
    let results = items(&openai, "function_call_output");
    for (i, id) in ids.iter().enumerate() {
        let model = 2 * i + 1;
        let user = model + 1;
        assert_eq!(&gemini["contents"][model]["parts"][0]["functionCall"]["id"], id);
        let result = &gemini["contents"][user]["parts"][0]["functionResponse"];
        assert_eq!(
            result,
            &json!({"id":id,"name":"lookup","response":{"result":format!("result {i}")}})
        );
        assert_eq!(&claude["messages"][model]["content"][0]["id"], id);
        assert_eq!(&claude["messages"][user]["content"][0]["tool_use_id"], id);
        assert_eq!(&calls[i]["call_id"], id);
        assert_eq!(&results[i]["call_id"], id);
        assert_eq!(results[i]["output"], format!("result {i}"));
    }
}

fn assert_response_ids(frames: &[Value], ids: &[String]) {
    let items = frames.last().unwrap()["response"]["output"].as_array().unwrap();
    assert_eq!(items.len(), ids.len());
    for (item, id) in items.iter().zip(ids) {
        assert_eq!(item["id"], *id);
    }
    for frame in frames {
        if let Some(index) = frame["output_index"].as_u64() {
            let id = &ids[index as usize];
            if let Some(item) = frame.get("item") {
                assert_eq!(item["id"], *id, "{frame}");
            }
            if let Some(named) = frame.get("item_id") {
                assert_eq!(named, id, "{frame}");
            }
        }
    }
}

#[test]
fn claude_items_have_native_prefixes_and_keep_the_provider_call_id() {
    let mut wire = String::new();
    let events = [
        json!({"type":"message_start","message":{"id":"msg_up","model":"claude","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"plan"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"looking"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_native","name":"lookup","input":{}}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    for event in events {
        let kind = event["type"].as_str().unwrap();
        wire.push_str(&format!("event: {kind}\ndata: {event}\n\n"));
    }
    for seed in [FIRST, SECOND] {
        let ids = [
            format!("rs_{seed}_r0"),
            format!("msg_{seed}_i0"),
            format!("fc_{seed}_t0"),
        ];
        let run = |mode| answer(Source::Anthropic, wire.as_bytes(), Client::Responses, mode, seed);
        let streaming = run(BodyMode::Streaming);
        assert_response_ids(&streaming, &ids);
        let buffered = run(BodyMode::Buffered);
        assert_eq!(buffered[0]["output"], streaming.last().unwrap()["response"]["output"]);
        assert_eq!(buffered[0]["output"][2]["call_id"], "toolu_native");
    }
}

#[test]
fn gemini_egress_still_omits_an_absent_call_id() {
    let raw = gemini_body().to_string();
    let buffered = answer(
        Source::Gemini(BodyMode::Buffered),
        raw.as_bytes(),
        Client::Gemini,
        BodyMode::Buffered,
        FIRST,
    );
    let streamed = answer(
        Source::Gemini(BodyMode::Buffered),
        raw.as_bytes(),
        Client::Gemini,
        BodyMode::Streaming,
        FIRST,
    );
    for frames in [&buffered, &streamed] {
        let call = frames
            .iter()
            .find_map(|frame| frame.pointer("/candidates/0/content/parts/0/functionCall"))
            .unwrap();
        assert_eq!(call, &json!({"name":"lookup","args":{}}));
    }
}

#[test]
fn a_responses_item_keeps_the_id_already_sent_to_the_client() {
    let head = json!({"type":"response.output_item.added","output_index":0,
        "item":{"type":"function_call","name":"lookup","arguments":""}});
    let tail = json!({"type":"response.output_item.done","output_index":0,
        "item":{"type":"function_call","id":"fc_native","call_id":"call_native","name":"lookup","arguments":"{}"}});
    let done =
        json!({"type":"response.completed","response":{"id":"resp_up","status":"completed","output":[tail["item"]]}});
    let wire = format!("data: {head}\n\ndata: {tail}\n\ndata: {done}\n\n");
    let run = |mode| {
        answer(
            Source::Responses(BodyMode::Streaming),
            wire.as_bytes(),
            Client::Responses,
            mode,
            FIRST,
        )
    };
    let streaming = run(BodyMode::Streaming);
    assert_response_ids(&streaming, &[format!("fc_{FIRST}_i0")]);
    assert_eq!(
        streaming.last().unwrap()["response"]["output"][0]["call_id"],
        "call_native"
    );
    let buffered = run(BodyMode::Buffered);
    assert_eq!(buffered[0]["output"][0]["id"], "fc_native");
    assert_eq!(buffered[0]["output"][0]["call_id"], "call_native");
}
