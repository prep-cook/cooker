//! Antigravity's counts.

use super::*;

/// Antigravity's two buffered paths: one answer, and a merged stream.
const ANTIGRAVITY: [&str; 2] = ["gemini-3-flash", "claude-sonnet-4-6"];

/// The earlier version counted a buffered Messages answer with its cache read twice (input 140,
/// total 210).
/// `promptTokenCount` includes `cachedContentTokenCount` (an answer with
/// `{"promptTokenCount":142871,"cachedContentTokenCount":140830,"candidatesTokenCount":0,
/// "thoughtsTokenCount":0,"totalTokenCount":142871}` is in the claude-antigravity fixtures), so
/// it is counted as the stream is.
#[test]
fn antigravity_usage_matches_the_old_counts() {
    let usage = gemini_usage(true);
    let tokens = json!({"input_tokens":100,"output_tokens":70,"cached_tokens":40,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":177});
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(&usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &tokens, 177));
    }
    for case in &mut cases {
        if case.path == MESSAGES {
            case.told = json!({"input_tokens":60,"cache_read_input_tokens":40,"output_tokens":70});
        } else {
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
    let tokens = json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":20,"cached_tokens":0,
        "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":170});
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(&usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &tokens, 170));
    }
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
    let tokens = json!({"input_tokens":100,"output_tokens":70,"cached_tokens":0,
        "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":177});
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(&usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &tokens, 177));
    }
    cases.retain(|case| case.path != CHAT);
    for case in &mut cases {
        if case.path == RESPONSES {
            case.tokens["reasoning_tokens"] = json!(20);
        } else {
            case.tokens["cache_read_tokens_present"] = json!(false);
            case.tokens
                .as_object_mut()
                .unwrap()
                .retain(|name, _| name != "cached_tokens" && name != "cache_read_tokens");
        }
    }
    check(cases);
}

/// An upstream that reports zero output tokens beside a tool-use prompt.
#[test]
fn antigravity_messages_output_is_not_derived_from_the_total() {
    let usage = json!({"promptTokenCount":100,"cachedContentTokenCount":40,"candidatesTokenCount":0,
        "thoughtsTokenCount":0,"toolUsePromptTokenCount":7,"totalTokenCount":107});
    let tokens = json!({"input_tokens":100,"output_tokens":0,"cached_tokens":40,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":107});
    let mut cases = Vec::new();
    for model in ANTIGRAVITY {
        let reply = |_: &str, stream: bool| antigravity_reply(&usage, stream || model != ANTIGRAVITY[0]);
        cases.extend(every_client(model, "antigravity", model, reply, &tokens, 107));
    }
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
        tokens: json!({"input_tokens":100,"output_tokens":70,"reasoning_tokens":0,"cached_tokens":0,
            "cache_read_tokens":0,"cache_read_tokens_present":true,"total_tokens":170}),
        debit: 170,
        told: json!({"input_tokens":100,"output_tokens":70,"total_tokens":170}),
    }]);
}
