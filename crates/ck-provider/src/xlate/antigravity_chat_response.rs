// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/antigravity_chat.rs
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::json::{self as gj, Res};
use crate::xlate::antigravity_gemini::{has_response_payload, restore_names};
use crate::xlate::common::{go_lower, go_upper, now_nanos, parse_rfc3339_unix, restore_sanitized_tool_name};
use crate::xlate::responses_tools::disambiguated_tool_name_map;
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, ResponseCtx};

// ---------------------------------------------------------------------------------------
// Responses

/// ConvertAntigravityResponseToOpenAINonStream: the unwrapped response with restored
/// function names through the Gemini Chat converter; no envelope gives an empty body.
pub(super) fn non_stream(ctx: &ResponseCtx<'_>, body: &[u8]) -> Result<Vec<u8>, Error> {
    let response = gj::get(body, "response");
    if !response.exists() {
        return Ok(vec![]);
    }
    let restored = restore_names(
        response.raw.to_vec(),
        ctx.original_request,
        &["functionCall", "functionResponse"],
    );
    crate::xlate::antigravity_support::gemini_chat_response::non_stream(ctx, &restored)
}

/// The Antigravity package's own functionCallIDCounter.
static FUNCTION_CALL_IDS: AtomicU64 = AtomicU64::new(0);

pub(super) fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(Stream {
        names: disambiguated_tool_name_map(ctx.original_request),
        ..Stream::default()
    })
}

/// ConvertAntigravityResponseToOpenAI: one chunk per upstream line for the first
/// candidate; the finish reason waits for a chunk that also carries usage, and `[DONE]`
/// closes a stream that produced output without one.
#[derive(Default)]
struct Stream {
    created: i64,
    function_index: i64,
    saw_response: bool,
    saw_tool_call: bool,
    saw_finish_reason: bool,
    upstream_finish: Vec<u8>,
    model_version: Vec<u8>,
    response_id: Vec<u8>,
    pending_usage: Vec<u8>,
    names: HashMap<Vec<u8>, Vec<u8>>,
}

const CHUNK: &[u8] = br#"{"id":"","object":"chat.completion.chunk","created":12345,"model":"model","choices":[{"index":0,"delta":{"role":null,"content":null,"reasoning_content":null},"finish_reason":null,"native_finish_reason":null}]}"#;

/// setOpenAIUsageMetadata: completion tokens include thoughts (Go ab151f5d).
fn set_usage(t: &mut Vec<u8>, usage: &Res<'_>) {
    let cached = usage.get("cachedContentTokenCount").int();
    let thoughts = usage.get("thoughtsTokenCount").int();
    gj::set_int(
        t,
        "usage.completion_tokens",
        usage.get("candidatesTokenCount").int().wrapping_add(thoughts),
    );
    let total = usage.get("totalTokenCount");
    if total.exists() {
        gj::set_int(t, "usage.total_tokens", total.int());
    }
    gj::set_int(t, "usage.prompt_tokens", usage.get("promptTokenCount").int());
    if thoughts > 0 {
        gj::set_int(t, "usage.completion_tokens_details.reasoning_tokens", thoughts);
    }
    if cached > 0 {
        gj::set_int(t, "usage.prompt_tokens_details.cached_tokens", cached);
    }
}

impl Stream {
    /// resolveOpenAIFinishReason.
    fn finish_reason(&self) -> (&'static str, Vec<u8>) {
        let reason = if self.saw_tool_call {
            "tool_calls"
        } else if self.upstream_finish == b"MAX_TOKENS" {
            "max_tokens"
        } else {
            "stop"
        };
        let native = if self.upstream_finish.is_empty() {
            b"stop".to_vec()
        } else {
            go_lower(&self.upstream_finish)
        };
        (reason, native)
    }

    fn set_finish(&self, t: &mut Vec<u8>) {
        let (reason, native) = self.finish_reason();
        gj::set_str(t, "choices.0.finish_reason", reason);
        gj::set_str(t, "choices.0.native_finish_reason", native);
    }

    fn terminal_chunk(&self) -> Vec<u8> {
        let mut t = br#"{"id":"","object":"chat.completion.chunk","created":0,"model":"model","choices":[{"index":0,"delta":{},"finish_reason":"stop","native_finish_reason":"stop"}]}"#.to_vec();
        gj::set_int(&mut t, "created", self.created);
        if !self.model_version.is_empty() {
            gj::set_str(&mut t, "model", &self.model_version);
        }
        if !self.response_id.is_empty() {
            gj::set_str(&mut t, "id", &self.response_id);
        }
        if !self.pending_usage.is_empty() {
            set_usage(&mut t, &gj::parse(&self.pending_usage));
        }
        self.set_finish(&mut t);
        t
    }

    fn part(&mut self, t: &mut Vec<u8>, part: &Res<'_>) {
        let text = part.get("text");
        let call = part.get("functionCall");
        let mut signature = part.get("thoughtSignature");
        if !signature.exists() {
            signature = part.get("thought_signature");
        }
        let mut data = part.get("inlineData");
        if !data.exists() {
            data = part.get("inline_data");
        }
        let has_signature = signature.exists() && !signature.bytes().is_empty();
        if has_signature && !(text.exists() || call.exists() || data.exists()) {
            return;
        }
        if text.exists() {
            let path = if part.get("thought").bool() {
                "choices.0.delta.reasoning_content"
            } else {
                "choices.0.delta.content"
            };
            gj::set_str(t, path, text.bytes());
            gj::set_str(t, "choices.0.delta.role", "assistant");
        } else if call.exists() {
            self.saw_tool_call = true;
            let mut index = self.function_index;
            self.function_index += 1;
            let calls = gj::get(t, "choices.0.delta.tool_calls");
            if calls.is_array() {
                index = calls.array().len() as i64;
            } else {
                gj::set_raw(t, "choices.0.delta.tool_calls", b"[]");
            }
            let name = restore_sanitized_tool_name(Some(&self.names), &call.get("name").bytes());
            let n = FUNCTION_CALL_IDS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            let mut item =
                br#"{"id": "","index": 0,"type": "function","function": {"name": "","arguments": ""}}"#.to_vec();
            gj::set_str(
                &mut item,
                "id",
                [&name[..], format!("-{}-{n}", now_nanos()).as_bytes()].concat(),
            );
            gj::set_int(&mut item, "index", index);
            gj::set_str(&mut item, "function.name", &name);
            let args = call.get("args");
            if args.exists() {
                gj::set_str(&mut item, "function.arguments", &args.raw);
            }
            gj::set_str(t, "choices.0.delta.role", "assistant");
            gj::set_raw(t, "choices.0.delta.tool_calls.-1", item);
        } else if data.exists() {
            let payload = data.get("data").bytes();
            if payload.is_empty() {
                return;
            }
            let mut mime = data.get("mimeType").bytes();
            if mime.is_empty() {
                mime = data.get("mime_type").bytes();
            }
            if mime.is_empty() {
                mime = std::borrow::Cow::Borrowed(b"image/png");
            }
            let url = [&b"data:"[..], &mime, b";base64,", &payload].concat();
            if !gj::get(t, "choices.0.delta.images").is_array() {
                gj::set_raw(t, "choices.0.delta.images", b"[]");
            }
            let index = gj::get(t, "choices.0.delta.images").array().len();
            let mut image = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
            gj::set_int(&mut image, "index", index as i64);
            gj::set_str(&mut image, "image_url.url", url);
            gj::set_str(t, "choices.0.delta.role", "assistant");
            gj::set_raw(t, "choices.0.delta.images.-1", image);
        }
    }
}

impl GoStream for Stream {
    fn line(&mut self, raw: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if raw == b"[DONE]" {
            if self.saw_response && !self.saw_finish_reason {
                self.saw_finish_reason = true;
                return Ok(vec![self.terminal_chunk()]);
            }
            return Ok(vec![]);
        }
        if !self.saw_response {
            self.saw_response = has_response_payload(raw);
        }
        let mut t = CHUNK.to_vec();
        let version = gj::get(raw, "response.modelVersion");
        if version.exists() {
            self.model_version = version.bytes().into_owned();
            gj::set_str(&mut t, "model", &self.model_version);
        }
        let create_time = gj::get(raw, "response.createTime");
        if create_time.exists()
            && let Some(created) = parse_rfc3339_unix(&create_time.bytes())
        {
            self.created = created;
        }
        gj::set_int(&mut t, "created", self.created);
        let id = gj::get(raw, "response.responseId");
        if id.exists() {
            self.response_id = id.bytes().into_owned();
            gj::set_str(&mut t, "id", &self.response_id);
        }
        let finish = gj::get(raw, "response.candidates.0.finishReason");
        if finish.exists() {
            self.upstream_finish = go_upper(&finish.bytes());
        }
        let usage = gj::get(raw, "response.usageMetadata");
        if usage.exists() {
            set_usage(&mut t, &usage);
        } else {
            let pending = gj::get(raw, "response.cpaUsageMetadata");
            if pending.exists() {
                self.pending_usage = pending.raw.to_vec();
            }
        }
        let parts = gj::get(raw, "response.candidates.0.content.parts");
        if parts.is_array() {
            for part in parts.array() {
                self.part(&mut t, &part);
            }
        }
        if !self.upstream_finish.is_empty() && usage.exists() {
            self.set_finish(&mut t);
            self.saw_finish_reason = true;
        }
        Ok(vec![t])
    }
}
