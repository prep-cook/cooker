//! Antigravity responses -> Claude Messages (antigravity_claude_response.go and the
//! response half of web_search.go): ConvertAntigravityResponseToClaude, its NonStream and
//! the web-search grounding blocks.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::gemini::response::FinishCause;
use crate::json::{self as gj, GoValue, Res};
use crate::signature::{self as sig, Provider};
use sha2::{Digest, Sha256};

use crate::xlate::antigravity_claude::{
    ANY, FUNCTION, NEXT, PREVIOUS, STANDALONE, TEXT, encode_carrier, has_typed_web_search_tool,
};
use crate::xlate::common::{
    go_runes, hex, now_nanos, restore_sanitized_tool_name, sanitize_claude_tool_id, trim_space,
};
use crate::xlate::replay_cache::{cache_signature, model_group};
use crate::xlate::responses_tools::disambiguated_tool_name_map;
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};

mod grounding;
mod non_stream;
mod stream;

use grounding::*;
pub(crate) use non_stream::non_stream;
pub(crate) use stream::go_stream;
use stream::*;

/// toolUseIDCounter.
static TOOL_USE_IDS: AtomicU64 = AtomicU64::new(0);

const NONE: u8 = 0;
const CONTENT: u8 = 1;
const THINKING: u8 = 2;
const FUNCTION_CALL: u8 = 3;

/// common.AppendSSEEventString with three trailing newlines.
fn push_event(out: &mut Vec<u8>, event: &str, payload: &[u8]) {
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\n\n\n");
}

fn finish_cause(response: &Res<'_>) -> Option<FinishCause> {
    if crate::gemini_stream::prompt_blocked(response) {
        return Some(FinishCause::Filter);
    }
    let finish = response.get("candidates.0.finishReason");
    finish.exists().then(|| FinishCause::from_wire(&finish.bytes()))
}

fn stop_reason(cause: Option<&FinishCause>, used_tool: bool) -> &'static str {
    match cause {
        Some(FinishCause::Filter) => "refusal",
        _ if used_tool => "tool_use",
        Some(FinishCause::Limit) => "max_tokens",
        _ => "end_turn",
    }
}

fn model_name(translated: &[u8]) -> String {
    String::from_utf8_lossy(&gj::get(translated, "model").bytes()).into_owned()
}

/// formatGeminiClaudeCarrierValue: Gemini targets wrap the signature in a carrier; others get
/// it unchanged.
fn carrier_value(model: &str, signature: &[u8], direction: &str, target: &str) -> Vec<u8> {
    if sig::provider_from_model_name(model) == Provider::Gemini {
        encode_carrier(signature, direction, target)
    } else {
        // Go's `formatClaudeSignatureValue` decodes the double-layer form here.
        signature.to_vec()
    }
}

/// util.GeminiClaudeToolUseID: a stable ID from the call ID, name and canonical args.
pub(crate) fn gemini_claude_tool_use_id(call_id: &[u8], name: &[u8], args: &[u8]) -> Vec<u8> {
    let (call_id, name) = (trim_space(call_id), trim_space(name));
    if call_id.is_empty() || name.is_empty() {
        return vec![];
    }
    let mut args = args.to_vec();
    if !trim_space(&args).is_empty() {
        args = match GoValue::parse_f64(&args) {
            Some(value) => value.marshal(),
            None => trim_space(&args).to_vec(),
        };
    }
    let sum = Sha256::digest([call_id, b"\x00", name, b"\x00", &args].concat());
    format!("cpa_gemini_{}", hex(&sum[..16])).into_bytes()
}

/// antigravityClaudeToolUseID.
fn tool_use_id(model: &str, call: &Res<'_>, fallback: &[u8]) -> Vec<u8> {
    if sig::provider_from_model_name(model) == Provider::Gemini {
        let stable = gemini_claude_tool_use_id(
            &call.get("id").bytes(),
            &call.get("name").bytes(),
            &call.get("args").raw,
        );
        if !stable.is_empty() {
            return stable;
        }
    }
    sanitize_claude_tool_id(fallback)
}

// ---------------------------------------------------------------------------------------
// Non-stream

/// Gives the buffered `answer` to `upstream` the input, output and total its stream reports
/// ([`Sent::usage`]): the prompt count already holds the cached tokens, and nothing is derived
/// from the total.
pub(crate) fn report_usage(answer: &mut Vec<u8>, upstream: &[u8]) {
    let mut sent = Sent::default();
    sent.merge(upstream);
    let usage = sent.usage();
    for key in ["input_tokens", "output_tokens", "x_ck.total_tokens"] {
        let count = gj::get(&usage, key);
        if count.exists() {
            gj::set_int(answer, &format!("usage.{key}"), count.int());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTEXT: ResponseCtx<'static> = ResponseCtx {
        model: "gemini-3-flash",
        original_request: b"{}",
        translated_request: br#"{"model":"gemini-3-flash"}"#,
    };

    #[test]
    fn antigravity_answer_messages_report_refusal() {
        let mut reasons = Vec::new();
        for reason in ["SAFETY", "IMAGE_RECITATION", "MAX_TOKENS", "STOP"] {
            let raw = format!(
                r#"{{"response":{{"candidates":[{{"content":{{"parts":[{{"text":"some text"}}]}},"finishReason":"{reason}"}}],"usageMetadata":{{"candidatesTokenCount":2}}}}}}"#
            );
            let buffered = non_stream(&CONTEXT, raw.as_bytes()).unwrap();
            let chunks = go_stream(&CONTEXT).line(raw.as_bytes()).unwrap();
            let delta = chunks[0]
                .split(|b| *b == b'\n')
                .filter_map(crate::gemini_stream::json_payload)
                .find(|p| gj::get(p, "type").bytes().as_ref() == b"message_delta")
                .unwrap();
            reasons.push([
                String::from_utf8_lossy(&gj::get(&buffered, "stop_reason").bytes()).into_owned(),
                String::from_utf8_lossy(&gj::get(delta, "delta.stop_reason").bytes()).into_owned(),
            ]);
        }
        assert_eq!(
            reasons,
            [["refusal"; 2], ["refusal"; 2], ["max_tokens"; 2], ["end_turn"; 2]]
        );
    }

    #[test]
    fn antigravity_answer_messages_report_prompt_block() {
        for (reason, want) in [("BLOCK_REASON_UNSPECIFIED", "end_turn"), ("SAFETY", "refusal")] {
            let raw = format!(r#"{{"response":{{"promptFeedback":{{"blockReason":"{reason}"}}}}}}"#);
            let buffered = non_stream(&CONTEXT, raw.as_bytes()).unwrap();
            let mut stream = go_stream(&CONTEXT);
            let mut chunks = stream.line(raw.as_bytes()).unwrap();
            chunks.extend(stream.line(b"[DONE]").unwrap());
            let delta = chunks
                .iter()
                .flat_map(|chunk| chunk.split(|b| *b == b'\n'))
                .filter_map(crate::gemini_stream::json_payload)
                .find(|p| gj::get(p, "type").bytes().as_ref() == b"message_delta")
                .unwrap();
            assert_eq!(
                [
                    gj::get(&buffered, "stop_reason").bytes(),
                    gj::get(delta, "delta.stop_reason").bytes()
                ],
                [want.as_bytes(); 2],
            );
        }
    }

    #[test]
    fn antigravity_answer_messages_count_tool_prompts() {
        let raw = br#"{"response":{"usageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":7,"cachedContentTokenCount":30,"candidatesTokenCount":50,"thoughtsTokenCount":20,"totalTokenCount":180}}}"#;
        let mut sent = Sent::default();
        sent.merge(raw);
        let buffered = non_stream(&CONTEXT, raw).unwrap();
        let counts = |usage: Res<'_>| {
            [
                "input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
                "x_ck.total_tokens",
            ]
            .map(|path| usage.get(path).int())
        };
        assert_eq!(
            [counts(gj::get(&buffered, "usage")), counts(gj::parse(&sent.usage()))],
            [[107, 30, 70, 180], [77, 30, 70, 180]]
        );
    }
}
