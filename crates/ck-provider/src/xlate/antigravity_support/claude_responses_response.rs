// Source: moved from crates/ck-provider/src/xlate/claude_responses_response.rs (prep-cook/cooker 546ca49d crates/ck-translate/src/claude_responses_response.rs)
//! The items of `claude_responses_response` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals; the other pair files go in step 2b).

use crate::json::{self as gj, Kind, Res};

/// pickRequestJSON: the original request when valid, else the translated one.
pub(crate) fn pick_request<'a>(original: &'a [u8], translated: &'a [u8]) -> &'a [u8] {
    if !original.is_empty() && gj::valid(original) {
        original
    } else if !translated.is_empty() && gj::valid(translated) {
        translated
    } else {
        b""
    }
}

/// Fallbacks for request fields the echo copies.
#[derive(Default, Clone, Copy)]
pub(crate) struct Echo<'a> {
    /// Fills `model` when the request has none (the upstream's model).
    pub model: Option<&'a [u8]>,
    /// Takes `max_output_tokens` from `max_tokens` (a Chat Completions request).
    pub max_tokens: bool,
}

/// The request echo Go copies into response.completed and the non-stream response.
pub(crate) fn copy_request_fields(out: &mut Vec<u8>, request: &[u8], prefix: &str, echo: Echo<'_>) {
    if request.is_empty() {
        return;
    }
    let req = gj::parse(request);
    let at = |key: &str| format!("{prefix}{key}");
    for key in [
        "instructions",
        "max_output_tokens",
        "max_tool_calls",
        "model",
        "parallel_tool_calls",
        "previous_response_id",
        "prompt_cache_key",
        "reasoning",
        "safety_identifier",
        "service_tier",
        "store",
        "temperature",
        "text",
        "tool_choice",
        "tools",
        "top_logprobs",
        "top_p",
        "truncation",
        "user",
        "metadata",
    ] {
        let mut v = req.get(key);
        if !v.exists() && key == "max_output_tokens" && echo.max_tokens {
            v = req.get("max_tokens");
        }
        if !v.exists() {
            if key == "model"
                && let Some(fallback) = echo.model
            {
                gj::set_str(out, &at(key), fallback);
            }
            continue;
        }
        match key {
            "max_output_tokens" | "max_tool_calls" | "top_logprobs" => {
                gj::set_int(out, &at(key), v.int());
            }
            "parallel_tool_calls" | "store" => {
                gj::set_bool(out, &at(key), v.bool());
            }
            "temperature" | "top_p" => {
                gj::set_f64(out, &at(key), v.float());
            }
            "reasoning" | "text" | "tool_choice" | "tools" | "user" | "metadata" => set_value(out, &at(key), &v),
            _ => {
                gj::set_str(out, &at(key), v.bytes());
            }
        }
    }
}

/// `sjson.SetBytes(out, path, v.Value())`: scalars take sjson's typed paths (strings set
/// with conditional escaping, float64 via FormatFloat); maps and slices go through
/// json.Marshal.
fn set_value(out: &mut Vec<u8>, path: &str, v: &Res<'_>) {
    match v.kind {
        Kind::String => {
            gj::set_str(out, path, &v.s);
        }
        Kind::Number => {
            gj::set_f64(out, path, v.num);
        }
        Kind::True | Kind::False => {
            gj::set_bool(out, path, v.kind == Kind::True);
        }
        Kind::Null => {
            gj::set_raw(out, path, "null");
        }
        // ponytail: Go's sjson leaves the document nil when Marshal fails (NaN inside);
        // that case keeps the previous document here.
        Kind::Json => {
            if let Some(json) = v.value_json() {
                gj::set_raw(out, path, json);
            }
        }
    }
}
