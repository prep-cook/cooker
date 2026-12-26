//! A streamed answer's text and thought parts reach every client in one block each.

use super::{bytes, identity, semantic::Mapped};
use ck_provider::codec::{
    self, BodyMode, Operation, ResponseEgress, ResponseIngress,
    event::{Direction, LocalId},
};
use ck_stream::Writer;
use ck_translate::{anthropic, chat, gemini, responses};
use serde_json::{Value, json};
use std::task::Poll;

#[derive(Clone, Copy)]
pub(super) enum Client {
    Messages,
    Responses,
    Chat,
    Gemini,
}

pub(super) struct Run {
    /// What the client got for each upstream chunk, then at the end of the upstream stream.
    pub(super) steps: Vec<String>,
    /// Each canonical record's name and data.
    canonical: Vec<(String, Value)>,
}

fn feed(egress: &mut impl ResponseEgress, writer: &mut Writer, reader: &mut ck_stream::Reader, out: &mut String) {
    while let Poll::Ready(Some(ck_stream::Read::Record(lease))) = reader.try_next() {
        egress
            .advance(writer, lease, |part| {
                out.push_str(std::str::from_utf8(&bytes(&part)).unwrap());
                Ok(())
            })
            .unwrap();
    }
}

/// Runs `chunks` of one upstream through a client's egress; a `cut` upstream ends early.
fn run<I: ResponseIngress>(
    client: Client,
    mode: BodyMode,
    ingress: impl FnOnce(&mut Mapped) -> I,
    chunks: &[Vec<u8>],
    cut: bool,
) -> Run {
    let mut m = Mapped::new();
    let mut reader = m.store.reader(m.writer.id(), 0).unwrap();
    let mut ingress = ingress(&mut m);
    let mut steps = Vec::new();
    macro_rules! drive {
        ($egress:expr) => {{
            let mut egress = $egress;
            for chunk in chunks {
                ingress.advance(&mut m.writer, chunk).unwrap();
                let mut out = String::new();
                feed(&mut egress, &mut m.writer, &mut reader, &mut out);
                steps.push(out);
            }
            assert_eq!(ingress.finish(&mut m.writer).is_err(), cut);
            let mut out = String::new();
            feed(&mut egress, &mut m.writer, &mut reader, &mut out);
            steps.push(out);
            egress.finish().unwrap();
        }};
    }
    let id = identity(Direction::Response);
    let writer = &mut m.writer;
    match client {
        Client::Messages => {
            drive!(anthropic::egress::Egress::new(writer, id, Operation::Generate, mode, |_| {}).unwrap());
        }
        Client::Responses => {
            let producer = codec::identity::Producer {
                provider: LocalId::new("test").unwrap(),
                credential: [0; 32],
            };
            let response = LocalId::new("resp_test").unwrap();
            drive!(
                responses::egress::Egress::new(writer, response, producer, Operation::Generate, mode, |_, _| {})
                    .unwrap()
            );
        }
        Client::Chat => {
            drive!(chat::egress::Egress::new(writer, id, Operation::Generate, mode, true, |_| {}).unwrap());
        }
        Client::Gemini => {
            drive!(gemini::egress::Egress::new(writer, id, Operation::Generate, mode, |_| {}).unwrap());
        }
    }
    let canonical = std::str::from_utf8(&m.output(&m.writer))
        .unwrap()
        .split("\n\n")
        .filter_map(|record| {
            let data = record.lines().find_map(|line| line.strip_prefix("data: "))?;
            let name = record.lines().find_map(|line| line.strip_prefix("event: "));
            Some((name.unwrap_or("chunk").to_owned(), serde_json::from_str(data).unwrap()))
        })
        .collect();
    Run { steps, canonical }
}

pub(super) fn upstream(client: Client, mode: BodyMode, chunks: &[Value], cut: bool) -> Run {
    let chunks: Vec<Vec<u8>> = chunks
        .iter()
        .map(|chunk| match mode {
            BodyMode::Buffered => serde_json::to_vec(chunk).unwrap(),
            _ => format!("data: {chunk}\n\n").into_bytes(),
        })
        .collect();
    let ingress = |m: &mut Mapped| {
        codec::gemini::response::Ingress::new(
            &mut m.writer,
            identity(Direction::Response),
            Operation::Generate,
            mode,
            1024 * 1024,
        )
        .unwrap()
    };
    run(client, mode, ingress, &chunks, cut)
}

pub(super) fn chunk(parts: Value) -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":parts}}],"responseId":"r1","modelVersion":"gemini-x"})
}
pub(super) fn finish() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":5,"totalTokenCount":8},
        "responseId":"r1","modelVersion":"gemini-x"})
}

/// Thought, thought with signature, three text chunks, a call, text, finish.
fn parts() -> Vec<Value> {
    vec![
        json!({"text":"plan ","thought":true}),
        json!({"text":"done","thought":true,"thoughtSignature":"c2ln"}),
        json!({"text":"Hello "}),
        json!({"text":"wor"}),
        json!({"text":"ld"}),
        json!({"functionCall":{"id":"c1","name":"lookup","args":{"q":1}}}),
        json!({"text":"after"}),
    ]
}
fn streamed() -> Vec<Value> {
    parts()
        .into_iter()
        .map(|part| chunk(json!([part])))
        .chain([finish()])
        .collect()
}
fn buffered() -> Vec<Value> {
    let mut body = finish();
    body["candidates"][0]["content"]["parts"] = Value::Array(parts());
    vec![body]
}

/// Each step's bytes, a `--` line after each.
fn joined(run: &Run) -> String {
    run.steps.iter().map(|step| format!("{step}--\n")).collect()
}

fn check(client: Client, mode: BodyMode, name: &str, expected: &str) {
    let chunks = if mode == BodyMode::Buffered {
        buffered()
    } else {
        streamed()
    };
    let got = joined(&upstream(client, mode, &chunks, false));
    assert_eq!(got, expected, "{name}");
}

#[test]
fn messages_client_gets_one_block_per_run_of_parts() {
    use BodyMode::*;
    check(
        Client::Messages,
        Streaming,
        "messages.sse",
        include_str!("blocks/messages.sse"),
    );
    check(
        Client::Messages,
        Buffered,
        "messages.json",
        include_str!("blocks/messages.json"),
    );
}

#[test]
fn responses_client_gets_one_item_per_run_of_parts() {
    use BodyMode::*;
    check(
        Client::Responses,
        Streaming,
        "responses.sse",
        include_str!("blocks/responses.sse"),
    );
    check(
        Client::Responses,
        Buffered,
        "responses.json",
        include_str!("blocks/responses.json"),
    );
}

#[test]
fn chat_and_gemini_clients_get_their_parts_as_before() {
    use BodyMode::*;
    check(Client::Chat, Streaming, "chat.sse", include_str!("blocks/chat.sse"));
    check(Client::Chat, Buffered, "chat.json", include_str!("blocks/chat.json"));
    check(
        Client::Gemini,
        Streaming,
        "gemini.sse",
        include_str!("blocks/gemini.sse"),
    );
    check(
        Client::Gemini,
        Buffered,
        "gemini.json",
        include_str!("blocks/gemini.json"),
    );
}

/// `name item/block` of each of a candidate's canonical records about an item.
fn blocks(run: &Run, choice: u64) -> Vec<String> {
    run.canonical
        .iter()
        .filter(|(_, r)| r["x_ck"]["choice_index"] == choice && r["x_ck"]["item_id"].is_string())
        .map(|(name, r)| {
            let x = &r["x_ck"];
            let block = x["block_index"].as_u64().map_or(String::new(), |b| format!("/{b}"));
            format!("{name} {}{block}", x["item_id"].as_str().unwrap())
        })
        .collect()
}

#[test]
fn each_candidate_keeps_its_own_open_block() {
    let two = |first: &str, second: &str| {
        json!({"candidates":[{"index":0,"content":{"parts":[{"text":first}]}},
            {"index":1,"content":{"parts":[{"text":second,"thought":true}]}}]})
    };
    let end = json!({"candidates":[{"index":0,"finishReason":"STOP"},{"index":1,"finishReason":"STOP"}]});
    let chunks = [two("a", "x"), two("b", "y"), end];
    let run = upstream(Client::Gemini, BodyMode::Streaming, &chunks, false);
    for (choice, item) in [(0, "i0"), (1, "i1")] {
        let got = blocks(&run, choice);
        let block = format!("{item}/0");
        let expected = [
            format!("x_ck.item.start {item}"),
            format!("x_ck.block.start {block}"),
            format!("chunk {block}"),
            format!("chunk {block}"),
            format!("x_ck.block.end {block}"),
            format!("x_ck.item.end {item}"),
        ];
        assert_eq!(got, expected);
    }
    let parts: Vec<Value> = run
        .steps
        .concat()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .flat_map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["candidates"]
                .as_array()
                .unwrap()
                .clone()
        })
        .flat_map(|candidate| candidate["content"]["parts"].as_array().cloned().unwrap_or_default())
        .collect();
    for text in ["a", "b"] {
        assert!(parts.contains(&json!({"text":text})), "{parts:?}");
    }
    for text in ["x", "y"] {
        assert!(parts.contains(&json!({"thought":true,"text":text})), "{parts:?}");
    }
}

/// Parts that only their own block can carry stay apart, as does a part after a signature.
#[test]
fn a_part_with_other_members_takes_its_own_block() {
    let chunks = [
        chunk(json!([{"text":"a"}, {"text":"b","vendor":1}, {"text":"c","thought":false}])),
        chunk(json!([{"text":"d"}, {"thoughtSignature":"c2ln"}, {"text":"e"}])),
        finish(),
    ];
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let chunks = if mode == BodyMode::Buffered {
            let mut body = finish();
            body["candidates"][0]["content"]["parts"] = chunks[..2]
                .iter()
                .flat_map(|c| c["candidates"][0]["content"]["parts"].as_array().unwrap().clone())
                .collect();
            vec![body]
        } else {
            chunks.to_vec()
        };
        let run = upstream(Client::Gemini, mode, &chunks, false);
        let starts = run
            .canonical
            .iter()
            .filter(|(name, _)| name == "x_ck.block.start")
            .count();
        assert_eq!(starts, 6);
        let got = run.steps.concat();
        for part in [
            r#"{"text":"b","vendor":1}"#,
            r#"{"text":"c","thought":false}"#,
            r#"{"thoughtSignature":"c2ln"}"#,
        ] {
            let part: Value = serde_json::from_str(part).unwrap();
            let body = got.replace("data: ", "");
            let found = body.split("\n\n").filter(|l| !l.trim().is_empty()).any(|l| {
                serde_json::from_str::<Value>(l).unwrap()["candidates"][0]["content"]["parts"]
                    .as_array()
                    .is_some_and(|parts| parts.contains(&part))
            });
            assert!(found, "{part} in {got}");
        }
    }
}

fn event_types(run: &Run) -> Vec<String> {
    run.steps
        .concat()
        .lines()
        .filter_map(|line| line.strip_prefix("event: ").map(str::to_owned))
        .collect()
}

/// A cut in the middle of a text block ends the client's stream as a Chat upstream's cut does.
#[test]
fn a_cut_ends_as_a_chat_upstreams_cut_does() {
    let gemini = [chunk(json!([{"text":"Hel"}])), chunk(json!([{"text":"lo"}]))];
    let delta = |text: &str| {
        let row = json!({"id":"r1","model":"m","created":1,"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]});
        format!("data: {row}\n\n").into_bytes()
    };
    let chat = [delta("Hel"), delta("lo")];
    for client in [Client::Messages, Client::Responses] {
        let from_gemini = upstream(client, BodyMode::Streaming, &gemini, true);
        let ingress = |m: &mut Mapped| {
            codec::chat::response::Ingress::new(
                &mut m.writer,
                &m.store,
                identity(Direction::Response),
                Operation::Generate,
                BodyMode::Streaming,
                1024 * 1024,
            )
            .unwrap()
        };
        let from_chat = run(client, BodyMode::Streaming, ingress, &chat, true);
        assert_eq!(event_types(&from_gemini), event_types(&from_chat));
    }
    let got = upstream(Client::Gemini, BodyMode::Streaming, &gemini, true)
        .steps
        .concat();
    assert!(
        got.contains(r#"{"text":"Hel"}"#) && got.contains(r#"{"text":"lo"}"#) && got.contains(r#""error""#),
        "{got}"
    );
}

/// The Responses output items of the client bytes `got`, after checking that a stream names each
/// item's place in the final output, adds and completes it once, completes a reasoning item
/// before it adds the next one and completes it as the final output has it.
pub(super) fn output_items(got: &str, mode: BodyMode) -> Vec<Value> {
    if matches!(mode, BodyMode::Buffered) {
        let body: Value = serde_json::from_str(got).unwrap();
        return body["output"].as_array().unwrap().clone();
    }
    let events: Vec<Value> = got
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let output = events.last().unwrap()["response"]["output"].as_array().unwrap().clone();
    for event in &events {
        let id = event["item"]["id"].as_str().or(event["item_id"].as_str());
        if let Some(id) = id {
            assert_eq!(
                output[event["output_index"].as_u64().unwrap() as usize]["id"],
                id,
                "{got}"
            );
        }
    }
    for item in &output {
        for name in ["response.output_item.added", "response.output_item.done"] {
            let count = events
                .iter()
                .filter(|e| e["type"] == name && e["item"]["id"] == item["id"])
                .count();
            assert_eq!(count, 1, "{name} of {item} in {got}");
        }
    }
    let at = |name: &str, item: &Value| {
        events
            .iter()
            .position(|e| e["type"] == name && e["item"]["id"] == item["id"])
            .unwrap()
    };
    for pair in output.windows(2).filter(|pair| pair[0]["type"] == "reasoning") {
        let added = at("response.output_item.added", &pair[0]);
        let done = at("response.output_item.done", &pair[0]);
        let next = at("response.output_item.added", &pair[1]);
        assert!(added < done && done < next, "{got}");
    }
    for item in output.iter().filter(|item| item["type"] == "reasoning") {
        assert_eq!(events[at("response.output_item.done", item)]["item"], *item, "{got}");
    }
    output
}

fn item_types(output: &[Value]) -> String {
    let types: Vec<&str> = output.iter().map(|item| item["type"].as_str().unwrap()).collect();
    types.join(" ")
}

/// The signature of each model part Gemini gets when a Codex client replays `output`.
fn replayed(output: &[Value]) -> Vec<Value> {
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]});
    let mut input = vec![user];
    input.extend_from_slice(output);
    for item in output.iter().filter(|item| item["type"] == "function_call") {
        input.push(json!({"type":"function_call_output","call_id":item["call_id"],"output":"ok"}));
    }
    let request = super::clients::codex(&json!({"model":"gm-model","input":input})).unwrap();
    request["contents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["role"] == "model")
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .map(|part| part["thoughtSignature"].clone())
        .collect()
}

/// An empty message between a reasoning item and the call it signs is left out; the signature is not.
#[test]
fn an_empty_message_does_not_take_the_signature_of_the_next_call() {
    let call = |id: &str| json!({"type":"function_call","call_id":id,"name":"lookup","arguments":"{}"});
    let output = [
        call("a"),
        json!({"type":"reasoning","summary":[],"encrypted_content":"ck.signs-next-call.v1.EgMKAQE="}),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":""}]}),
        call("b"),
    ];
    assert_eq!(
        replayed(&output),
        [json!("skip_thought_signature_validator"), json!("EgMKAQE=")]
    );
}

/// No call leaves a message item with an empty part behind: a signature no shown part can hold
/// is a reasoning item ahead of what it signs, and the client's replay returns it there.
#[test]
fn a_signature_without_text_is_a_reasoning_item_that_replays_on_its_part() {
    // Protobuf field 2 holding field 1, the form of a Gemini thought signature.
    let signature = "EgMKAQE=";
    let marker = "skip_thought_signature_validator";
    let call = |id: &str| json!({"functionCall":{"id":id,"name":"lookup","args":{}}});
    let signed = |mut part: Value| {
        part["thoughtSignature"] = signature.into();
        part
    };
    let text = json!({"text":"a"});
    for (parts, types, sent) in [
        (
            json!([call("c1"), text]),
            "function_call message",
            json!([marker, null]),
        ),
        (
            json!([signed(call("c1"))]),
            "reasoning function_call",
            json!([signature]),
        ),
        (
            json!([call("c1"), call("c2")]),
            "function_call function_call",
            json!([marker, null]),
        ),
        (
            json!([signed(call("c1")), call("c2")]),
            "reasoning function_call function_call",
            json!([signature, null]),
        ),
        (
            json!([text, signed(call("c1"))]),
            "message reasoning function_call",
            json!([null, signature]),
        ),
        (json!([signed(text.clone())]), "message", json!([signature])),
        (
            json!([{"thought":true,"thoughtSignature":signature}, call("c1")]),
            "reasoning function_call",
            json!([signature, marker]),
        ),
        // These sign no call either, so each goes back as a part of its own.
        (json!([signed(json!({"text":""}))]), "reasoning", json!([signature])),
        (json!([{"thoughtSignature":signature}]), "reasoning", json!([signature])),
        (
            json!([{"thoughtSignature":signature,"thought":false}]),
            "reasoning",
            json!([signature]),
        ),
    ] {
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            let mut answer = finish();
            answer["candidates"][0]["content"]["parts"] = parts.clone();
            let got = upstream(Client::Responses, mode, &[answer], false).steps.concat();
            let output = output_items(&got, mode);
            assert_eq!(item_types(&output), types, "{parts}");
            for item in &output {
                match item["type"].as_str().unwrap() {
                    "reasoning" => {
                        let carried = item["encrypted_content"].as_str().unwrap();
                        assert!(carried.ends_with(signature), "{item}");
                        assert_eq!(item["summary"], json!([]), "{item}");
                    }
                    "message" => assert_eq!(item["content"][0]["text"], "a", "{item}"),
                    _ => assert!(item.get("encrypted_content").is_none(), "{item}"),
                }
            }
            assert_eq!(json!(replayed(&output)), sent, "{parts}");
        }
    }
}

/// The reasoning item stays ahead of its call when visible text comes in the finish chunk.
#[test]
fn a_signed_call_keeps_its_place_before_text_that_arrives_with_the_finish() {
    let signature = "EgMKAQE=";
    let call = json!({"functionCall":{"id":"c1","name":"lookup","args":{}},"thoughtSignature":signature});
    let mut last = finish();
    last["candidates"][0]["content"]["parts"] = json!([{"text":"a"}]);
    let chunks = [chunk(json!([call])), last];
    let got = upstream(Client::Responses, BodyMode::Streaming, &chunks, false)
        .steps
        .concat();
    let output = output_items(&got, BodyMode::Streaming);
    assert_eq!(item_types(&output), "reasoning function_call message", "{got}");
    assert_eq!(replayed(&output), [json!(signature), Value::Null]);
}

/// A Gemini client's part lists a signed call before its signature, although the signature
/// record travels ahead of the call.
#[test]
fn a_gemini_client_gets_a_calls_signature_after_the_call() {
    let part = json!({"functionCall":{"id":"c1","name":"lookup","args":{}},"thoughtSignature":"c2ln"});
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let mut answer = finish();
        answer["candidates"][0]["content"]["parts"] = json!([part]);
        let got = upstream(Client::Gemini, mode, &[answer], false).steps.concat();
        let call = got.find(r#""functionCall""#).unwrap();
        assert!(call < got.find(r#""thoughtSignature""#).unwrap(), "{got}");
    }
}

/// An Interactions source's calls and thoughts leave no message item behind either.
#[test]
fn an_interactions_call_and_thought_leave_no_message_item() {
    let chunks: Vec<Vec<u8>> = [
        json!({"event_type":"step.start","index":0,"step":{"type":"thought"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"plan"}}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"step.start","index":1,"step":{"type":"function_call","id":"c1","name":"lookup"}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{}"}}),
        json!({"event_type":"step.stop","index":1}),
        json!({"event_type":"interaction.completed","interaction":{"id":"int_1","status":"completed",
            "usage":{"total_input_tokens":3,"total_output_tokens":2,"total_tokens":5}}}),
    ]
    .iter()
    .map(|event| format!("data: {event}\n\n").into_bytes())
    .collect();
    let ingress = |m: &mut Mapped| {
        codec::interactions::response::Ingress::new(
            &mut m.writer,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            1024 * 1024,
        )
        .unwrap()
    };
    let got = run(Client::Responses, BodyMode::Streaming, ingress, &chunks, false)
        .steps
        .concat();
    let output = output_items(&got, BodyMode::Streaming);
    assert_eq!(item_types(&output), "reasoning function_call", "{got}");
}
