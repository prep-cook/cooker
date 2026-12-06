// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini_chat_response.rs
//! Gemini generateContent responses -> OpenAI Chat Completions
//! (internal/translator/gemini/openai/chat-completions/gemini_openai_response.go).

use crate::json::{self as gj, Res};
pub(crate) use crate::xlate::antigravity_support::gemini_chat_response::*;
use crate::xlate::{
    Error, ResponseCtx,
    common::{self, go_lower, go_upper, restore_sanitized_tool_name, trim_space},
    stream::GoStream,
};
use std::collections::HashMap;

type NameMap = Option<HashMap<Vec<u8>, Vec<u8>>>;

pub fn go_stream(ctx: &ResponseCtx<'_>) -> Box<dyn GoStream> {
    Box::new(State {
        names: common::sanitized_tool_name_map(ctx.original_request),
        ..State::default()
    })
}

#[derive(Default)]
struct State {
    created: i64,
    function_index: HashMap<i64, i64>,
    saw_tool_call: HashMap<i64, bool>,
    finish: HashMap<i64, Vec<u8>>,
    names: NameMap,
}

const CHUNK: &[u8] = br#"{"id":"","object":"chat.completion.chunk","created":12345,"model":"model","choices":[{"index":0,"delta":{"role":null,"content":null,"reasoning_content":null,"tool_calls":null},"finish_reason":null,"native_finish_reason":null}]}"#;

impl GoStream for State {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        let raw = match line.strip_prefix(b"data:") {
            Some(rest) => trim_space(rest),
            None => line,
        };
        if raw == b"[DONE]" {
            return Ok(vec![]);
        }
        let base = base(raw, CHUNK, &mut self.created);
        let candidates = gj::get(raw, "candidates");
        let has_usage = gj::get(raw, "usageMetadata").exists();
        if !candidates.is_array() {
            return Ok(if has_usage { vec![base] } else { vec![] });
        }
        let mut out = vec![];
        candidates.each(|_, candidate| {
            out.push(self.candidate(&base, &candidate, has_usage));
            true
        });
        Ok(out)
    }
}

impl State {
    fn candidate(&mut self, base: &[u8], candidate: &Res<'_>, has_usage: bool) -> Vec<u8> {
        let mut t = base.to_vec();
        let index = candidate.get("index").int();
        gj::set_int(&mut t, "choices.0.index", index);
        let finish = candidate.get("finishReason");
        if finish.exists() {
            self.finish.insert(index, go_upper(&finish.bytes()));
        }
        let mut role_set = false;
        let mut set_role = |t: &mut Vec<u8>| {
            if !role_set {
                gj::set_str(t, "choices.0.delta.role", "assistant");
                role_set = true;
            }
        };
        let parts = candidate.get("content.parts");
        if parts.is_array() {
            for part in parts.array() {
                let text = part_text(&part);
                let call = part.get("functionCall");
                let data = inline_data(&part);
                let mut signature = part.get("thoughtSignature");
                if !signature.exists() {
                    signature = part.get("thought_signature");
                }
                let has_signature = signature.exists() && !signature.bytes().is_empty();
                if has_signature && !(text.exists() || call.exists() || data.exists()) {
                    continue;
                }
                if text.exists() {
                    set_role(&mut t);
                    let path = if part.get("thought").bool() {
                        "choices.0.delta.reasoning_content"
                    } else {
                        "choices.0.delta.content"
                    };
                    gj::set_str(&mut t, path, text.bytes());
                } else if call.exists() {
                    self.saw_tool_call.insert(index, true);
                    let counter = self.function_index.entry(index).or_default();
                    let mut call_index = *counter;
                    *counter += 1;
                    let calls = gj::get(&t, "choices.0.delta.tool_calls");
                    if calls.exists() && calls.is_array() {
                        call_index = calls.array().len() as i64;
                    } else {
                        gj::set_raw(&mut t, "choices.0.delta.tool_calls", b"[]");
                    }
                    let name = restore_sanitized_tool_name(self.names.as_ref(), &call.get("name").bytes());
                    let mut item =
                        br#"{"id":"","index":0,"type":"function","function":{"name":"","arguments":""}}"#.to_vec();
                    gj::set_str(&mut item, "id", function_call_id(&name));
                    gj::set_int(&mut item, "index", call_index);
                    gj::set_str(&mut item, "function.name", &name);
                    let args = call.get("args");
                    if args.exists() {
                        gj::set_str(&mut item, "function.arguments", &args.raw);
                    }
                    set_role(&mut t);
                    gj::set_raw(&mut t, "choices.0.delta.tool_calls.-1", item);
                } else if data.exists() {
                    let Some(url) = image_url(&data) else {
                        continue;
                    };
                    let images = gj::get(&t, "choices.0.delta.images");
                    if !images.exists() || !images.is_array() {
                        gj::set_raw(&mut t, "choices.0.delta.images", b"[]");
                    }
                    let count = gj::get(&t, "choices.0.delta.images").array().len();
                    set_role(&mut t);
                    gj::set_raw(&mut t, "choices.0.delta.images.-1", image_payload(count, &url));
                }
            }
        }
        let upstream = self.finish.get(&index).cloned().unwrap_or_default();
        if !upstream.is_empty() && has_usage {
            let reason = if self.saw_tool_call.get(&index).copied().unwrap_or(false) {
                "tool_calls"
            } else if upstream == b"MAX_TOKENS" {
                "max_tokens"
            } else {
                "stop"
            };
            gj::set_str(&mut t, "choices.0.finish_reason", reason);
            gj::set_str(&mut t, "choices.0.native_finish_reason", go_lower(&upstream));
        }
        t
    }
}
