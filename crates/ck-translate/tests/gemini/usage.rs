//! Usage snapshots: inclusive output, modality breakdowns and native nulls.
use super::*;
use ck_provider::codec::gemini::response::Framing;

fn usage(rows: &[Value]) -> (Value, Value) {
    let (out, canonical) = response(&sse(rows), Framing::Sse, Framing::Json, Operation::Generate);
    let usage = canonical.iter().rev().find_map(|v| v.get("usage")).unwrap().clone();
    (usage, serde_json::from_slice(&out).unwrap())
}

#[test]
fn output_without_thoughts_is_the_candidates_count() {
    let metadata = json!({"promptTokenCount":3,"candidatesTokenCount":4,"totalTokenCount":7});
    let (usage, out) = usage(&[
        json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}],"usageMetadata":metadata}),
    ]);
    assert_eq!(usage["output_tokens"], 4);
    assert!(usage.get("derived").is_none());
    assert_eq!(out["usageMetadata"], metadata);
}

#[test]
fn modality_details_map_to_canonical_counts_and_stay_native() {
    let metadata = json!({
        "promptTokenCount":23,"candidatesTokenCount":4,"totalTokenCount":27,
        "promptTokensDetails":[{"modality":"TEXT","tokenCount":5},{"modality":"AUDIO","tokenCount":7},{"modality":"IMAGE","tokenCount":2},{"modality":"VIDEO","tokenCount":9}],
        "candidatesTokensDetails":[{"modality":"AUDIO","tokenCount":3},{"modality":"TEXT","tokenCount":1}],
        "cacheTokensDetails":[{"modality":"TEXT","tokenCount":4}]
    });
    let (usage, out) = usage(&[
        json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}],"usageMetadata":metadata}),
    ]);
    assert_eq!(usage["input_audio_tokens"], 7);
    assert_eq!(usage["output_audio_tokens"], 3);
    assert_eq!(
        usage["details"],
        json!({"input_text_tokens":5,"input_image_tokens":2,"output_text_tokens":1})
    );
    assert_eq!(usage["native"]["value"], metadata);
    assert_eq!(out["usageMetadata"], metadata);
}

/// A later partial snapshot replaces the counts it supplies; its null clears a count without
/// turning it into zero.
#[test]
fn partial_usage_correction_preserves_native_null_without_zero() {
    let rows = [
        json!({"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":2,"thoughtsTokenCount":3,"totalTokenCount":15}}),
        json!({"usageMetadata":{"promptTokenCount":null,"candidatesTokenCount":0}}),
        json!({"candidates":[{"finishReason":"STOP"}]}),
    ];
    let (usage, out) = usage(&rows);
    assert!(out["usageMetadata"]["promptTokenCount"].is_null());
    assert_eq!(out["usageMetadata"]["candidatesTokenCount"], 0);
    assert!(usage.get("input_tokens").is_none());
    assert_eq!(usage["output_tokens"], 3);
    assert_eq!(usage["total_tokens"], 15);
}

#[test]
fn null_thoughts_leave_the_output_unknown() {
    let (usage, _) = usage(&[
        json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}],"usageMetadata":{"candidatesTokenCount":4,"thoughtsTokenCount":null}}),
    ]);
    assert!(usage.get("output_tokens").is_none());
}

/// `toolUsePromptTokenCount` is billed input (`totalTokenCount` = prompt + tool use + thoughts
/// + candidates), so canonical input adds it; a Gemini client still sees the native counts.
#[test]
fn tool_use_prompt_tokens_count_as_input() {
    let metadata = json!({"promptTokenCount":100,"toolUsePromptTokenCount":20,"candidatesTokenCount":10,"thoughtsTokenCount":5,"totalTokenCount":135});
    let (usage, out) = usage(&[
        json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}],"usageMetadata":metadata}),
    ]);
    assert_eq!(
        [&usage["input_tokens"], &usage["output_tokens"], &usage["total_tokens"]],
        [&json!(120), &json!(15), &json!(135)]
    );
    assert_eq!(usage["derived"], json!(["input_tokens", "output_tokens"]));
    assert_eq!(out["usageMetadata"], metadata);
}

/// A null or malformed tool-use count leaves the input unknown; the rest of the snapshot is
/// still published.
#[test]
fn unknown_tool_use_count_leaves_the_input_unknown() {
    for tool_use in [json!(null), json!(-1)] {
        let (usage, _) = usage(&[
            json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":tool_use,"candidatesTokenCount":10}}),
        ]);
        assert!(usage.get("input_tokens").is_none());
        assert_eq!(usage["output_tokens"], 10);
        assert!(usage.get("derived").is_none());
    }
}

#[test]
fn a_partial_snapshot_keeps_every_member_it_omits() {
    let mut metadata = json!({"promptTokenCount":3});
    for i in 0..500 {
        metadata[format!("vendor{i}")] = i.into();
    }
    let mut rows = vec![json!({"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":metadata})];
    rows.extend(vec![json!({"usageMetadata":{"vendor0":"new"}}); 20]);
    rows.push(json!({"candidates":[{"finishReason":"STOP"}]}));
    let (_, out) = usage(&rows);
    metadata["vendor0"] = "new".into();
    assert_eq!(out["usageMetadata"], metadata);
}

/// Every later usage event publishes the whole snapshot again, so its size has a limit.
#[test]
fn an_oversized_usage_snapshot_fails_the_stream() {
    let mut metadata = json!({});
    for i in 0..2000 {
        metadata[format!("vendor{i}")] = i.into();
    }
    let mut mapped = Mapped::new();
    let mut ingress = ck_provider::codec::gemini::response::Ingress::with_framing(
        &mut mapped.writer,
        identity(Direction::Response),
        Operation::Generate,
        Framing::Sse,
        1024 * 1024,
    )
    .unwrap();
    let input = sse(&[json!({"candidates":[{"content":{"parts":[{"text":"a"}]}}],"usageMetadata":metadata})]);
    let refused = ingress.advance(&mut mapped.writer, &input);
    assert!(matches!(refused, Err(codec::Error::Limit)), "{refused:?}");
}
