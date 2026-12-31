//! Regressions salvaged from the unfinished tail branch and found while finishing the codec.
use super::*;
use ck_provider::codec::gemini::response::Framing;

pub(super) fn result_ids(canonical: &[Value], message: usize) -> Vec<Value> {
    let prefix = format!("/messages/{message}/content/");
    canonical
        .iter()
        .filter(|v| {
            v["pointer"]
                .as_str()
                .is_some_and(|p| p.starts_with(&prefix) && p.ends_with("/tool_call_id"))
        })
        .map(|v| v["value"].clone())
        .collect()
}

/// Responses without ids answer their turn's calls in order, per name.
#[test]
fn same_name_function_results_consume_calls_fifo() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"id":"first","name":"f","args":{"n":1}}},{"functionCall":{"id":"other","name":"g","args":{}}},{"functionCall":{"id":"second","name":"f","args":{"n":2}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{"n":1}}},{"functionResponse":{"name":"g","response":{}}},{"functionResponse":{"name":"f","response":{"n":2}}}]},
        {"role":"model","parts":[{"functionCall":{"id":"third","name":"f","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{}}}]}
    ]});
    let (out, canonical) = request(&input, Operation::Generate);
    assert_eq!(out, input);
    assert_eq!(
        result_ids(&canonical, 1),
        [json!("first"), json!("other"), json!("second")]
    );
    assert_eq!(result_ids(&canonical, 3), [json!("third")]);
}

/// A response answers the latest model turn, never an unanswered call of an earlier turn.
#[test]
fn function_results_answer_the_latest_call_turn() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"id":"stale","name":"f","args":{}}}]},
        {"role":"user","parts":[{"text":"never mind"}]},
        {"role":"model","parts":[{"functionCall":{"id":"fresh","name":"f","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{}}}]}
    ]});
    let (out, canonical) = request(&input, Operation::Generate);
    assert_eq!(out, input);
    assert_eq!(result_ids(&canonical, 3), [json!("fresh")]);
}

fn tool_pair_request(input: &Value) -> codec::Result<Vec<u8>> {
    use ck_provider::codec::interactions::request::{Egress, InteractionsCapability};
    let mut mapped = Mapped::new();
    let mut ingress = gemini::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        "gemini-test",
        1 << 20,
    )?;
    ingress.advance(&mut mapped.writer, &serde_json::to_vec(input).unwrap())?;
    let ready = ingress.finish(&mut mapped.writer, &InteractionsCapability)?;
    let output = Egress {
        model: "gemini-test",
        upstream_stream: false,
    }
    .encode(&ready, &mut mapped.writer)?;
    Ok(bytes(&output))
}

#[test]
fn gemini_tool_pair_interactions_keeps_canonical_ids() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"name":"f","args":{}}},{"functionCall":{"id":"A","name":"f","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{}}},{"functionResponse":{"id":"A","name":"f","response":{}}}]}
    ]});
    let wire: Value = serde_json::from_slice(&tool_pair_request(&input).unwrap()).unwrap();
    let steps = wire["input"].as_array().unwrap();
    let id = steps[0]["id"].as_str().expect("the generated call ID is on the wire");
    assert!(!id.is_empty());
    assert_eq!(
        wire["input"],
        json!([
            {"type":"function_call","name":"f","arguments":{},"id":id},
            {"type":"function_call","name":"f","arguments":{},"id":"A"},
            {"type":"function_result","call_id":id,"name":"f","result":{}},
            {"type":"function_result","call_id":"A","name":"f","result":{}}
        ])
    );
}

#[test]
fn gemini_tool_pair_complete_ids_change_only_the_call_member() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"id":"A","name":"f","args":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"id":"A","name":"f","response":{}}}]}
    ]});
    let wire = tool_pair_request(&input).unwrap();
    assert_eq!(wire, br#"{"model":"gemini-test","input":[{"type":"function_call","name":"f","arguments":{},"id":"A"},{"type":"function_result","call_id":"A","name":"f","result":{}}],"stream":false}"#);
}

#[test]
fn gemini_tool_pair_explicit_ids_take_priority_across_rounds() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"id":"A","name":"f"}},{"functionCall":{"id":"B","name":"f"}},{"functionCall":{"id":"C","name":"f"}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{}}},{"functionResponse":{"id":"C","name":"f","response":{}}}]},
        {"role":"user","parts":[{"functionResponse":{"id":"A","name":"f","response":{}}}]},
        {"role":"model","parts":[{"functionCall":{"name":"f"}},{"functionCall":{"id":"D","name":"f"}}]},
        {"role":"user","parts":[{"functionResponse":{"name":"f","response":{}}},{"functionResponse":{"id":"E","name":"f","response":{}}}]}
    ]});
    let (out, canonical) = request(&input, Operation::Generate);
    assert_eq!(out, input);
    assert_eq!(result_ids(&canonical, 1), [json!("B"), json!("C")]);
    assert_eq!(result_ids(&canonical, 2), [json!("A")]);
    assert_eq!(result_ids(&canonical, 4), [json!("D"), json!("E")]);
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/3/tool_calls/0/id" && v["value"] == "E")
    );
}

#[test]
fn gemini_tool_pair_call_id_aliases_are_canonical() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"callId":"A","name":"f"}},{"functionCall":{"call_id":"B","name":"f"}}]},
        {"role":"user","parts":[{"functionResponse":{"id":"B","call_id":"B","callId":"B","name":"f","response":{}}},{"functionResponse":{"callId":"A","name":"f","response":{}}}]}
    ]});
    let (out, canonical) = request(&input, Operation::Generate);
    assert_eq!(out, input);
    assert_eq!(result_ids(&canonical, 1), [json!("B"), json!("A")]);
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/0/tool_calls/0/id" && v["value"] == "A")
    );
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/0/tool_calls/1/id" && v["value"] == "B")
    );
}

#[test]
fn gemini_tool_pair_contradictory_id_aliases_are_rejected() {
    for (first, second) in [("id", "call_id"), ("id", "callId"), ("call_id", "callId")] {
        let call = json!({"role":"model","parts":[{"functionCall":{"name":"f",(first):"A",(second):"B"}}]});
        let result =
            json!({"role":"user","parts":[{"functionResponse":{"name":"f",(first):"A",(second):"B","response":{}}}]});
        let valid_call = json!({"role":"model","parts":[{"functionCall":{"name":"f","id":"A"}}]});
        assert!(matches!(
            tool_pair_request(&json!({"contents":[call]})),
            Err(codec::Error::Schema)
        ));
        assert!(matches!(
            tool_pair_request(&json!({"contents":[valid_call,result]})),
            Err(codec::Error::Schema)
        ));
    }
}

#[test]
fn gemini_tool_pair_an_idless_result_needs_an_unanswered_call() {
    let call = json!({"role":"model","parts":[{"functionCall":{"id":"A","name":"f"}}]});
    let result = json!({"functionResponse":{"name":"f","response":{}}});
    let orphan = json!({"contents":[{"role":"user","parts":[result]}]});
    let duplicate = json!({"contents":[call,{"role":"user","parts":[result,result]}]});
    let explicit_duplicate = json!({"contents":[call,{"role":"user","parts":[result,
        {"functionResponse":{"id":"A","name":"f","response":{}}}]}]});
    for input in [orphan, duplicate, explicit_duplicate] {
        assert!(matches!(tool_pair_request(&input), Err(codec::Error::Schema)));
    }
}

#[test]
fn gemini_tool_pair_unmatched_explicit_results_do_not_steal_calls() {
    let input = json!({"contents":[
        {"role":"model","parts":[{"functionCall":{"id":"A","name":"f"}},{"functionCall":{"name":"f"}}]},
        {"role":"user","parts":[{"functionResponse":{"id":"A","name":"f","response":{}}},{"functionResponse":{"id":"A","name":"f","response":{}}},{"functionResponse":{"id":"orphan","name":"f","response":{}}},{"functionResponse":{"name":"f","response":{}}}]}
    ]});
    let (out, canonical) = request(&input, Operation::Generate);
    assert_eq!(out, input);
    let ids = result_ids(&canonical, 1);
    assert_eq!(ids[..3], [json!("A"), json!("A"), json!("orphan")]);
    assert!(ids[3].as_str().is_some_and(|id| id != "A" && id != "orphan"));
    assert!(
        canonical
            .iter()
            .any(|v| v["pointer"] == "/messages/0/tool_calls/1/id" && v["value"] == ids[3])
    );
}

#[test]
fn prompt_block_is_a_native_terminal_without_candidates() {
    let body = json!({"promptFeedback":{"blockReason":"SAFETY","safetyRatings":[{"blocked":true}]}});
    let (out, _) = response(
        &sse(std::slice::from_ref(&body)),
        Framing::Sse,
        Framing::Json,
        Operation::Generate,
    );
    let out: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(out["promptFeedback"], body["promptFeedback"]);
}

/// A Gemini error body is a terminal upstream failure: one error with the upstream's status,
/// none of the provider's message.
#[test]
fn native_error_does_not_expose_payload_or_emit_success() {
    let mut mapped = Mapped::new();
    let mut ingress = ck_provider::codec::gemini::response::Ingress::new(
        &mut mapped.writer,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Buffered,
        1024,
    )
    .unwrap();
    ingress
        .advance(
            &mut mapped.writer,
            br#"{"error":{"message":"credential-secret","code":429}}"#,
        )
        .unwrap();
    ingress.finish(&mut mapped.writer).unwrap();
    let raw = String::from_utf8(mapped.output(&mapped.writer)).unwrap();
    assert!(!raw.contains("credential-secret"));
    assert!(!raw.contains("event: x_ck.done"));
    let error = raw
        .split("\n\n")
        .find(|event| event.starts_with("event: x_ck.error"))
        .unwrap();
    let error: Value = serde_json::from_str(error.lines().find_map(|l| l.strip_prefix("data: ")).unwrap()).unwrap();
    assert_eq!(error["code"], "api_error");
    assert_eq!(error["status"], 429);
    assert_eq!(error["scope"], "upstream");
    assert_eq!(raw.matches("event: x_ck.error").count(), 1, "one terminal: {raw}");
}

/// Identity that arrives after the first chunk reaches canonical chunks and the Gemini client;
/// an identity the upstream never sent is not fabricated.
#[test]
fn streaming_unknown_metadata_and_late_identity_reach_egress() {
    let rows = [
        json!({"candidates":[{"index":3,"content":{"parts":[{"text":"pre"}]}}],"usageMetadata":{"promptTokenCount":1}}),
        json!({"responseId":"late-id","modelVersion":"late-model","candidates":[{"index":3,"content":{"parts":[{"text":"hi","futurePart":{"n":null}}],"futureContent":[null,1]},"futureCandidate":{"v":0},"finishReason":"STOP"}],"futureRoot":[null,false],"x_ck":{"attempt":99}}),
    ];
    let (out, canonical) = response(&sse(&rows), Framing::Sse, Framing::Sse, Operation::Generate);
    let out = events(&out);
    assert!(out.iter().any(|v| v["futureRoot"] == json!([null, false])));
    assert!(out.iter().any(|v| v["x_ck"] == json!({"attempt":99})));
    assert!(out.iter().any(|v| {
        v["candidates"]
            .as_array()
            .is_some_and(|a| a.iter().any(|c| c["futureCandidate"] == json!({"v":0})))
    }));
    let chunk = canonical
        .iter()
        .find(|v| v["choices"][0]["delta"]["content"] == "hi")
        .unwrap();
    assert_eq!(chunk["id"], "late-id");
    assert_eq!(chunk["model"], "late-model");
    assert!(
        out.iter()
            .all(|v| v.get("responseId").is_none_or(|id| id == "late-id") && v["modelVersion"] != ""),
        "{out:?}"
    );
    let text = out
        .iter()
        .find(|v| v["candidates"][0]["content"]["parts"][0]["text"] == "hi")
        .unwrap();
    assert_eq!(text["responseId"], "late-id");
    assert_eq!(text["modelVersion"], "late-model");
}

/// A null message field is unset in protobuf JSON; it is kept, not refused.
#[test]
fn null_generation_config_is_unset() {
    let input = json!({"generationConfig":null,"contents":[{"role":"user","parts":[{"text":"a"}]}]});
    let (out, _) = request(&input, Operation::Generate);
    assert_eq!(out, input);
}

/// Encodes a Chat request for Gemini.
pub(super) fn chat_to_gemini(input: &[u8]) -> Value {
    let mut mapped = Mapped::new();
    let mut ingress = ck_translate::chat::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        1024 * 1024,
    )
    .unwrap();
    for chunk in input.chunks(7) {
        ingress.advance(&mut mapped.writer, chunk).unwrap();
    }
    let ready = ingress
        .finish(
            &mut mapped.writer,
            &ck_provider::codec::gemini::request::GeminiCapability,
        )
        .unwrap();
    let output = ck_provider::codec::gemini::request::Egress {
        destination: "gemini",
        upstream_stream: true,
    }
    .encode(&ready, &mut mapped.writer)
    .unwrap();
    serde_json::from_slice(&bytes(&output)).unwrap()
}

/// Members another protocol kept as its own originals are not Gemini fields.
#[test]
fn foreign_unknown_members_do_not_reach_gemini() {
    let out = chat_to_gemini(
        br#"{"model":"m","future_root":{"a":1},"messages":[{"role":"user","content":[{"type":"text","text":"hi","future_part":2}],"future_message":3}]}"#,
    );
    let text = out.to_string();
    for key in ["future_root", "future_message", "future_part"] {
        assert!(!text.contains(key), "{key} reached Gemini: {text}");
    }
    assert_eq!(out["contents"][0]["parts"][0]["text"], "hi");
}

pub(super) fn validate(input: &Value) -> codec::Result<()> {
    let mut mapped = Mapped::new();
    let bytes = serde_json::to_vec(input).unwrap();
    let mut source = codec::source::Source::new(&mut mapped.writer).unwrap();
    source.push_bytes(&mut mapped.writer, &bytes).unwrap();
    let document = codec::document::Document::parse(&mut mapped.writer, source, bytes.len() as u64).unwrap();
    let media = codec::media::Registry::new(&mut mapped.writer).unwrap();
    let view = codec::RequestView {
        document: &document,
        media: &media,
        operation: Operation::Generate,
    };
    codec::RequestFence::default()
        .end(view, &ck_provider::codec::gemini::request::GeminiCapability)
        .map(|_| ())
}

/// Another protocol's signatures are left out and its opaque history is refused; Gemini's own
/// pass.
#[test]
fn foreign_signatures_pass_and_opaque_history_fails_the_gemini_fence() {
    let request = |part: Value, replay: Value| json!({"model":"m","messages":[{"role":"assistant","content":[part]}],"x_ck":{"replay":[replay]}});
    let text = json!({"type":"text","text":"a"});
    let gemini = request(text.clone(), json!({"kind":"gemini","signature":"sig"}));
    assert!(validate(&gemini).is_ok());
    let foreign_replay = request(text, json!({"kind":"responses_encrypted","signature":"opaque"}));
    assert!(validate(&foreign_replay).is_ok());
    let foreign_part = request(
        json!({"type":"opaque","protocol":"anthropic","data":"opaque"}),
        json!({"kind":"gemini","signature":"sig"}),
    );
    assert!(matches!(validate(&foreign_part), Err(codec::Error::Unsupported)));
}

/// Roles return as the client spelled them: absent stays absent, a system instruction keeps
/// its role.
#[test]
fn source_role_spelling_round_trips() {
    for system in [
        json!({"parts":[{"text":"s"}]}),
        json!({"role":"user","parts":[{"text":"s"}]}),
    ] {
        let input = json!({"systemInstruction":system,"contents":[
            {"parts":[{"text":"a"}]},
            {"role":"model","parts":[{"text":"b"}]},
            {"role":"user","parts":[{"text":"c"}]}
        ]});
        let (out, _) = request(&input, Operation::Generate);
        assert_eq!(out, input);
    }
}

/// Gemini has no system role in `contents`; moving it to `systemInstruction` would reorder it.
#[test]
fn system_role_in_contents_is_refused() {
    let mut mapped = Mapped::new();
    let mut ingress = gemini::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        "m",
        1024,
    )
    .unwrap();
    let result = ingress
        .advance(
            &mut mapped.writer,
            br#"{"contents":[{"role":"user","parts":[{"text":"a"}]},{"role":"system","parts":[{"text":"s"}]}]}"#,
        )
        .and_then(|()| {
            ingress
                .finish(
                    &mut mapped.writer,
                    &ck_provider::codec::gemini::request::GeminiCapability,
                )
                .map(|_| ())
        });
    assert!(result.is_err());
    let raw = String::from_utf8(mapped.output(&mapped.writer)).unwrap();
    assert!(!raw.contains("event: x_ck.request.end"));
}

/// Encodes an Anthropic request for Gemini; a fence refusal is the error.
fn anthropic_to_gemini(input: &Value) -> codec::Result<Value> {
    let mut mapped = Mapped::new();
    let mut ingress = anthropic::request::Ingress::new(
        &mut mapped.writer,
        &mapped.store,
        identity(Direction::Request),
        Operation::Generate,
        1024 * 1024,
    )
    .unwrap();
    ingress
        .advance(&mut mapped.writer, &serde_json::to_vec(input).unwrap())
        .unwrap();
    let ready = ingress.finish(
        &mut mapped.writer,
        &ck_provider::codec::gemini::request::GeminiCapability,
    )?;
    let output = ck_provider::codec::gemini::request::Egress {
        destination: "gemini",
        upstream_stream: true,
    }
    .encode(&ready, &mut mapped.writer)
    .unwrap();
    Ok(serde_json::from_slice(&bytes(&output)).unwrap())
}

/// OpenAI sends a tool-call message's content as null; it becomes a turn of only function calls.
#[test]
fn null_content_beside_tool_calls_has_no_text_part() {
    let out = chat_to_gemini(
        br#"{"model":"m","messages":[{"role":"user","content":"weather?"},{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"get_weather","arguments":"{\"city\":\"Taipei\"}"}}]},{"role":"tool","tool_call_id":"call_1","content":"22C"}]}"#,
    );
    assert_eq!(
        out["contents"][1],
        json!({"role":"model","parts":[{"functionCall":{"name":"get_weather","id":"call_1","args":{"city":"Taipei"}},"thoughtSignature":"skip_thought_signature_validator"}]})
    );
    assert_eq!(
        out["contents"][2],
        json!({"role":"user","parts":[{"functionResponse":{"name":"get_weather","id":"call_1","response":{"result":"22C"}}}]})
    );
}

/// Null content is allowed only on an assistant message that carries at least one call.
#[test]
fn null_content_needs_an_assistant_tool_call() {
    let call = json!({"id":"a","type":"function","function":{"name":"f","arguments":"{}"}});
    let user = json!({"model":"m","messages":[
        {"role":"user","content":null,"tool_calls":[call]},
        {"role":"tool","tool_call_id":"a","content":"done"}
    ]});
    assert!(matches!(validate(&user), Err(codec::Error::Unsupported)));
    let empty = json!({"model":"m","messages":[{"role":"assistant","content":null,"tool_calls":[]}]});
    assert!(matches!(validate(&empty), Err(codec::Error::Unsupported)));
}

/// An Anthropic tool result answers the preceding call with its text joined into
/// `response.result`; an image in it follows as a part of its own.
#[test]
fn anthropic_tool_result_becomes_a_function_response() {
    let request = |content: Value| {
        json!({"model":"m","max_tokens":10,"messages":[
            {"role":"user","content":"weather?"},
            {"role":"assistant","content":[{"type":"tool_use","id":"toolu_01","name":"get_weather","input":{"city":"Taipei"}}]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01","content":content}]}
        ]})
    };
    let out = anthropic_to_gemini(&request(
        json!([{"type":"text","text":"22C"},{"type":"text","text":", rain"}]),
    ))
    .unwrap();
    assert_eq!(
        out["contents"][2],
        json!({"role":"user","parts":[{"functionResponse":{"name":"get_weather","id":"toolu_01","response":{"result":"22C, rain"}}}]})
    );
    let image = json!([{"type":"image","source":{"type":"url","url":"https://example.com/a.png"}}]);
    let out = anthropic_to_gemini(&request(image)).unwrap();
    assert_eq!(
        out["contents"][2],
        json!({"role":"user","parts":[
            {"functionResponse":{"name":"get_weather","id":"toolu_01","response":{"result":""}}},
            {"fileData":{"fileUri":"https://example.com/a.png"}}
        ]})
    );
}

/// Another protocol's native thinking object is not a Gemini `thinkingConfig`; only the
/// canonical budget and switch map.
#[test]
fn foreign_native_thinking_maps_only_canonical_fields() {
    let config = |thinking: Value| {
        let input =
            json!({"model":"m","max_tokens":1024,"thinking":thinking,"messages":[{"role":"user","content":"hi"}]});
        anthropic_to_gemini(&input).unwrap()["generationConfig"]["thinkingConfig"].clone()
    };
    assert_eq!(
        config(json!({"type":"enabled","budget_tokens":512})),
        json!({"thinkingBudget":512})
    );
    assert_eq!(config(json!({"type":"disabled"})), json!({"thinkingBudget":0}));
    let chat = chat_to_gemini(br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"low","reasoning":{"effort":"low"}}"#);
    assert_eq!(
        chat["generationConfig"]["thinkingConfig"],
        json!({"thinkingLevel":"low"})
    );
}
