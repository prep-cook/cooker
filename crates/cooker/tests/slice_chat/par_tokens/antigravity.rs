//! Antigravity's counts.

use super::*;

/// Antigravity's two buffered paths: one answer, and a merged stream.
const ANTIGRAVITY: [&str; 2] = ["gemini-3-flash", "claude-sonnet-4-6"];

/// Streams use the upstream counts before translation. Buffered answers use the client's
/// usage object, which can omit tool input and reasoning or supply a zero cache count.
fn cases(usage: &Value, buffered: Value, streamed: Value, debit: u64) -> Vec<Case> {
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &buffered, debit));
    }
    for case in &mut cases {
        if case.stream {
            case.tokens = streamed.clone();
        }
    }
    cases
}

/// The prompt includes the 40 cached tokens. The seven tool tokens are additional input.
#[test]
fn antigravity_usage_matches_the_old_counts() {
    let usage = gemini_usage(true);
    let buffered = json!({"input_tokens":100,"output_tokens":70,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":177});
    let streamed = json!({"input_tokens":107,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":177});
    let mut cases = cases(&usage, buffered, streamed, 177);
    for case in &mut cases {
        if case.path == MESSAGES {
            case.told = json!({"input_tokens":60,"cache_read_input_tokens":40,"output_tokens":70});
        } else if !case.stream {
            case.tokens["reasoning_tokens"] = json!(20);
        }
    }
    check(cases);
}

fn antigravity_reply(usage: &Value, stream: bool) -> Reply {
    let last = json!({"response":gemini_body(Some(usage))});
    if stream {
        sse(&[json!({"response":gemini_body(None)}), last])
    } else {
        json_reply(last)
    }
}

#[test]
fn antigravity_responses_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20});
    let buffered = json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":170});
    let streamed = json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens_present":false,"total_tokens":170});
    let mut cases = cases(&usage, buffered, streamed, 170);
    cases.retain(|case| case.path == RESPONSES);
    for case in &mut cases {
        case.told = json!({"input_tokens":100,"output_tokens":70,"total_tokens":170});
    }
    check(cases);
}

/// The tool-use prompt is part of the total the upstream left out.
#[test]
fn antigravity_tool_use_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20,
        "toolUsePromptTokenCount":7});
    let buffered = json!({"input_tokens":100,"output_tokens":70,
        "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":177});
    let streamed = json!({"input_tokens":107,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens_present":false,"total_tokens":177});
    let mut cases = cases(&usage, buffered, streamed, 177);
    cases.retain(|case| case.path != CHAT);
    for case in cases.iter_mut().filter(|case| !case.stream) {
        if case.path == RESPONSES {
            case.tokens["reasoning_tokens"] = json!(20);
        } else {
            case.tokens["cache_read_tokens_present"] = json!(false);
            case.tokens.as_object_mut().unwrap().remove("cache_read_tokens");
        }
    }
    check(cases);
}

/// An upstream that reports zero output tokens beside a tool-use prompt.
#[test]
fn antigravity_messages_output_is_not_derived_from_the_total() {
    let usage = json!({"promptTokenCount":100,"cachedContentTokenCount":40,"candidatesTokenCount":0,
        "thoughtsTokenCount":0,"toolUsePromptTokenCount":7,"totalTokenCount":107});
    let buffered = json!({"input_tokens":100,"output_tokens":0,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":107});
    let streamed = json!({"input_tokens":107,"output_tokens":0,"reasoning_tokens":0,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":107});
    let mut cases = cases(&usage, buffered, streamed, 107);
    cases.retain(|case| case.path == MESSAGES);
    for case in &mut cases {
        case.told = json!({"input_tokens":60,"cache_read_input_tokens":40,"output_tokens":0});
    }
    check(cases);
}

#[test]
fn antigravity_compaction_without_a_total_is_charged() {
    let usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20});
    check(vec![Case {
        label: "compact".into(),
        family: "antigravity",
        model: ANTIGRAVITY[0],
        path: COMPACT,
        stream: false,
        reply: antigravity_reply(&usage, false),
        // The summary's usage carries zero details, whatever the upstream reported.
        tokens: json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":0,
            "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":170}),
        debit: 170,
        told: json!({"input_tokens":100,"output_tokens":70,"total_tokens":170}),
    }]);
}
