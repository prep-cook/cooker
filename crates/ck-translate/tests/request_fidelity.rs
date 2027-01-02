//! Review findings: a translated request keeps every constraint the client set, or
//! is refused as Unsupported. Inputs are the reviewer's.
#[allow(dead_code)]
#[path = "overreach/harness.rs"]
mod harness;
#[allow(dead_code)]
#[path = "semantic/mod.rs"]
mod semantic;

use ck_provider::codec;
use ck_translate::{anthropic, gemini, responses};
use harness::*;
use serde_json::{Value, json};

/// Anthropic structured outputs refuse numeric, string and array bounds and an
/// `additionalProperties` other than false; such a Gemini schema is refused, never stripped.
#[test]
fn anthropic_refuses_schema_keywords_structured_outputs_lack() {
    let input = |schema: Value| gm_json(json!({"responseMimeType":"application/json","responseJsonSchema":schema}));
    let base =
        json!({"type":"object","properties":{"n":{"type":"integer"}},"required":["n"],"additionalProperties":false});
    let out = translate(P::Gemini, P::Anthropic, &input(base.clone())).unwrap();
    assert_eq!(out["output_config"]["format"]["schema"], base);
    for (path, value) in [
        ("/properties/n/minimum", json!(10)),
        ("/properties/n/maximum", json!(10)),
        ("/properties/n/multipleOf", json!(2)),
        ("/properties/s", json!({"type":"string","maxLength":3})),
        ("/properties/s", json!({"type":"string","format":"regex"})),
        ("/properties/a", json!({"type":"array","minItems":2})),
        (
            "/properties/a",
            json!({"type":"array","items":{"type":"integer","exclusiveMinimum":0}}),
        ),
        ("/properties/e", json!({"enum":[{"a":1}]})),
        ("/properties/r", json!({"$ref":"https://example.com/s.json"})),
        ("/additionalProperties", json!(true)),
    ] {
        let mut schema = base.clone();
        let (parent, key) = path.rsplit_once('/').unwrap();
        schema.pointer_mut(if parent.is_empty() { "" } else { parent }).unwrap()[key] = value;
        unsupported(translate(P::Gemini, P::Anthropic, &input(schema)));
    }
    // A Gemini `Schema` is checked the same way after conversion.
    let gemini = json!({"responseMimeType":"application/json","responseSchema":{"type":"OBJECT","properties":{"n":{"type":"INTEGER","minimum":10}}}});
    unsupported(translate(P::Gemini, P::Anthropic, &gm_json(gemini)));
    let gemini = json!({"responseMimeType":"application/json","responseSchema":{"type":"ARRAY","minItems":"1","items":{"type":"STRING","format":"date-time"}}});
    assert!(translate(P::Gemini, P::Anthropic, &gm_json(gemini)).is_ok());
}

/// A plain-text document in a tool result goes on as text, a base64 PDF as a data URL file, and
/// a title as text before either.
#[test]
fn responses_tool_result_documents_keep_their_text() {
    let input = |document: Value| {
        json!({"model":"m","max_tokens":100,"messages":[
            {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"f","input":{}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":[document]}]}]})
    };
    let text =
        json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello"},"title":"report"});
    let out = translate(P::Anthropic, P::Responses, &input(text)).unwrap();
    assert_eq!(
        items(&out, "function_call_output")[0]["output"],
        json!([{"type":"input_text","text":"report"},{"type":"input_text","text":"hello"}])
    );
    let text = json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello"}});
    let out = translate(P::Anthropic, P::Responses, &input(text)).unwrap();
    assert_eq!(
        items(&out, "function_call_output")[0]["output"],
        json!([{"type":"input_text","text":"hello"}])
    );
    let pdf =
        json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0xLjQK"}});
    let out = translate(P::Anthropic, P::Responses, &input(pdf.clone())).unwrap();
    assert_eq!(
        items(&out, "function_call_output")[0]["output"],
        json!([{"type":"input_file","file_data":"data:application/pdf;base64,JVBERi0xLjQK","filename":"document"}])
    );
    let mut titled = pdf;
    titled["title"] = json!("report");
    let out = translate(P::Anthropic, P::Responses, &input(titled)).unwrap();
    assert_eq!(
        items(&out, "function_call_output")[0]["output"],
        json!([
            {"type":"input_text","text":"report"},
            {"type":"input_file","file_data":"data:application/pdf;base64,JVBERi0xLjQK","filename":"document"}
        ])
    );
}

/// OpenAI and xAI refuse file data without a name, and a client's own name stays.
#[test]
fn responses_file_data_always_has_a_name() {
    let pdf = "JVBERi0xLjQK";
    let url = format!("data:application/pdf;base64,{pdf}");
    let messages = json!({"model":"m","max_tokens":100,"messages":[{"role":"user","content":[
        {"type":"document","source":{"type":"base64","media_type":"application/pdf","data":pdf}}]}]});
    let gemini =
        json!({"contents":[{"role":"user","parts":[{"inlineData":{"mimeType":"application/pdf","data":pdf}}]}]});
    let chat = |file: Value| json!({"model":"m","messages":[{"role":"user","content":[{"type":"file","file":file}]}]});
    for (from, input, name) in [
        (P::Anthropic, messages, "document"),
        (P::Gemini, gemini, "document"),
        (P::Chat, chat(json!({"file_data":url})), "document"),
        (P::Chat, chat(json!({"file_data":url,"filename":"a.pdf"})), "a.pdf"),
    ] {
        let out = translate(from, P::Responses, &input).unwrap();
        assert_eq!(
            out["input"][0]["content"],
            json!([{"type":"input_file","file_data":url,"filename":name}])
        );
    }
    let linked = json!({"model":"m","max_tokens":100,"messages":[{"role":"user","content":[
        {"type":"document","source":{"type":"url","url":"https://example.com/a.pdf"}}]}]});
    let out = translate(P::Anthropic, P::Responses, &linked).unwrap();
    assert_eq!(
        out["input"][0]["content"],
        json!([{"type":"input_file","file_url":"https://example.com/a.pdf"}])
    );
}

fn gm_tools(function: Value) -> Value {
    json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}],"tools":[{"functionDeclarations":[function]}]})
}

/// A Gemini declaration's result schema is the Responses tool's `output_schema`; Chat and
/// Anthropic tools have no such member, so they refuse it.
#[test]
fn gemini_result_schema_maps_to_responses_output_schema() {
    let out = translate(
        P::Gemini,
        P::Responses,
        &gm_tools(json!({"name":"f","parameters":{"type":"OBJECT"},"response":{"type":"STRING"}})),
    )
    .unwrap();
    assert_eq!(
        out["tools"],
        json!([{"type":"function","name":"f","parameters":{"type":"object"},"output_schema":{"type":"string"}}])
    );
    let raw = json!({"type":"object","properties":{"t":{"type":"number"}}});
    let out = translate(
        P::Gemini,
        P::Responses,
        &gm_tools(json!({"name":"f","responseJsonSchema":raw})),
    )
    .unwrap();
    assert_eq!(out["tools"][0]["output_schema"], raw);
    let both = json!({"name":"f","response":{"type":"STRING"},"responseJsonSchema":raw});
    unsupported(translate(P::Gemini, P::Responses, &gm_tools(both)));
    for function in [
        json!({"name":"f","response":{"type":"STRING"}}),
        json!({"name":"f","responseJsonSchema":raw}),
    ] {
        for to in [P::Chat, P::Anthropic] {
            unsupported(translate(P::Gemini, to, &gm_tools(function.clone())));
        }
    }
}

/// `propertyOrdering` orders the written `properties` at every depth; one that does not list
/// exactly the object's properties is refused.
#[test]
fn property_ordering_orders_properties_or_is_refused() {
    let schema = json!({"type":"OBJECT","properties":{"a":{"type":"STRING"},"b":{"type":"OBJECT","properties":{"x":{"type":"STRING"},"y":{"type":"STRING"}},"propertyOrdering":["y","x"]}},"propertyOrdering":["b","a"]});
    let config = json!({"responseMimeType":"application/json","responseSchema":schema});
    let written = |out: &Value, pointer: &str| out.pointer(pointer).unwrap().to_string();
    let want = r#"{"type":"object","properties":{"b":{"type":"object","properties":{"y":{"type":"string"},"x":{"type":"string"}}},"a":{"type":"string"}}}"#;
    let out = translate(P::Gemini, P::Chat, &gm_json(config.clone())).unwrap();
    assert_eq!(written(&out, "/response_format/json_schema/schema"), want);
    let out = translate(P::Gemini, P::Anthropic, &gm_json(config.clone())).unwrap();
    assert_eq!(written(&out, "/output_config/format/schema"), want);
    let out = translate(P::Gemini, P::Responses, &gm_json(config)).unwrap();
    assert_eq!(written(&out, "/text/format/schema"), want);
    for ordering in [json!(["a"]), json!(["a", "c"]), json!(["a", "a"]), json!("a")] {
        let schema = json!({"type":"OBJECT","properties":{"a":{"type":"STRING"},"b":{"type":"STRING"}},"propertyOrdering":ordering});
        let config = json!({"responseMimeType":"application/json","responseSchema":schema});
        for to in [P::Chat, P::Anthropic, P::Responses] {
            unsupported(translate(P::Gemini, to, &gm_json(config.clone())));
        }
    }
    // An ordering that is not a list is refused even beside no properties.
    let schema = json!({"type":"OBJECT","properties":{},"propertyOrdering":""});
    let config = json!({"responseMimeType":"application/json","responseSchema":schema});
    unsupported(translate(P::Gemini, P::Chat, &gm_json(config)));
}

/// Structured outputs refuse `allOf` with `$ref` even without recursion; `minItems` is judged on
/// its converted count, so a Gemini `"01"` is 1.
#[test]
fn anthropic_judges_all_of_refs_and_converted_counts() {
    let schema = json!({"type":"object","properties":{"n":{"allOf":[{"$ref":"#/$defs/N"}]}},"additionalProperties":false,"$defs":{"N":{"type":"integer"}}});
    let config = json!({"responseMimeType":"application/json","responseJsonSchema":schema});
    unsupported(translate(P::Gemini, P::Anthropic, &gm_json(config)));
    let schema = json!({"type":"object","properties":{"n":{"$ref":"#/$defs/N","allOf":[{"type":"integer"}]}},"additionalProperties":false,"$defs":{"N":{"type":"integer"}}});
    let config = json!({"responseMimeType":"application/json","responseJsonSchema":schema});
    unsupported(translate(P::Gemini, P::Anthropic, &gm_json(config)));
    let schema = json!({"type":"object","properties":{"n":{"$ref":"#/$defs/N"}},"additionalProperties":false,"$defs":{"N":{"type":"integer"}}});
    let config = json!({"responseMimeType":"application/json","responseJsonSchema":schema});
    assert!(translate(P::Gemini, P::Anthropic, &gm_json(config)).is_ok());
    for (count, ok) in [("01", true), ("1", true), ("02", false)] {
        let schema = json!({"type":"ARRAY","items":{"type":"STRING"},"minItems":count});
        let config = json!({"responseMimeType":"application/json","responseSchema":schema});
        let out = translate(P::Gemini, P::Anthropic, &gm_json(config));
        assert_eq!(out.is_ok(), ok, "{count}: {out:?}");
    }
}

/// A large `propertyOrdering` is matched through an index: thousands of properties translate
/// well inside a budget the quadratic matching it replaced overran (about 27 s in a debug build).
#[test]
fn property_ordering_scales_linearly() {
    let names: Vec<String> = (0..2048).map(|i| format!("p{i:04}")).collect();
    let properties: serde_json::Map<String, Value> =
        names.iter().map(|n| (n.clone(), json!({"type":"STRING"}))).collect();
    let ordering: Vec<&String> = names.iter().rev().collect();
    let schema = json!({"type":"OBJECT","properties":properties,"propertyOrdering":ordering});
    let input = gm_json(json!({"responseMimeType":"application/json","responseSchema":schema}));
    let raw = serde_json::to_vec(&input).unwrap();
    let started = std::time::Instant::now();
    let out = once(P::Gemini, P::Responses, &mut std::iter::once(raw.as_slice())).unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    let written: Vec<&String> = out["text"]["format"]["schema"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .collect();
    assert_eq!(written, ordering);
}

/// A Responses client sends parallel calls as one item each; Gemini receives them as one model
/// turn and their outputs, in the order of their calls, as one user turn.
fn rs_parallel(calls: &[(&str, &str)], outputs: &[&str]) -> Value {
    let mut input = vec![json!({"type":"message","role":"user","content":"go"})];
    for (id, name) in calls {
        input.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":"{}"}));
    }
    for id in outputs {
        input.push(json!({"type":"function_call_output","call_id":id,"output":format!("out {id}")}));
    }
    let tools: Vec<Value> = calls
        .iter()
        .map(|(_, name)| json!({"type":"function","name":name,"parameters":{"type":"object"}}))
        .collect();
    json!({"model":"gemini-x","input":input,"tools":tools})
}
fn gm_parallel(calls: &[(&str, &str)]) -> Value {
    let results: Vec<Value> = calls
        .iter()
        .map(|(id, name)| json!({"functionResponse":{"name":name,"id":id,"response":{"result":format!("out {id}")}}}))
        .collect();
    let mut calls: Vec<Value> = calls
        .iter()
        .map(|(id, name)| json!({"functionCall":{"name":name,"id":id,"args":{}}}))
        .collect();
    calls[0]["thoughtSignature"] = "skip_thought_signature_validator".into();
    json!([{"role":"user","parts":[{"text":"go"}]},{"role":"model","parts":calls},{"role":"user","parts":results}])
}

#[test]
fn native_messages_keep_the_system_turn_between_call_and_result() {
    let input = json!({"model":"m","max_tokens":4096,"messages":[
        {"role":"user","content":"q"},
        {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"read","input":{}}]},
        {"role":"system","content":[{"type":"text","text":"check"}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"a","content":"done"}]}
    ]});
    let out = translate(P::Anthropic, P::Anthropic, &input).unwrap();
    assert_eq!(out["messages"], input["messages"]);
}

#[test]
fn responses_result_precedes_the_reminder_across_omitted_reasoning() {
    let input = json!({"model":"m","input":[
        {"role":"user","content":"q"},
        {"type":"function_call","call_id":"a","name":"read","arguments":"{}"},
        {"role":"developer","content":"check"},
        {"type":"reasoning","summary":[{"type":"summary_text","text":"thinking"}]},
        {"type":"function_call_output","call_id":"a","output":"done"}
    ]});
    let out = translate(P::Responses, P::Anthropic, &input).unwrap();
    assert_eq!(
        out["messages"],
        json!([
            {"role":"user","content":"q"},
            {"role":"assistant","content":[{"type":"tool_use","id":"a","name":"read","input":{}}]},
            {"role":"user","content":[
                {"type":"tool_result","tool_use_id":"a","content":"done"},
                {"type":"text","text":"check"}
            ]}
        ])
    );
}

#[test]
fn responses_parallel_calls_reach_gemini_as_one_turn() {
    for (calls, outputs) in [
        (&[("a", "f"), ("b", "g")][..], &["a", "b"][..]),
        (&[("a", "f"), ("b", "g")], &["b", "a"]),
        (&[("a", "f"), ("b", "g"), ("c", "h")], &["a", "b", "c"]),
        (&[("a", "f"), ("b", "g"), ("c", "h")], &["c", "a", "b"]),
    ] {
        let out = translate(P::Responses, P::Gemini, &rs_parallel(calls, outputs)).unwrap();
        assert_eq!(out["contents"], gm_parallel(calls), "{calls:?} {outputs:?}");
    }
}

/// Gemini before 3 pairs responses with calls by position, so outputs in completion order are
/// written in call order; with one function name the city's result stays with its call.
#[test]
fn responses_outputs_reach_gemini_in_call_order() {
    let input = json!({"model":"gemini-x","input":[
        {"type":"function_call","call_id":"a","name":"weather","arguments":"{\"city\":\"Paris\"}"},
        {"type":"function_call","call_id":"b","name":"weather","arguments":"{\"city\":\"London\"}"},
        {"type":"function_call_output","call_id":"b","output":"London: rain"},
        {"type":"function_call_output","call_id":"a","output":"Paris: sun"}]});
    let out = translate(P::Responses, P::Gemini, &input).unwrap();
    assert_eq!(
        out["contents"],
        json!([
            {"role":"model","parts":[
                {"functionCall":{"name":"weather","id":"a","args":{"city":"Paris"}},
                 "thoughtSignature":"skip_thought_signature_validator"},
                {"functionCall":{"name":"weather","id":"b","args":{"city":"London"}}}]},
            {"role":"user","parts":[
                {"functionResponse":{"name":"weather","id":"a","response":{"result":"Paris: sun"}}},
                {"functionResponse":{"name":"weather","id":"b","response":{"result":"London: rain"}}}]}])
    );
}

/// An Anthropic user message's results reach Gemini in call order; its other parts keep their
/// place before or after the results. Results split by another part are refused.
#[test]
fn anthropic_results_reach_gemini_in_call_order() {
    let result = |id: &str, text: &str| json!({"type":"tool_result","tool_use_id":id,"content":text});
    let text = |text: &str| json!({"type":"text","text":text});
    let input = |content: Value| {
        json!({"model":"gemini-x","max_tokens":100,"messages":[
            {"role":"user","content":"weather?"},
            {"role":"assistant","content":[
                {"type":"tool_use","id":"a","name":"weather","input":{"city":"Paris"}},
                {"type":"tool_use","id":"b","name":"weather","input":{"city":"London"}}]},
            {"role":"user","content":content}]})
    };
    let response =
        |id: &str, text: &str| json!({"functionResponse":{"name":"weather","id":id,"response":{"result":text}}});
    let (paris, london) = (response("a", "Paris: sun"), response("b", "London: rain"));
    let reversed = [result("b", "London: rain"), result("a", "Paris: sun")];
    for (content, parts) in [
        (json!(reversed), json!([paris, london])),
        (
            json!([reversed[0], reversed[1], text("compare")]),
            json!([paris, london, {"text":"compare"}]),
        ),
        (
            json!([text("here"), reversed[0], reversed[1]]),
            json!([{"text":"here"}, paris, london]),
        ),
    ] {
        let out = translate(P::Anthropic, P::Gemini, &input(content)).unwrap();
        assert_eq!(
            out["contents"][1]["parts"][1]["functionCall"]["args"],
            json!({"city":"London"}),
            "{out}"
        );
        assert_eq!(out["contents"][2], json!({"role":"user","parts":parts}), "{out}");
    }
    let split = json!([reversed[0], text("then"), reversed[1]]);
    unsupported(translate(P::Anthropic, P::Gemini, &input(split)));
}

/// An output whose id two calls of the turn share has no single call to pair with.
#[test]
fn responses_output_for_a_shared_call_id_stays_unsupported_at_gemini() {
    unsupported(translate(
        P::Responses,
        P::Gemini,
        &rs_parallel(&[("a", "f"), ("a", "g")], &["a"]),
    ));
}

/// An output answering a call of an earlier model turn has no Gemini form.
#[test]
fn responses_output_for_an_earlier_turn_stays_unsupported_at_gemini() {
    let mut input = rs_parallel(&[("a", "f"), ("b", "g")], &["a"]);
    let items = input["input"].as_array_mut().unwrap();
    items.push(json!({"type":"function_call","call_id":"c","name":"h","arguments":"{}"}));
    items.push(json!({"type":"function_call_output","call_id":"b","output":"late"}));
    unsupported(translate(P::Responses, P::Gemini, &input));
}

/// Only assistant messages with calls join a model turn: a Chat user message's calls and the
/// calls after an assistant message without any keep their own turn.
#[test]
fn only_assistant_calls_join_a_gemini_turn() {
    let call = |id: &str| json!([{"type":"function","id":id,"function":{"name":"f","arguments":"{}"}}]);
    for (head, next) in [
        (
            json!({"role":"assistant","content":null,"tool_calls":call("a")}),
            json!({"role":"user","content":"and","tool_calls":call("b")}),
        ),
        (
            json!({"role":"assistant","content":[],"tool_calls":[]}),
            json!({"role":"assistant","content":null,"tool_calls":call("b")}),
        ),
    ] {
        let chat = json!({"model":"gemini-x","messages":[{"role":"user","content":"go"}, head, next]});
        let out = translate(P::Chat, P::Gemini, &chat).unwrap();
        assert_eq!(out["contents"].as_array().unwrap().len(), 3, "{out}");
    }
}

/// Same-protocol output keeps the client's turns and items as sent.
#[test]
fn parallel_calls_keep_their_shape_within_one_protocol() {
    let rs = rs_parallel(&[("a", "f"), ("b", "g")], &["b", "a"]);
    let out = translate(P::Responses, P::Responses, &rs).unwrap();
    assert_eq!(out["input"], rs["input"]);
    let contents = json!([
        {"role":"user","parts":[{"text":"go"}]},
        {"role":"model","parts":[{"functionCall":{"name":"f","id":"a","args":{}}}]},
        {"role":"model","parts":[{"functionCall":{"name":"g","id":"b","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","id":"a","response":{"result":"1"}}}]}]);
    let out = translate(P::Gemini, P::Gemini, &json!({"contents":contents})).unwrap();
    assert_eq!(out["contents"], contents);
}

fn document_turns(parts: Value) -> Value {
    json!({"model":"gemini-3-pro","max_tokens":100,"messages":[
        {"role":"user","content":parts},
        {"role":"assistant","content":[{"type":"tool_use","id":"c","name":"read","input":{}}]},
        {"role":"user","content":[{"type":"tool_result","tool_use_id":"c","content":parts}]}
    ]})
}

#[test]
fn messages_text_documents_are_not_chat_files() {
    let input = document_turns(
        json!([{"type":"document","title":"T","context":"C","citations":{"enabled":true},
        "source":{"type":"text","media_type":"text/plain","data":"hello"}}]),
    );
    let chat = translate(P::Anthropic, P::Chat, &input).unwrap();
    let texts = json!([{"type":"text","text":"T"},{"type":"text","text":"C"},{"type":"text","text":"hello"}]);
    assert_eq!(chat["messages"][0]["content"], texts);
    assert_eq!(
        chat["messages"][2],
        json!({"role":"tool","tool_call_id":"c","content":texts})
    );
    let native = translate(P::Anthropic, P::Anthropic, &input).unwrap();
    assert_eq!(native["messages"], input["messages"]);
    let gemini = translate(P::Anthropic, P::Gemini, &input).unwrap();
    let data = json!([{"inlineData":{"data":"aGVsbG8=","mimeType":"text/plain"}}]);
    assert_eq!(gemini["contents"][0]["parts"], data);
    assert_eq!(gemini["contents"][2]["parts"][0]["functionResponse"]["parts"], data);
}

#[test]
fn chat_files_and_pdf_documents_stay_files() {
    let file = json!({"type":"file","file":{"file_data":"data:text/plain;base64,aGVsbG8=","filename":"a.txt"}});
    let input = json!({"model":"m","messages":[{"role":"user","content":[file]}]});
    let chat = translate(P::Chat, P::Chat, &input).unwrap();
    assert_eq!(chat["messages"], input["messages"]);
    let pdf =
        json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"JVBERi0xLjQK"}});
    let mut input = document_turns(json!([pdf]));
    unsupported(translate(P::Anthropic, P::Chat, &input));
    input["messages"].as_array_mut().unwrap().truncate(1);
    let chat = translate(P::Anthropic, P::Chat, &input).unwrap();
    assert_eq!(
        chat["messages"][0]["content"][0],
        json!({"type":"file","file":{"file_data":"data:application/pdf;base64,JVBERi0xLjQK"}})
    );
}

#[test]
fn content_documents_expand_in_place_in_messages_and_tool_results() {
    let input = document_turns(json!([
        {"type":"text","text":"before"},
        {"type":"document","title":"T","context":"C","citations":{"enabled":true},"cache_control":{"type":"ephemeral"},
            "source":{"type":"content","content":[
                {"type":"text","text":"A","cache_control":{"type":"ephemeral"}},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAEC"}},
                {"type":"text","text":"B"}]}},
        {"type":"document","source":{"type":"content","content":"string"}},
        {"type":"text","text":"after"}
    ]));
    let native = translate(P::Anthropic, P::Anthropic, &input).unwrap();
    assert_eq!(native["messages"], input["messages"]);
    let expected = |kind: &str, image: Value| {
        json!([{"type":kind,"text":"before"},{"type":kind,"text":"T"},{"type":kind,"text":"C"},
            {"type":kind,"text":"A"},image,{"type":kind,"text":"B"},{"type":kind,"text":"string"},{"type":kind,"text":"after"}])
    };
    let url = "data:image/png;base64,AAEC";
    let chat = translate(P::Anthropic, P::Chat, &input).unwrap();
    let parts = expected("text", json!({"type":"image_url","image_url":{"url":url}}));
    assert_eq!(chat["messages"][0]["content"], parts);
    assert_eq!(chat["messages"][2]["content"], parts);
    let responses = translate(P::Anthropic, P::Responses, &input).unwrap();
    let parts = expected("input_text", json!({"type":"input_image","image_url":url}));
    assert_eq!(responses["input"][0]["content"], parts);
    assert_eq!(items(&responses, "function_call_output")[0]["output"], parts);
    let gemini = translate(P::Anthropic, P::Gemini, &input).unwrap();
    let image = json!({"inlineData":{"data":"AAEC","mimeType":"image/png"}});
    assert_eq!(
        gemini["contents"][0]["parts"],
        json!([{"text":"before"},{"text":"T"},{"text":"C"},{"text":"A"},image,{"text":"B"},{"text":"string"},{"text":"after"}])
    );
    let result = &gemini["contents"][2]["parts"][0]["functionResponse"];
    assert_eq!(result["response"]["result"], "beforeTCABstringafter");
    assert_eq!(result["parts"], json!([image]));
}

#[test]
fn string_documents_are_one_text_part_even_in_tool_results() {
    let input = document_turns(json!([{"type":"document","source":{"type":"content","content":"one"}}]));
    let chat = translate(P::Anthropic, P::Chat, &input).unwrap();
    assert_eq!(chat["messages"][2]["content"], json!([{"type":"text","text":"one"}]));
    let responses = translate(P::Anthropic, P::Responses, &input).unwrap();
    assert_eq!(
        items(&responses, "function_call_output")[0]["output"],
        json!([{"type":"input_text","text":"one"}])
    );
}

#[test]
fn documents_refuse_unsupported_nested_blocks() {
    let doc = json!({"type":"document","source":{"type":"content","content":[{"type":"text","text":"ok"},{"type":"thinking","thinking":"no"}]}});
    let mut input = document_turns(json!([doc]));
    for to in [P::Anthropic, P::Chat, P::Responses, P::Gemini] {
        unsupported(translate(P::Anthropic, to, &input));
    }
    input["messages"][0]["content"] = json!("question");
    unsupported(translate(P::Anthropic, P::Anthropic, &input));
}

#[test]
fn native_documents_keep_call_and_signed_block_positions() {
    let input = json!({"model":"m","max_tokens":100,"messages":[{"role":"assistant","content":[
        {"type":"document","title":"two parts","source":{"type":"content","content":"body"}},
        {"type":"tool_use","id":"a","name":"f","input":{}},
        {"type":"thinking","thinking":"reason","signature":"sig"},
        {"type":"text","text":"after"}
    ]}]});
    let out = translate(P::Anthropic, P::Anthropic, &input).unwrap();
    assert_eq!(out["messages"], input["messages"]);
}

#[test]
fn nested_document_images_without_a_destination_form_are_refused() {
    let image = json!({"type":"image","source":{"type":"file","file_id":"f"}});
    let mut input = document_turns(json!([{"type":"document","source":{"type":"content","content":[image]}}]));
    input["messages"][0]["content"] = json!("question");
    let native = translate(P::Anthropic, P::Anthropic, &input).unwrap();
    assert_eq!(native["messages"], input["messages"]);
    unsupported(translate(P::Anthropic, P::Chat, &input));
    unsupported(translate(P::Anthropic, P::Gemini, &input));
}
