mod support;

use ck_provider::antigravity_exec::AntigravityIngress;
use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, ResponseEgress, ResponseIngress};
use ck_provider::codec::{anthropic, chat, gemini, interactions, responses};
use serde_json::{Value, json};
use std::task::Poll;
use support::{Streams, identity};

fn chat_calls(
    events: Vec<Value>,
    ingress: impl FnOnce(&Streams, &mut ck_stream::Writer) -> Box<dyn ResponseIngress>,
) -> Vec<Value> {
    let streams = Streams::new();
    let mut writer = streams.request();
    let mut reader = streams.reader(writer.id());
    let mut ingress = ingress(&streams, &mut writer);
    let mut egress = ck_translate::chat::egress::Egress::new(
        &mut writer,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        false,
        |_| {},
    )
    .unwrap();
    let mut output = Vec::new();
    for event in events {
        let data = if event == "[DONE]" {
            "[DONE]".to_owned()
        } else {
            event.to_string()
        };
        ingress
            .advance(&mut writer, format!("data: {data}\n\n").as_bytes())
            .unwrap();
    }
    ingress.finish(&mut writer).unwrap();
    while let Poll::Ready(Some(ck_stream::Read::Record(record))) = reader.try_next() {
        egress
            .advance(&mut writer, record, |part| {
                let mut offset = 0;
                while offset < part.len() {
                    let bytes = part.chunk(offset)?;
                    output.extend_from_slice(bytes);
                    offset += bytes.len();
                }
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    let output = std::str::from_utf8(&output).unwrap();
    assert!(output.ends_with("data: [DONE]\n\n"), "{output}");
    output
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str::<Value>(data).unwrap())
        .flat_map(|event| event["choices"].as_array().cloned().unwrap_or_default())
        .flat_map(|choice| choice["delta"]["tool_calls"].as_array().cloned().unwrap_or_default())
        .collect()
}

fn assert_calls(calls: Vec<Value>, indexes: [u64; 2], fragments: &[&[&str]; 2]) {
    let mut calls = calls.into_iter();
    for ((index, name), fragments) in indexes.into_iter().zip(["first", "second"]).zip(fragments) {
        let start = calls.next().expect("call start");
        assert_eq!(start["index"], index, "{start}");
        assert_eq!(start["function"]["name"], name);
        for fragment in *fragments {
            let delta = calls.next().expect("arguments delta");
            assert_eq!(delta, json!({"index":index,"function":{"arguments":fragment}}));
        }
    }
    assert_eq!(calls.next(), None);
}

const LIMIT: u64 = 1 << 22;
const STREAM: BodyMode = BodyMode::Streaming;
const GENERATE: Operation = Operation::Generate;
const SPLIT: &[&[&str]; 2] = &[&["{\"a\":", "1}"], &["{\"b\":", "2}"]];
const RESPONSES: &[&[&str]; 2] = &[&["", "{\"a\":", "1}"], &["", "{\"b\":", "2}"]];
const WHOLE: &[&[&str]; 2] = &[&["{\"a\":1}"], &["{\"b\":2}"]];

fn response_events() -> Vec<Value> {
    let mut events = vec![json!({"type":"response.created","response":{"id":"r","model":"m","created_at":2}})];
    let mut output = Vec::new();
    for (i, (name, fragments)) in ["first", "second"].into_iter().zip(SPLIT).enumerate() {
        let index = 2 * i;
        let reason = json!({"type":"reasoning","id":format!("reason{i}"),"summary":[]});
        events.push(json!({"type":"response.output_item.added","output_index":index,"item":reason}));
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":reason}));
        output.push(reason);
        let id = format!("item{i}");
        let mut call = json!({"type":"function_call","id":id,"call_id":format!("call{i}"),"name":name,"arguments":""});
        events.push(json!({"type":"response.output_item.added","output_index":index+1,"item":call}));
        for fragment in *fragments {
            events.push(json!({"type":"response.function_call_arguments.delta","output_index":index+1,"item_id":id,"delta":fragment}));
        }
        call["arguments"] = json!(fragments.concat());
        call["status"] = json!("completed");
        events.push(json!({"type":"response.output_item.done","output_index":index+1,"item":call}));
        output.push(call);
    }
    events.push(json!({"type":"response.completed","response":{"id":"r","model":"m","created_at":2,"status":"completed","output":output}}));
    events
}

#[test]
fn responses_and_antigravity_chat_indexes() {
    for antigravity in [false, true] {
        let calls = chat_calls(response_events(), |_, w| {
            let ingress =
                responses::response::Ingress::new(w, identity(Direction::Response), GENERATE, STREAM, LIMIT).unwrap();
            if antigravity {
                Box::new(AntigravityIngress::Responses(Box::new(ingress)))
            } else {
                Box::new(ingress)
            }
        });
        assert_calls(calls, [0, 1], RESPONSES);
    }
}

#[test]
fn anthropic_chat_indexes() {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg","model":"m","type":"message","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
    ];
    for (i, (name, fragments)) in ["first", "second"].into_iter().zip(SPLIT).enumerate() {
        let index = 2 * i;
        events.extend([
            json!({"type":"content_block_start","index":index,"content_block":{"type":"server_tool_use","id":format!("srv{i}"),"name":"web_search","input":{}}}),
            json!({"type":"content_block_stop","index":index}),
            json!({"type":"content_block_start","index":index+1,"content_block":{"type":"tool_use","id":format!("call{i}"),"name":name,"input":{}}}),
        ]);
        for fragment in *fragments {
            events.push(json!({"type":"content_block_delta","index":index+1,"delta":{"type":"input_json_delta","partial_json":fragment}}));
        }
        events.push(json!({"type":"content_block_stop","index":index+1}));
    }
    events.extend([
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    let calls = chat_calls(events, |_, w| {
        Box::new(anthropic::response::Ingress::new(w, identity(Direction::Response), GENERATE, STREAM, LIMIT).unwrap())
    });
    assert_calls(calls, [0, 1], SPLIT);
}

#[test]
fn gemini_chat_indexes() {
    let candidates: Vec<_> = [0, 1]
        .map(|index| {
            json!({"index":index,"content":{"role":"model","parts":[
            {"thought":true,"text":"plan"}, {"functionCall":{"id":"call0","name":"first","args":{"a":1}}},
            {"text":"next"}, {"functionCall":{"id":"call1","name":"second","args":{"b":2}}}
        ]},"finishReason":"STOP"})
        })
        .into();
    let events = vec![json!({"responseId":"r","modelVersion":"m","candidates":candidates})];
    let calls = chat_calls(events, |_, w| {
        Box::new(gemini::response::Ingress::new(w, identity(Direction::Response), GENERATE, STREAM, LIMIT).unwrap())
    });
    assert_eq!(calls.len(), 8);
    for choice in calls.chunks(4) {
        assert_calls(choice.to_vec(), [0, 1], WHOLE);
    }
}

#[test]
fn interactions_chat_indexes() {
    let mut events = vec![json!({"event_type":"interaction.created","interaction":{"id":"r","model":"m"}})];
    for (i, (name, fragments)) in ["first", "second"].into_iter().zip(SPLIT).enumerate() {
        let index = 2 * i;
        events.extend([
            json!({"event_type":"step.start","index":index,"step":{"type":"text"}}),
            json!({"event_type":"step.delta","index":index,"delta":{"type":"text","text":"next"}}),
            json!({"event_type":"step.stop","index":index}),
            json!({"event_type":"step.start","index":index+1,"step":{"type":"function_call","id":format!("call{i}"),"name":name}}),
        ]);
        for fragment in *fragments {
            events.push(json!({"event_type":"step.delta","index":index+1,"delta":{"type":"arguments_delta","arguments":fragment}}));
        }
        events.push(json!({"event_type":"step.stop","index":index+1}));
    }
    events
        .push(json!({"event_type":"interaction.completed","interaction":{"id":"r","model":"m","status":"completed"}}));
    let calls = chat_calls(events, |_, w| {
        Box::new(
            interactions::response::Ingress::new(w, identity(Direction::Response), GENERATE, STREAM, LIMIT).unwrap(),
        )
    });
    assert_calls(calls, [0, 1], SPLIT);
}

#[test]
fn native_chat_indexes_are_unchanged() {
    let chunk = |delta: Value, finish: Value| json!({"id":"r","model":"m","created":1,"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    let mut events = Vec::new();
    for ((index, name), fragments) in [3, 1].into_iter().zip(["first", "second"]).zip(SPLIT) {
        events.push(chunk(json!({"content":"next"}), Value::Null));
        events.push(chunk(json!({"tool_calls":[{"index":index,"id":format!("call{index}"),"type":"function","function":{"name":name}}]}), Value::Null));
        for fragment in *fragments {
            events.push(chunk(
                json!({"tool_calls":[{"index":index,"function":{"arguments":fragment}}]}),
                Value::Null,
            ));
        }
    }
    events.extend([chunk(json!({}), json!("tool_calls")), json!("[DONE]")]);
    let calls = chat_calls(events, |streams, w| {
        Box::new(
            chat::response::Ingress::new(
                w,
                &streams.store,
                identity(Direction::Response),
                GENERATE,
                STREAM,
                LIMIT,
            )
            .unwrap(),
        )
    });
    assert_calls(calls, [3, 1], SPLIT);
}
