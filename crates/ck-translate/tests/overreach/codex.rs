//! A second turn as Codex CLI replays it: null members, and messages between a call and its output.
use super::*;

const ALL: [P; 4] = [P::Chat, P::Anthropic, P::Responses, P::Gemini];

fn request(items: Value) -> Value {
    json!({"model":"m","input":items})
}
fn user() -> Value {
    json!({"role":"user","content":"hi"})
}
fn call(id: &str) -> Value {
    json!({"type":"function_call","call_id":id,"name":"f","arguments":"{}"})
}
fn output(id: &str) -> Value {
    json!({"type":"function_call_output","call_id":id,"output":"ok"})
}
fn message(text: &str) -> Value {
    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}
fn gm_call(id: &str) -> Value {
    json!({"functionCall":{"name":"f","id":id,"args":{}},"thoughtSignature":"skip_thought_signature_validator"})
}
/// A call behind its turn's first one, which takes no marker.
fn gm_later_call(id: &str) -> Value {
    json!({"functionCall":{"name":"f","id":id,"args":{}}})
}
fn gm_result(id: &str) -> Value {
    json!({"functionResponse":{"name":"f","id":id,"response":{"result":"ok"}}})
}
/// The Gemini body of a user's `hi`, one model turn of `model` parts and one turn of `results`.
fn gm_body(model: Value, results: Value) -> Value {
    json!({"contents":[
        {"role":"user","parts":[{"text":"hi"}]},
        {"role":"model","parts":model},
        {"role":"user","parts":results}]})
}

/// A null `encrypted_content` means that the reasoning has none.
#[test]
fn null_encrypted_reasoning_is_absent() {
    let reasoning = json!({"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"x"}],"encrypted_content":null});
    let input = request(json!([user(), reasoning, call("c"), output("c")]));
    let body = |to| translate(P::Responses, to, &input).unwrap();
    assert_eq!(
        body(P::Chat),
        json!({"model":"m","stream":false,"messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","reasoning_content":"x","tool_calls":[
                {"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c","content":"ok"}]})
    );
    assert_eq!(
        body(P::Anthropic),
        json!({"model":"m","stream":false,"max_tokens":4096,"messages":[
            {"role":"user","content":"hi"},
            {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"f","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"ok"}]}]})
    );
    assert_eq!(
        body(P::Responses),
        json!({"model":"m","stream":false,"input":[
            {"role":"user","content":"hi"},
            {"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"x"}]},
            call("c"),
            output("c")]})
    );
    assert_eq!(body(P::Gemini), gm_body(json!([gm_call("c")]), json!([gm_result("c")])));
}

/// An empty message adds no part, also when a Chat client writes an empty list of calls.
#[test]
fn an_empty_chat_message_after_a_call_adds_no_part() {
    let input = json!({"model":"m","messages":[
        user(),
        {"role":"assistant","content":null,"tool_calls":[
            {"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},
        {"role":"assistant","content":"","tool_calls":[]},
        {"role":"tool","tool_call_id":"c","content":"ok"}]});
    assert_eq!(
        translate(P::Chat, P::Gemini, &input).unwrap(),
        gm_body(json!([gm_call("c")]), json!([gm_result("c")]))
    );
}

/// Null means absent for a compaction item and for the name of an output too; a value of another
/// type is refused.
#[test]
fn a_null_member_is_absent_and_another_type_is_refused() {
    for kind in ["reasoning", "compaction"] {
        let input = |encrypted: Option<Value>| {
            let mut item = json!({"type":kind,"id":"i"});
            if let Some(encrypted) = encrypted {
                item["encrypted_content"] = encrypted;
            }
            request(json!([user(), item, user()]))
        };
        for to in ALL {
            assert_eq!(
                translate(P::Responses, to, &input(Some(Value::Null))).unwrap(),
                translate(P::Responses, to, &input(None)).unwrap(),
                "{kind} to {to:?}"
            );
            for wrong in [json!(1), json!(true), json!({}), json!([])] {
                let refused = translate(P::Responses, to, &input(Some(wrong)));
                assert!(matches!(refused, Err(Error::Schema)), "{kind} to {to:?}: {refused:?}");
            }
        }
    }
    let mut named = output("c");
    named["name"] = Value::Null;
    for to in ALL {
        assert_eq!(
            translate(P::Responses, to, &request(json!([user(), call("c"), named]))).unwrap(),
            translate(P::Responses, to, &request(json!([user(), call("c"), output("c")]))).unwrap(),
            "{to:?}"
        );
    }
}

/// An assistant message between a call and its output belongs to the turn of the call.
#[test]
fn a_message_between_a_call_and_its_output_reaches_every_destination() {
    for text in ["", "between"] {
        let input = request(json!([user(), call("c"), message(text), output("c")]));
        let body = |to| translate(P::Responses, to, &input).unwrap();
        assert_eq!(
            body(P::Chat),
            json!({"model":"m","stream":false,"messages":[
                {"role":"user","content":"hi"},
                {"role":"assistant","content":[{"type":"text","text":text}],"tool_calls":[
                    {"id":"c","type":"function","function":{"name":"f","arguments":"{}"}}]},
                {"role":"tool","tool_call_id":"c","content":"ok"}]})
        );
        assert_eq!(
            body(P::Anthropic),
            json!({"model":"m","stream":false,"max_tokens":4096,"messages":[
                {"role":"user","content":"hi"},
                {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"f","input":{}}]},
                {"role":"assistant","content":[{"type":"text","text":text}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":"ok"}]}]})
        );
        assert_eq!(
            body(P::Responses),
            json!({"model":"m","stream":false,"input":[user(), call("c"), message(text), output("c")]})
        );
        let parts = if text.is_empty() {
            json!([gm_call("c")])
        } else {
            json!([gm_call("c"), {"text":text}])
        };
        assert_eq!(body(P::Gemini), gm_body(parts, json!([gm_result("c")])));
    }
}

/// Several calls and messages make one Gemini turn in the order they came, with the results
/// behind it in the order of the calls.
#[test]
fn calls_and_messages_before_the_outputs_are_one_gemini_turn() {
    let results = json!([gm_result("a"), gm_result("b")]);
    for (items, parts) in [
        (
            vec![call("a"), message("between"), call("b")],
            json!([gm_call("a"), {"text":"between"}, gm_later_call("b")]),
        ),
        (
            vec![call("a"), message(""), message(""), call("b"), message("")],
            json!([gm_call("a"), gm_later_call("b")]),
        ),
        (
            vec![call("a"), call("b"), message("one"), message("two")],
            json!([gm_call("a"), gm_later_call("b"), {"text":"one"}, {"text":"two"}]),
        ),
    ] {
        for outputs in [["a", "b"], ["b", "a"]] {
            let mut input = vec![user()];
            input.extend(items.clone());
            input.extend(outputs.map(output));
            let out = translate(P::Responses, P::Gemini, &request(json!(input))).unwrap();
            assert_eq!(out, gm_body(parts.clone(), results.clone()), "{input:?}");
        }
    }
}

/// A message behind the outputs starts a turn of its own, and a Gemini client's own turns stay
/// apart.
#[test]
fn other_model_turns_stay_as_they_are() {
    let input = request(json!([
        user(),
        call("a"),
        output("a"),
        message("done"),
        call("b"),
        output("b")
    ]));
    assert_eq!(
        translate(P::Responses, P::Gemini, &input).unwrap(),
        json!({"contents":[
            {"role":"user","parts":[{"text":"hi"}]},
            {"role":"model","parts":[gm_call("a")]},
            {"role":"user","parts":[gm_result("a")]},
            {"role":"model","parts":[{"text":"done"}]},
            {"role":"model","parts":[gm_call("b")]},
            {"role":"user","parts":[gm_result("b")]}]})
    );
    let native = json!({"contents":[
        {"role":"user","parts":[{"text":"hi"}]},
        {"role":"model","parts":[{"functionCall":{"name":"f","id":"c","args":{}}}]},
        {"role":"model","parts":[{"text":""}]},
        {"role":"user","parts":[{"text":"go on"}]}]});
    assert_eq!(translate(P::Gemini, P::Gemini, &native).unwrap(), native);
}
