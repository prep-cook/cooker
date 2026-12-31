use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::codec::gemini::response::FinishCause;
use crate::json::{self as gj, Res};
use crate::xlate::antigravity_gemini::{has_response_payload, restore_names};
use crate::xlate::antigravity_support::gemini_chat_response;
use crate::xlate::common::{now_nanos, now_unix, parse_rfc3339_unix, restore_sanitized_tool_name};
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
        &disambiguated_tool_name_map(ctx.original_request),
        &["functionCall", "functionResponse"],
    );
    gemini_chat_response::non_stream(ctx, &restored)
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
    prompt_blocked: bool,
    upstream_finish: Vec<u8>,
    model_version: Vec<u8>,
    response_id: Vec<u8>,
    pending_usage: Vec<u8>,
    names: HashMap<Vec<u8>, Vec<u8>>,
}

const CHUNK: &[u8] = br#"{"id":"","object":"chat.completion.chunk","created":12345,"model":"model","choices":[{"index":0,"delta":{"role":null,"content":null,"reasoning_content":null},"finish_reason":null,"native_finish_reason":null}]}"#;

impl Stream {
    fn set_finish(&self, t: &mut Vec<u8>) {
        let cause = if self.prompt_blocked {
            FinishCause::Filter
        } else {
            FinishCause::from_wire(&self.upstream_finish)
        };
        let reason = cause.chat(self.saw_tool_call);
        let native = if self.upstream_finish.is_empty() {
            b"stop"
        } else {
            self.upstream_finish.as_slice()
        };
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
            gemini_chat_response::set_usage(&mut t, &gj::parse(&self.pending_usage));
        }
        self.set_finish(&mut t);
        t
    }

    fn part(&mut self, t: &mut Vec<u8>, part: &Res<'_>, text_parts: &mut [Option<Vec<u8>>; 2]) {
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
            let thought = usize::from(part.get("thought").bool());
            text_parts[thought]
                .get_or_insert_with(Vec::new)
                .extend_from_slice(&text.bytes());
        } else if call.exists() {
            self.saw_tool_call = true;
            let index = self.function_index;
            self.function_index += 1;
            let calls = gj::get(t, "choices.0.delta.tool_calls");
            if !calls.is_array() {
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
        if self.created == 0 {
            self.created = now_unix();
        }
        gj::set_int(&mut t, "created", self.created);
        let id = gj::get(raw, "response.responseId");
        if id.exists() {
            self.response_id = id.bytes().into_owned();
            gj::set_str(&mut t, "id", &self.response_id);
        }
        let finish = gj::get(raw, "response.candidates.0.finishReason");
        if finish.exists() {
            self.upstream_finish = finish.bytes().into_owned();
        } else {
            let response = gj::get(raw, "response");
            if !response.get("candidates.0").exists() && crate::gemini_stream::prompt_blocked(&response) {
                self.prompt_blocked = true;
                self.saw_response = true;
                self.upstream_finish = response.get("promptFeedback.blockReason").bytes().into_owned();
            }
        }
        let usage = gj::get(raw, "response.usageMetadata");
        if usage.exists() {
            gemini_chat_response::set_usage(&mut t, &usage);
        } else {
            let pending = gj::get(raw, "response.cpaUsageMetadata");
            if pending.exists() {
                self.pending_usage = pending.raw.to_vec();
            }
        }
        let parts = gj::get(raw, "response.candidates.0.content.parts");
        if parts.is_array() {
            let mut text_parts = [None, None];
            for part in parts.array() {
                self.part(&mut t, &part, &mut text_parts);
            }
            if text_parts.iter().any(Option::is_some) {
                gj::set_str(&mut t, "choices.0.delta.role", "assistant");
            }
            for (path, text) in ["choices.0.delta.content", "choices.0.delta.reasoning_content"]
                .into_iter()
                .zip(text_parts)
            {
                if let Some(text) = text {
                    gj::set_str(&mut t, path, text);
                }
            }
        }
        if !self.upstream_finish.is_empty() && usage.exists() {
            self.set_finish(&mut t);
            self.saw_finish_reason = true;
        }
        Ok(vec![t])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_answer_chat_keeps_all_parts_in_a_delta() {
        let mut stream = Stream::default();
        let chunks = stream.line(br#"{"response":{"candidates":[{"content":{"parts":[{"text":"one "},{"thought":true,"text":"think "},{"text":"two"},{"thought":true,"text":"again"}]}}]}}"#).unwrap();
        assert_eq!(chunks.len(), 1);
        let delta = gj::get(&chunks[0], "choices.0.delta");
        assert_eq!(delta.get("content").bytes().as_ref(), b"one two");
        assert_eq!(delta.get("reasoning_content").bytes().as_ref(), b"think again");
    }

    #[test]
    fn antigravity_answer_chat_counts_tool_prompts() {
        let raw = br#"{"response":{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":100,"toolUsePromptTokenCount":7,"cachedContentTokenCount":30,"candidatesTokenCount":50,"thoughtsTokenCount":20,"totalTokenCount":180}}}"#;
        let ctx = ResponseCtx {
            model: "gemini-3-flash",
            original_request: b"{}",
            translated_request: b"{}",
        };
        let buffered = non_stream(&ctx, raw).unwrap();
        let chunks = Stream::default().line(raw).unwrap();
        let counts = |body: &[u8]| {
            let usage = gj::get(body, "usage");
            [
                "prompt_tokens",
                "prompt_tokens_details.cached_tokens",
                "completion_tokens",
                "total_tokens",
            ]
            .map(|path| usage.get(path).int())
        };
        assert_eq!([counts(&buffered), counts(&chunks[0])], [[107, 30, 70, 180]; 2]);
    }
}
