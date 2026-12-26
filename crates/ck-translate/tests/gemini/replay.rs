//! What Gemini gets back when a Responses client replays an answer: every signature, byte for
//! byte, on the part it came with.

use super::blocks::{Client, chunk, finish, output_items, upstream};
use super::clients::codex;
use ck_provider::codec::BodyMode;
use serde_json::{Value, json};

// Protobuf field 2 holding field 1, whose bytes start with 1: the form of a Gemini thought signature.
const A: &str = "EgMKAQE=";
const B: &str = "EgQKAgEC";
const C: &str = "EgQKAgED";
const MARKER: &str = "skip_thought_signature_validator";

fn call(id: &str) -> Value {
    json!({"functionCall":{"id":id,"name":"lookup","args":{}}})
}
fn signed(mut part: Value, signature: &str) -> Value {
    part["thoughtSignature"] = signature.into();
    part
}
fn thought() -> Value {
    json!({"text":"plan","thought":true})
}

/// The output items a Responses client gets for an answer of `parts`; a stream sends each part
/// in a chunk of its own.
fn answered(parts: &[Value], mode: BodyMode) -> Vec<Value> {
    let chunks: Vec<Value> = match mode {
        BodyMode::Buffered => {
            let mut answer = finish();
            answer["candidates"][0]["content"]["parts"] = json!(parts);
            vec![answer]
        }
        _ => parts
            .iter()
            .map(|part| chunk(json!([part])))
            .chain([finish()])
            .collect(),
    };
    let got = upstream(Client::Responses, mode, &chunks, false).steps.concat();
    output_items(&got, mode)
}

/// The `contents` of the turn after `output`: the client replays it, answers its calls and goes on.
fn second_turn(output: &[Value]) -> Value {
    let user = |text: &str| json!({"type":"message","role":"user","content":[{"type":"input_text","text":text}]});
    let mut input = vec![user("go")];
    input.extend_from_slice(output);
    for item in output.iter().filter(|item| item["type"] == "function_call") {
        input.push(json!({"type":"function_call_output","call_id":item["call_id"],"output":"ok"}));
    }
    input.push(user("next"));
    codex(&json!({"model":"gm-model","input":input})).unwrap()["contents"].clone()
}

/// The `contents` around one model turn of `parts` whose calls are answered.
fn conversation(parts: &[Value]) -> Value {
    let results: Vec<Value> = parts
        .iter()
        .filter_map(|part| part["functionCall"]["id"].as_str())
        .map(|id| json!({"functionResponse":{"name":"lookup","id":id,"response":{"result":"ok"}}}))
        .collect();
    let mut contents = vec![
        json!({"role":"user","parts":[{"text":"go"}]}),
        json!({"role":"model","parts":parts}),
    ];
    if !results.is_empty() {
        contents.push(json!({"role":"user","parts":results}));
    }
    contents.push(json!({"role":"user","parts":[{"text":"next"}]}));
    Value::Array(contents)
}

/// Signed thoughts, signed calls and a signature that trails the last part return as one model
/// turn, each signature on its own part.
#[test]
fn a_replayed_turn_keeps_every_signature_on_its_part() {
    let trailing = || signed(json!({"text":""}), B);
    for parts in [
        vec![signed(thought(), A), json!({"text":"a"})],
        vec![signed(thought(), A), signed(call("c1"), B), signed(call("c2"), C)],
        vec![signed(thought(), A), trailing()],
        vec![signed(call("c1"), A), call("c2"), trailing()],
        vec![signed(call("c1"), A), signed(thought(), B), call("c2")],
    ] {
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            assert_eq!(
                second_turn(&answered(&parts, mode)),
                conversation(&parts),
                "{parts:?} {mode:?}"
            );
        }
    }
}

/// A signed thought signs no call: the first call behind it still takes the marker.
#[test]
fn an_unsigned_call_behind_a_signed_thought_takes_the_marker() {
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let output = answered(&[signed(thought(), A), call("c1"), call("c2")], mode);
        assert_eq!(
            second_turn(&output),
            conversation(&[signed(thought(), A), signed(call("c1"), MARKER), call("c2")])
        );
    }
}

/// A client that drops the signatures, or the text of a signed thought, is still answered, and
/// no signature moves to another part.
#[test]
fn a_client_that_drops_a_member_is_still_answered() {
    let parts = [signed(thought(), A), signed(call("c1"), B)];
    for mode in [BodyMode::Streaming, BodyMode::Buffered] {
        let output = answered(&parts, mode);
        let without = |member: &str| -> Vec<Value> {
            let mut output = output.clone();
            for item in &mut output {
                item.as_object_mut().unwrap().remove(member);
            }
            output
        };
        assert_eq!(
            second_turn(&without("encrypted_content")),
            conversation(&[signed(call("c1"), MARKER)])
        );
        assert_eq!(
            second_turn(&without("content")),
            conversation(&[signed(json!({"text":""}), A), signed(call("c1"), B)])
        );
    }
}

/// A reasoning item may state its text as a summary.
#[test]
fn a_signed_summary_is_a_signed_thought() {
    let output = [
        json!({"type":"reasoning","summary":[{"type":"summary_text","text":"plan"}],"encrypted_content":A}),
        json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"a"}]}),
    ];
    assert_eq!(
        second_turn(&output),
        conversation(&[signed(thought(), A), json!({"text":"a"})])
    );
}

/// The parts of every model turn in `contents`.
fn model_parts(contents: &Value) -> Vec<Value> {
    let turns = contents
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["role"] == "model");
    turns
        .flat_map(|turn| turn["parts"].as_array().unwrap().clone())
        .collect()
}

/// A signature that comes in a part of its own behind text signs neither that text nor an empty
/// message.
#[test]
fn a_signature_behind_text_is_a_part_of_its_own() {
    for trailing in [json!({"thoughtSignature":B}), signed(json!({"text":""}), B)] {
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            let output = answered(&[json!({"text":"a"}), trailing.clone()], mode);
            let types: Vec<&Value> = output.iter().map(|item| &item["type"]).collect();
            assert_eq!(types, ["message", "reasoning"], "{trailing} {mode:?}");
            assert_eq!(
                model_parts(&second_turn(&output)),
                [json!({"text":"a"}), signed(json!({"text":""}), B)],
                "{trailing} {mode:?}"
            );
        }
    }
}

/// A signed thought without text signs no call behind it, be it the first call or a parallel one.
#[test]
fn a_signed_thought_without_text_does_not_sign_the_next_call() {
    let empty = |signature: &str| signed(json!({"text":""}), signature);
    let bare = |signature: &str| json!({"thought":true,"thoughtSignature":signature});
    let blank = |signature: &str| signed(json!({"text":"","thought":true}), signature);
    for (parts, sent) in [
        (vec![bare(A), call("c1")], vec![empty(A), signed(call("c1"), MARKER)]),
        (vec![blank(A), call("c1")], vec![blank(A), signed(call("c1"), MARKER)]),
        (
            vec![signed(call("c1"), A), bare(B), call("c2")],
            vec![signed(call("c1"), A), empty(B), call("c2")],
        ),
    ] {
        for mode in [BodyMode::Streaming, BodyMode::Buffered] {
            assert_eq!(
                second_turn(&answered(&parts, mode)),
                conversation(&sent),
                "{parts:?} {mode:?}"
            );
        }
    }
}

/// A signature that names the call before it signs no other once that call is gone: the call
/// behind it keeps its own.
#[test]
fn a_signature_whose_call_is_gone_is_left_out() {
    let output = [
        json!({"type":"reasoning","summary":[],"encrypted_content":format!("ck.signs-previous-call.v1.{A}")}),
        json!({"type":"reasoning","summary":[],"encrypted_content":format!("ck.signs-next-call.v1.{B}")}),
        json!({"type":"function_call","call_id":"c1","name":"lookup","arguments":"{}"}),
    ];
    assert_eq!(second_turn(&output), conversation(&[signed(call("c1"), B)]));
}
