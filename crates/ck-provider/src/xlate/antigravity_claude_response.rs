//! Antigravity responses -> Claude Messages (antigravity_claude_response.go and the
//! response half of web_search.go): ConvertAntigravityResponseToClaude, its NonStream and
//! the web-search grounding blocks.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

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

fn model_name(translated: &[u8]) -> String {
    String::from_utf8_lossy(&gj::get(translated, "model").bytes()).into_owned()
}

/// formatGeminiClaudeCarrierValue: Gemini targets wrap the signature in a carrier; others get
/// it unchanged.
fn carrier_value(model: &str, signature: &[u8], direction: &str, target: &str) -> Vec<u8> {
    if sig::provider_from_model_name(model) == Provider::Gemini {
        encode_carrier(signature, direction, target)
    } else {
        // Owner ruling 68: a Claude client gets the upstream's signature as sent;
        // CLIProxyAPI's `formatClaudeSignatureValue` decodes the double-layer form here.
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
