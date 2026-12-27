//! Parsing frames and interactions.

use super::*;

/// `DevinFrameResult` as Go's encoding/json renders it.
fn frame_json(f: &crate::devin_wire::Frame) -> Value {
    let s = |b: &[u8]| Value::String(String::from_utf8_lossy(b).into_owned());
    let bytes = |b: &[u8]| {
        if b.is_empty() {
            Value::Null
        } else {
            Value::String(b64(b))
        }
    };
    let tool_calls: Vec<Value> = f
        .tool_calls
        .iter()
        .map(|t| {
            json!({"ID": s(&t.id), "Name": s(&t.name), "Arguments": s(&t.arguments),
                "InvalidJSONStr": s(&t.invalid_json), "InvalidJSONErr": s(&t.invalid_json_error),
                "IsCustomToolCall": t.is_custom})
        })
        .collect();
    let usage = f.usage.as_ref().map_or(Value::Null, |u| {
        let mut m = serde_json::Map::new();
        m.insert("prompt_tokens".into(), u.prompt_tokens.into());
        m.insert("completion_tokens".into(), u.completion_tokens.into());
        m.insert("cached_tokens".into(), u.cached_tokens.into());
        if u.cache_write_tokens != 0 {
            m.insert("cache_write_tokens".into(), u.cache_write_tokens.into());
        }
        if u.status_code != 0 {
            m.insert("status_code".into(), u.status_code.into());
        }
        if !u.request_id.is_empty() {
            m.insert("request_id".into(), s(&u.request_id));
        }
        if !u.model_name.is_empty() {
            m.insert("model_name".into(), s(&u.model_name));
        }
        if !u.headers.is_empty() {
            let h: serde_json::Map<String, Value> = u
                .headers
                .iter()
                .map(|(k, v)| (String::from_utf8_lossy(k).into_owned(), s(v)))
                .collect();
            m.insert("headers".into(), Value::Object(h));
        }
        Value::Object(m)
    });
    json!({
        "OutputID": s(&f.output_id), "Timestamp": f.timestamp, "ContentText": s(&f.content),
        "DeltaTokens": f.delta_tokens, "StopReason": f.stop_reason,
        "ToolCallDeltas": if tool_calls.is_empty() { Value::Null } else { Value::Array(tool_calls) },
        "ThinkingText": s(&f.thinking), "DeltaSignature": bytes(&f.signature),
        "DeltaSignatureType": s(&f.signature_type), "Latency": f.latency, "MessageID": s(&f.message_id),
        "Usage": usage,
        "ResponseDimensionGroups": if f.dimension_groups.is_empty() { Value::Null } else {
            Value::Array(f.dimension_groups.iter().map(|g| Value::String(b64(g))).collect()) },
        "UnknownFieldNumbers": if f.unknown_fields.is_empty() { Value::Null } else { json!(f.unknown_fields) },
    })
}

#[test]
fn frames_parse_like_go() {
    for case in vectors()["frames"].as_array().unwrap() {
        let raw = STANDARD.decode(case["input_b64"].as_str().unwrap()).unwrap();
        let (frame, error) = parse_frame(&raw);
        let mut got = frame_json(&frame);
        let mut want = case["result"].clone();
        // Go encodes 1.25 as 1.25 and 0 as 0; compare numerically.
        for v in [&mut got, &mut want] {
            v["Latency"] = json!(v["Latency"].as_f64().unwrap());
        }
        if error.is_none() {
            assert_eq!(got, want, "{}", case["input_b64"]);
        }
        assert_eq!(error.as_deref(), case["error"].as_str(), "{}", case["input_b64"]);
    }
    // Go keeps the partial result on error; callers skip such frames anyway.
}

/// `parseInteractionsPayload` output in the shape the Go generator recorded.
fn parsed_json(p: &Parsed) -> Value {
    let s = |b: &[u8]| Value::String(String::from_utf8_lossy(b).into_owned());
    let bytes = |b: &[u8]| {
        if b.is_empty() {
            Value::Null
        } else {
            Value::String(b64(b))
        }
    };
    let prompt = |p: &Prompt| {
        let images: Vec<Value> = p
            .images
            .iter()
            .map(|i| json!({"Base64Data": s(&i.base64), "MimeType": s(&i.mime)}))
            .collect();
        let calls: Vec<Value> = p
            .tool_calls
            .iter()
            .map(|c| json!({"ID": s(&c.id), "Name": s(&c.name), "Arguments": s(&c.arguments)}))
            .collect();
        json!({
            "MessageID": "", "Source": p.source, "Content": s(&p.content),
            "Images": if images.is_empty() { Value::Null } else { Value::Array(images) },
            "ToolCalls": if calls.is_empty() { Value::Null } else { Value::Array(calls) },
            "ToolCallID": s(&p.tool_call_id), "OriginalToolCallID": s(&p.original_tool_call_id),
            "IsOrphanedTool": p.is_orphaned_tool, "Thinking": s(&p.thinking),
            "Signature": bytes(&p.signature), "SignatureType": s(&p.signature_type),
        })
    };
    let tools: Vec<Value> = p
        .tools
        .iter()
        .map(|t| json!({"Name": s(&t.name), "Description": s(&t.description), "Parameters": bytes(&t.parameters)}))
        .collect();
    let prompts: Vec<Value> = p.prompts.iter().map(prompt).collect();
    let mut out = json!({
        "system": s(&p.system),
        "prompts": if prompts.is_empty() { Value::Null } else { Value::Array(prompts) },
        "tools": if tools.is_empty() { Value::Null } else { Value::Array(tools) },
        "max_tokens": p.max_tokens, "session_id": s(&p.session_id), "cascade_id": s(&p.cascade_id),
        "level": p.thinking_level, "budget": p.budget,
    });
    if let Some(t) = p.temperature {
        out["temperature"] = json!(t);
    }
    out
}

#[test]
fn interactions_payloads_parse_like_go() {
    for case in vectors()["parse_interactions"].as_array().unwrap() {
        let parsed = crate::devin_request::parse_interactions(
            case["payload"].as_str().unwrap().as_bytes(),
            case["original"].as_str().unwrap().as_bytes(),
        )
        .unwrap();
        let mut want = case.clone();
        let obj = want.as_object_mut().unwrap();
        obj.remove("payload");
        obj.remove("original");
        assert_eq!(parsed_json(&parsed), want, "{}", case["payload"]);
    }
}

/// `CheckDevinUserTurns` after `parseInteractionsPayload` (v8.0.35, f51624aa): the
/// refusal, or the prompts kept.
#[test]
fn user_turns_check_like_go() {
    let cases = fixture("devin", "user_turns");
    for case in cases.as_array().unwrap() {
        let payload = case["payload"].as_str().unwrap();
        let parsed = crate::devin_request::parse_interactions(payload.as_bytes(), b"").unwrap();
        let got = match crate::devin_request::check_user_turns(parsed.prompts) {
            Err(err) => json!({"payload": payload, "error": err.to_string()}),
            Ok(kept) => json!({"payload": payload, "prompts": kept.iter().map(|p| json!({
                "source": p.source, "content": String::from_utf8_lossy(&p.content), "images": p.images.len(),
                "orphaned": p.is_orphaned_tool, "dropped": p.dropped_part,
            })).collect::<Vec<_>>()}),
        };
        assert_eq!(&got, case, "{payload}");
    }
}

/// A request of `results` empty tool results of one call ID, after one with `image` bytes.
fn repeated_results(results: usize, image: usize) -> (String, String) {
    let data = "A".repeat(image);
    let original = format!(
        r#"{{"messages":[{{"role":"tool","tool_call_id":"a","content":[{{"type":"image","data":"{data}"}}]}}]}}"#
    );
    let steps = vec![r#"{"type":"function_result","call_id":"a","result":""}"#; results];
    (format!(r#"{{"input":[{}]}}"#, steps.join(",")), original)
}

#[test]
fn a_repeated_call_id_attaches_its_images_up_to_the_limit() {
    let (payload, original) = repeated_results(3, 1 << 20);
    let parsed = crate::devin_request::parse_interactions(payload.as_bytes(), original.as_bytes()).unwrap();
    assert_eq!(parsed.prompts.len(), 3);
    assert!(
        parsed
            .prompts
            .iter()
            .all(|p| p.images.len() == 1 && p.images[0].base64.len() == 1 << 20)
    );
    let (payload, original) = repeated_results(10_000, 1 << 20);
    let refused = crate::devin_request::parse_interactions(payload.as_bytes(), original.as_bytes());
    assert!(refused.unwrap_err().0.contains("repeated tool call ID"));
}

#[test]
fn many_call_ids_each_take_their_own_images() {
    let original: Vec<String> = (0..50_000)
        .map(|i| format!(r#"{{"role":"tool","tool_call_id":"c{i}","content":[{{"type":"image","data":"d{i}"}}]}}"#))
        .collect();
    let steps: Vec<String> = (0..50_000)
        .rev()
        .map(|i| format!(r#"{{"type":"function_result","call_id":"c{i}","result":""}}"#))
        .collect();
    let parsed = crate::devin_request::parse_interactions(
        format!(r#"{{"input":[{}]}}"#, steps.join(",")).as_bytes(),
        format!(r#"{{"messages":[{}]}}"#, original.join(",")).as_bytes(),
    )
    .unwrap();
    assert_eq!(parsed.prompts.len(), 50_000);
    for (p, i) in parsed.prompts.iter().zip((0..50_000).rev()) {
        assert_eq!(p.images[0].base64, format!("d{i}").into_bytes());
    }
}
