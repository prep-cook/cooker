//! Members and shapes one protocol carries that another protocol's client must receive, or must
//! not be failed by.

#[path = "semantic/mod.rs"]
mod semantic;

use ck_provider::codec::{
    self, BodyMode, Operation, RequestEgress, RequestIngress, ResponseEgress, ResponseIngress,
    event::{Direction, Identity, LocalId},
};
use ck_stream::{Read, ScratchLease};
use ck_translate::{anthropic, chat, responses};
use semantic::Mapped;
use serde_json::{Value, json};
use std::task::Poll;

const LIMIT: u64 = 1 << 20;
const MODES: [BodyMode; 2] = [BodyMode::Buffered, BodyMode::Streaming];

fn identity(direction: Direction) -> Identity {
    Identity {
        request_id: LocalId::new("request").unwrap(),
        stream_id: LocalId::new("stream").unwrap(),
        attempt: 1,
        direction,
    }
}

fn bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::new();
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

/// Event stream of `records`, each under its `type` as the event name when it has one.
fn sse(records: &[Value]) -> String {
    records
        .iter()
        .map(|record| match record["type"].as_str() {
            Some(name) => format!("event: {name}\ndata: {record}\n\n"),
            None => format!("data: {record}\n\n"),
        })
        .collect()
}

/// Runs `input` through `ingress` and then `egress`, and returns the client bytes of an answer
/// that ended normally.
fn answer(m: &mut Mapped, mut ingress: impl ResponseIngress, input: &str, mut egress: impl ResponseEgress) -> String {
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    for chunk in input.as_bytes().chunks(13) {
        ingress.advance(&mut m.writer, chunk).unwrap();
    }
    ingress.finish(&mut m.writer).unwrap();
    let mut output = Vec::new();
    while let Poll::Ready(Some(Read::Record(lease))) = reader.try_next() {
        egress
            .advance(&mut m.writer, lease, |part| {
                output.extend_from_slice(&bytes(&part));
                Ok(())
            })
            .unwrap();
    }
    egress.finish().unwrap();
    String::from_utf8(output).unwrap()
}

/// The JSON values of a client body: the whole body, or each event's data.
fn records(output: &str, mode: BodyMode) -> Vec<Value> {
    if mode == BodyMode::Buffered {
        return vec![serde_json::from_str(output).unwrap()];
    }
    output
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

macro_rules! ingress {
    ($m:ident, $module:ident, $mode:expr) => {
        codec::$module::response::Ingress::new(
            &mut $m.writer,
            identity(Direction::Response),
            Operation::Generate,
            $mode,
            LIMIT,
        )
        .unwrap()
    };
}

fn chat_client(m: &mut Mapped, mode: BodyMode) -> chat::egress::Egress {
    let identity = identity(Direction::Response);
    chat::egress::Egress::new(&mut m.writer, identity, Operation::Generate, mode, true, |_| {}).unwrap()
}

/// A Responses answer of one text message whose response object also has `extra`.
fn responses_answer(extra: &Value) -> (String, String) {
    let part = json!({"type":"output_text","text":"hi","annotations":[]});
    let item = json!({"id":"i","type":"message","role":"assistant","status":"completed","content":[part]});
    let mut done = json!({"id":"resp_a","object":"response","model":"m","created_at":1,"status":"completed",
        "output":[item],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}});
    done.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let mut created = done.clone();
    created["status"] = json!("in_progress");
    created["output"] = json!([]);
    created.as_object_mut().unwrap().remove("usage");
    if created["service_tier"].is_string() {
        created["service_tier"] = json!("auto");
    }
    let events = sse(&[
        json!({"type":"response.created","response":created}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"i","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","item_id":"i","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","item_id":"i","output_index":0,"content_index":0,"delta":"hi"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":done}),
    ]);
    (done.to_string(), events)
}

#[test]
fn responses_tier_and_fingerprint_reach_chat_clients() {
    let extras = [
        json!({"service_tier":"default"}),
        json!({"service_tier":"priority","system_fingerprint":"fp_1"}),
        json!({"service_tier":null,"system_fingerprint":null}),
        json!({}),
    ];
    for extra in &extras {
        let (buffered, streamed) = responses_answer(extra);
        for (upstream, input) in [(BodyMode::Buffered, &buffered), (BodyMode::Streaming, &streamed)] {
            for mode in MODES {
                let mut m = Mapped::new();
                let ingress = ingress!(m, responses, upstream);
                let egress = chat_client(&mut m, mode);
                let records = records(&answer(&mut m, ingress, input, egress), mode);
                let last = records.last().unwrap();
                for name in ["service_tier", "system_fingerprint"] {
                    assert_eq!(
                        last.get(name),
                        extra.get(name).filter(|v| !v.is_null()),
                        "{name} {records:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn responses_tier_and_fingerprint_are_on_the_first_chat_tool_chunk() {
    let response = json!({"id":"resp_a","object":"response","model":"m","created_at":1,"status":"in_progress",
        "service_tier":"auto","system_fingerprint":"fp_1","output":[]});
    let item = json!({"id":"i","type":"function_call","call_id":"c1","name":"f","arguments":"{}","status":"completed"});
    let mut done = response.clone();
    done["status"] = json!("completed");
    done["output"] = json!([item]);
    done["usage"] = json!({"input_tokens":1,"output_tokens":1,"total_tokens":2});
    let events = sse(&[
        json!({"type":"response.created","response":response}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"i","type":"function_call","call_id":"c1","name":"f","arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","item_id":"i","output_index":0,"delta":"{}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":done}),
    ]);
    let mut m = Mapped::new();
    let ingress = ingress!(m, responses, BodyMode::Streaming);
    let egress = chat_client(&mut m, BodyMode::Streaming);
    let records = records(&answer(&mut m, ingress, &events, egress), BodyMode::Streaming);
    let first = records
        .iter()
        .find(|r| r["choices"][0]["delta"]["tool_calls"].is_array())
        .unwrap();
    assert_eq!(first["service_tier"], "auto", "{records:?}");
    assert_eq!(first["system_fingerprint"], "fp_1", "{records:?}");
}

/// Gemini counts citation positions in bytes and rates safety; a Messages answer has no member
/// for either, and neither may cost the client the answer.
#[test]
fn gemini_ratings_and_citations_leave_a_messages_answer_whole() {
    let ratings = json!([{"category":"HARM_CATEGORY_HARASSMENT","probability":"NEGLIGIBLE"}]);
    let citations = json!({"citationSources":[{"startIndex":0,"endIndex":5,"uri":"https://e.example/a"}]});
    let part = |text: &str| json!({"role":"model","parts":[{"text":text}]});
    let body = json!({"responseId":"r","modelVersion":"gemini","candidates":[{"index":0,"content":part("cited"),
        "citationMetadata":citations,"safetyRatings":ratings,"finishReason":"STOP"}]});
    let stream = sse(&[
        json!({"responseId":"r","modelVersion":"gemini","candidates":[{"index":0,"content":part("ci"),"safetyRatings":ratings}]}),
        json!({"responseId":"r","candidates":[{"index":0,"content":part("ted"),"citationMetadata":citations,"safetyRatings":ratings}]}),
        json!({"responseId":"r","candidates":[{"index":0,"safetyRatings":ratings,"citationMetadata":citations,"finishReason":"STOP"}]}),
    ]);
    for (upstream, input) in [(BodyMode::Buffered, body.to_string()), (BodyMode::Streaming, stream)] {
        for mode in MODES {
            let mut m = Mapped::new();
            let ingress = ingress!(m, gemini, upstream);
            let egress = anthropic::egress::Egress::new(
                &mut m.writer,
                identity(Direction::Response),
                Operation::Generate,
                mode,
                |_| {},
            )
            .unwrap();
            let records = records(&answer(&mut m, ingress, &input, egress), mode);
            let text: String = records
                .iter()
                .flat_map(|r| match r["content"].as_array() {
                    Some(blocks) => blocks.iter().filter_map(|block| block["text"].as_str()).collect(),
                    None => r["delta"]["text"].as_str().into_iter().collect::<Vec<_>>(),
                })
                .collect();
            // The premise: the ingress did publish annotations for the egress to translate.
            let canonical = String::from_utf8(m.output(&m.writer)).unwrap();
            assert!(canonical.contains("event: x_ck.annotation\n"), "{canonical}");
            assert_eq!(text, "cited", "{records:?}");
            let end = records.last().unwrap();
            assert!(
                end["type"] == "message_stop" || end["stop_reason"] == "end_turn",
                "{records:?}"
            );
        }
    }
}

/// A citation is a web page by its type: a file citation is none, even with a `url`.
#[test]
fn file_citations_with_a_url_are_left_out_of_chat() {
    let web = json!({"type":"url_citation","start_index":0,"end_index":1,"url":"https://e.example/a","title":"t"});
    let file = json!({"type":"file_citation","index":0,"file_id":"file_1","filename":"f","url":"https://e.example/f"});
    let part = json!({"type":"output_text","text":"ab","annotations":[file, web]});
    let body = json!({"id":"r","model":"m","created_at":1,"status":"completed",
        "output":[{"id":"i","type":"message","role":"assistant","status":"completed","content":[part]}]});
    let mut m = Mapped::new();
    let ingress = ingress!(m, responses, BodyMode::Buffered);
    let egress = chat_client(&mut m, BodyMode::Buffered);
    let records = records(&answer(&mut m, ingress, &body.to_string(), egress), BodyMode::Buffered);
    assert_eq!(
        records[0]["choices"][0]["message"]["annotations"],
        json!([{"type":"url_citation","url_citation":{"start_index":0,"end_index":1,"url":"https://e.example/a","title":"t"}}])
    );
}

/// The request a destination receives for a Responses client's `input`.
fn sent(input: &Value, capability: &impl codec::Capability, egress: impl RequestEgress) -> Value {
    let mut m = Mapped::new();
    let identity = identity(Direction::Request);
    let mut ingress =
        responses::request::Ingress::new(&mut m.writer, &m.store, identity, Operation::Generate, LIMIT).unwrap();
    ingress
        .advance(&mut m.writer, &serde_json::to_vec(input).unwrap())
        .unwrap();
    let ready = ingress.finish(&mut m.writer, capability).unwrap();
    serde_json::from_slice(&bytes(&egress.encode(&ready, &mut m.writer).unwrap())).unwrap()
}

/// Codex sends `"namespace": null` for a call of a tool outside any namespace.
#[test]
fn a_call_with_a_null_namespace_reaches_every_destination() {
    let history = |call: Value| {
        json!({"model":"m","input":[
            {"type":"message","role":"user","content":[{"type":"input_text","text":"run"}]},
            call,
            {"type":"function_call_output","call_id":"c1","output":"ok"}],
            "tools":[{"type":"function","name":"f","parameters":{"type":"object","properties":{}}}]})
    };
    let call = json!({"type":"function_call","call_id":"c1","name":"f","arguments":"{}"});
    let mut with_null = call.clone();
    with_null["namespace"] = Value::Null;
    let (input, plain) = (history(with_null), history(call));
    let chat = || codec::chat::request::Egress {
        destination: "chat",
        upstream_stream: false,
    };
    let gemini = || codec::gemini::request::Egress {
        destination: "gemini",
        upstream_stream: false,
    };
    let claude = || codec::anthropic::request::Egress {
        destination: "anthropic",
        upstream_stream: false,
        default_max_tokens: Some(1024),
    };
    let chat_capability = codec::chat::request::ChatCapability;
    let gemini_capability = codec::gemini::request::GeminiCapability;
    let claude_capability = codec::anthropic::request::AnthropicCapability {
        default_max_tokens: Some(1024),
        ..Default::default()
    };
    let responses = || codec::responses::request::Egress {
        destination: "codex",
        upstream_stream: false,
    };
    let responses_capability = codec::responses::request::CodexCapability;
    assert_eq!(
        sent(&input, &responses_capability, responses()),
        sent(&plain, &responses_capability, responses())
    );
    assert_eq!(
        sent(&input, &chat_capability, chat()),
        sent(&plain, &chat_capability, chat())
    );
    assert_eq!(
        sent(&input, &gemini_capability, gemini()),
        sent(&plain, &gemini_capability, gemini())
    );
    assert_eq!(
        sent(&input, &claude_capability, claude()),
        sent(&plain, &claude_capability, claude())
    );
}

/// Chat answers whose `content` is null or empty beside the call.
fn chat_answers() -> Vec<(&'static str, BodyMode, String)> {
    let call = json!({"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}});
    let delta = |delta: Value, finish: Value| json!({"id":"r","model":"m","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    let mut cases = Vec::new();
    for content in [Value::Null, json!("")] {
        let message = json!({"role":"assistant","content":content,"refusal":null,"tool_calls":[call]});
        let body = json!({"id":"r","model":"m","choices":[{"index":0,"message":message,"finish_reason":"tool_calls"}]});
        cases.push(("chat", BodyMode::Buffered, body.to_string()));
        let mut started = call.clone();
        started["index"] = json!(0);
        let stream = sse(&[
            delta(json!({"role":"assistant","content":content}), Value::Null),
            delta(json!({"content":content,"tool_calls":[started]}), Value::Null),
            delta(json!({"content":content}), json!("tool_calls")),
        ]);
        cases.push(("chat", BodyMode::Streaming, format!("{stream}data: [DONE]\n\n")));
    }
    cases
}

/// Answers of every other upstream that carry a call and no text: `(protocol, upstream, body)`.
fn answers_with_only_a_call() -> Vec<(&'static str, BodyMode, String)> {
    let mut cases = chat_answers();
    let text = json!({"type":"text","text":""});
    let tool = json!({"type":"tool_use","id":"c1","name":"f","input":{}});
    let body = json!({"id":"r","type":"message","role":"assistant","model":"m","content":[text, tool],
        "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}});
    cases.push(("claude", BodyMode::Buffered, body.to_string()));
    let stream = sse(&[
        json!({"type":"message_start","message":{"id":"r","type":"message","role":"assistant","model":"m","content":[],"usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":text}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":tool}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ]);
    cases.push(("claude", BodyMode::Streaming, stream));
    let body = json!({"id":"r","type":"message","role":"assistant","model":"m","content":[tool],
        "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}});
    cases.push(("claude", BodyMode::Buffered, body.to_string()));
    let search = json!({"type":"server_tool_use","id":"s1","name":"web_search","input":{"query":"q"}});
    let result = json!({"type":"web_search_tool_result","tool_use_id":"s1","content":[]});
    let body = json!({"id":"r","type":"message","role":"assistant","model":"m","content":[search, result, tool],
        "stop_reason":"tool_use","usage":{"input_tokens":1,"output_tokens":1}});
    cases.push(("claude", BodyMode::Buffered, body.to_string()));
    let call = json!({"index":0,"id":"c1","type":"function","function":{"name":"f","arguments":"{}"}});
    let stream = sse(&[json!({"id":"r","model":"m","choices":[{"index":0,
        "delta":{"role":"assistant","content":null,"tool_calls":[call]},
        "logprobs":{"content":[],"refusal":[]},"finish_reason":"tool_calls"}]})]);
    cases.push(("chat", BodyMode::Streaming, format!("{stream}data: [DONE]\n\n")));
    let part = json!({"functionCall":{"name":"f","args":{}}});
    let candidate = |parts: Value| json!({"responseId":"r","modelVersion":"m","candidates":[{"index":0,"content":{"role":"model","parts":parts},"finishReason":"STOP"}]});
    for parts in [json!([part]), json!([{"text":""}, part]), json!([part, {"text":""}])] {
        let body = candidate(parts);
        cases.push(("gemini", BodyMode::Buffered, body.to_string()));
        cases.push(("gemini", BodyMode::Streaming, sse(&[body])));
    }
    cases
}

/// A tool call is not accompanied by a message item that says nothing.
#[test]
fn a_tool_call_brings_no_empty_message_item() {
    let mut empty = Vec::new();
    for (protocol, upstream, input) in &answers_with_only_a_call() {
        for mode in MODES {
            let mut m = Mapped::new();
            let id = LocalId::new("resp_test").unwrap();
            let producer = codec::identity::Producer {
                provider: LocalId::new("test").unwrap(),
                credential: [0; 32],
            };
            let egress =
                responses::egress::Egress::new(&mut m.writer, id, producer, Operation::Generate, mode, |_, _| {})
                    .unwrap();
            let output = match *protocol {
                "chat" => {
                    let ingress = codec::chat::response::Ingress::new(
                        &mut m.writer,
                        &m.store,
                        identity(Direction::Response),
                        Operation::Generate,
                        *upstream,
                        LIMIT,
                    )
                    .unwrap();
                    answer(&mut m, ingress, input, egress)
                }
                "claude" => {
                    let ingress = ingress!(m, anthropic, *upstream);
                    answer(&mut m, ingress, input, egress)
                }
                _ => {
                    let ingress = ingress!(m, gemini, *upstream);
                    answer(&mut m, ingress, input, egress)
                }
            };
            let records = records(&output, mode);
            let last = records.last().unwrap();
            let done = last["response"]["output"]
                .as_array()
                .or(last["output"].as_array())
                .unwrap();
            let place = done.iter().position(|item| item["type"] == "function_call");
            // Only the case with a hosted search has items before its call.
            let expected = if input.contains("web_search") {
                done.len() - 1
            } else {
                0
            };
            assert_eq!(place, Some(expected), "{protocol} {upstream:?} {mode:?} {done:?}");
            for record in &records {
                if record["item"]["type"] == "function_call" {
                    assert_eq!(
                        record["output_index"], expected,
                        "{protocol} {upstream:?} {mode:?} {record}"
                    );
                }
            }
            for record in records {
                let items = match record["output"].as_array() {
                    Some(items) => items.clone(),
                    None if record["type"] == "response.output_item.done" => vec![record["item"].clone()],
                    None => record["response"]["output"].as_array().cloned().unwrap_or_default(),
                };
                for item in items {
                    let says = |part: &Value| part["text"] != "";
                    if item["type"] == "message" && !item["content"].as_array().unwrap().iter().any(says) {
                        empty.push(format!("EMPTY {protocol} {upstream:?} {mode:?} {}", item["content"]));
                    }
                }
            }
        }
    }
    assert!(empty.is_empty(), "{}", empty.join("\n"));
}
