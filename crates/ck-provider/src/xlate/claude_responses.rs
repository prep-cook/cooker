//! OpenAI Responses request -> Claude Messages request, plus the tool naming and web
//! search mapping shared with the response side
//! (internal/translator/claude/openai/responses: *_request.go, *_tool_names.go,
//! *_web_search.go).

use crate::json::{self as gj, Kind, Res};
pub(crate) use crate::xlate::antigravity_support::claude_responses::*;
use crate::xlate::{
    claude_chat_request::{apply_effort, text_part},
    common::{self, trim_space},
    thinking,
};
use ck_config::gostr::GoStr;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

mod content;
mod history;
mod pairing;
mod request_tools;
mod tool_calls;
mod tools;

use content::*;
use history::*;
use pairing::*;
use request_tools::*;
use tool_calls::*;
pub(crate) use tool_calls::{TOOL_SEARCH_ID_PREFIX, split_qualified_call, web_search_call_id};
use tools::*;
pub(crate) use tools::{Descriptor, ToolNames, tool_descriptors, tool_name, tool_winners};

pub(crate) const REDACTED_THINKING_PREFIX: &[u8] = b"claude-redacted-thinking:";
const WEB_SEARCH_ID_PREFIX: &[u8] = b"ws_";
const SERVER_TOOL_ID_PREFIX: &[u8] = b"srvtoolu_";

/// signature.CompatibleSignatureForProvider(Claude, raw). Signatures are base64 text, so
/// bytes that are not UTF-8 are never compatible.
fn compatible_claude_signature(raw: &[u8]) -> Option<Vec<u8>> {
    let raw = std::str::from_utf8(raw).ok()?;
    crate::signature::compatible_signature_for_provider(crate::signature::Provider::Claude, raw).map(String::into_bytes)
}

/// Refuses a request whose user turn is left empty by file or audio parts Claude cannot
/// receive (f51624aa).
/// `tool_search` is `upstream.claude.tool-search` as pinned for the request: with it,
/// Codex client tool_search (`{"type":"tool_search","execution":"client"}`) becomes a
/// Claude tool and its history a tool_use/tool_result pair (claude_openai-responses_
/// tool_search.go); without it the translation predates tool_search support.
pub(crate) fn convert(
    model: &str,
    input: &[u8],
    stream: bool,
    preserve_thinking: bool,
    tool_search: bool,
) -> Result<Vec<u8>, crate::xlate::Error> {
    let raw = normalize_codex_agent_messages(input);
    let user_id = common::derive_claude_user_id(&raw);
    let root = gj::parse(&raw);
    let mut out = request_head(&root, model, stream, &user_id);
    let input_items = root.get("input");
    let system = system_blocks(&root, &input_items);

    let descriptors = tool_descriptors(&root, tool_search);
    let winners = tool_winners(&descriptors);
    let names = ToolNames::with_descriptors(&root, &descriptors, &winners);
    // Native tool search declares discovered tools as deferred and replays search
    // results as tool_reference blocks, which keeps the cached prefix.
    let native = client_search_wins(&descriptors);
    let (messages, drops) = replay_history(
        &input_items,
        &names,
        &descriptors,
        &winners,
        native,
        tool_search,
        preserve_thinking,
    );
    let messages = finish_messages(messages, model, preserve_thinking, !system.is_empty());
    gj::set_items(&mut out, "messages", &messages);
    if !system.is_empty() {
        gj::set_raw(&mut out, "system", gj::join(&system));
    }

    let (tools, included) = claude_tools(&descriptors, &winners, &names, native);
    let name_map = tool_name_map(&descriptors, &winners, &included);
    if !tools.is_empty() {
        gj::set_raw(&mut out, "tools", gj::join(&tools));
    }
    set_tool_choice(&mut out, &root.get("tool_choice"), &names, &name_map, &included);
    let out = thinking::apply_translated_summary_to_claude(out, &raw, "openai-response", model);
    drops.result().map(|()| out)
}

/// The Claude request before its messages, system and tools.
fn request_head(root: &Res<'_>, model: &str, stream: bool, user_id: &[u8]) -> Vec<u8> {
    let mut out = br#"{"model":"","max_tokens":32000,"messages":[],"metadata":{}}"#.to_vec();
    gj::set_str(&mut out, "metadata.user_id", user_id);
    gj::set_int(&mut out, "max_tokens", default_max_tokens(model));
    apply_effort(&mut out, &root.get("reasoning.effort"), model);
    gj::set_str(&mut out, "model", model);
    let max_output = root.get("max_output_tokens");
    if max_output.exists() && max_output.kind != Kind::Null {
        let mut val = max_output.int();
        let limit = max_completion_tokens(model);
        if limit > 0 && val > limit {
            val = limit;
        }
        gj::set_int(&mut out, "max_tokens", val);
    }
    gj::set_bool(&mut out, "stream", stream);
    let tier = root.get("service_tier");
    if tier.kind == Kind::String && &*tier.s == b"priority" {
        gj::set_str(&mut out, "speed", "fast");
    }
    out
}

fn append_system(system: &mut Vec<Vec<u8>>, text: &[u8], cache: Option<&Res<'_>>) {
    if text.is_empty() {
        return;
    }
    let mut block = text_part(text);
    if let Some(source) = cache.filter(|s| s.exists()) {
        block = common::attach_cache_control(block, source);
    }
    system.push(block);
}

/// The `system` blocks: instructions, system and developer items, then the structured
/// output instruction.
fn system_blocks(root: &Res<'_>, input_items: &Res<'_>) -> Vec<Vec<u8>> {
    let mut system: Vec<Vec<u8>> = vec![];
    let instructions = root.get("instructions");
    if instructions.kind == Kind::String {
        append_system(&mut system, &instructions.s, None);
    }
    if input_items.is_array() {
        input_items.each(|_, item| {
            if !is_system_role(&item.get("role")) {
                return true;
            }
            let start = system.len();
            let content = item.get("content");
            if content.kind == Kind::String {
                append_system(&mut system, &content.s, None);
            } else if content.is_array() {
                content.each(|_, part| {
                    match &*part.get("type").bytes() {
                        b"input_text" | b"output_text" | b"text" => {
                            append_system(&mut system, &part.get("text").bytes(), Some(&part))
                        }
                        _ => {
                            let kind = trim_space(&part.get("type").bytes()).to_vec();
                            if !kind.is_empty() {
                                let mut block = br#"{"type":""}"#.to_vec();
                                gj::set_str(&mut block, "type", kind);
                                system.push(block);
                            }
                        }
                    }
                    true
                });
            }
            if item.get("cache_control").exists()
                && system.len() > start
                && let Some(last) = system.last_mut()
                && !gj::get(last, "cache_control").exists()
            {
                *last = common::attach_cache_control(std::mem::take(last), &item);
            }
            true
        });
    }
    let mut format = root.get("text.format");
    if !format.exists() {
        format = root.get("response_format");
    }
    let instruction = common::claude_structured_output_instruction(&format);
    append_system(&mut system, &instruction, None);
    system
}

/// Repairs the replayed messages for what Claude accepts.
fn finish_messages(mut messages: Vec<Vec<u8>>, model: &str, preserve_thinking: bool, has_system: bool) -> Vec<Vec<u8>> {
    let had_messages = !messages.is_empty();
    if !preserve_thinking {
        strip_trailing_thinking(&mut messages);
    }
    messages = repair_tool_pairing(messages);
    if !preserve_thinking
        && rejects_assistant_prefill(model)
        && messages.last().is_some_and(|m| is_role(m, "assistant"))
    {
        messages.pop();
    }
    if messages.is_empty() && (has_system || had_messages) {
        messages.push(br#"{"role":"user","content":[{"type":"text","text":""}]}"#.to_vec());
    }
    messages
}

fn model_info_int(model: &str, key: &str) -> i64 {
    thinking::lookup_model_info(model, "claude")
        .and_then(|m| m.raw.get(key).and_then(serde_json::Value::as_i64))
        .unwrap_or(0)
}

fn max_completion_tokens(model: &str) -> i64 {
    model_info_int(model, "max_completion_tokens")
}

/// The `max_tokens` an OpenAI Chat or Responses request without one gets: the
/// registered model's output limit, except that Fable keeps its 64000 ceiling.
pub(crate) fn default_max_tokens(model: &str) -> i64 {
    let fable = model.trim().go_lower().contains("fable");
    let base = if fable { 64000 } else { 32000 };
    match max_completion_tokens(model) {
        limit if limit <= 0 || (fable && limit >= base) => base,
        limit => limit,
    }
}

fn is_system_role(role: &Res<'_>) -> bool {
    matches!(common::norm(role).as_str(), "system" | "developer")
}

fn is_role(message: &[u8], role: &str) -> bool {
    common::norm(&gj::get(message, "role")) == role
}

/// claudeModelRejectsAssistantPrefill: Fable, Opus, Sonnet and Haiku 5+ (Haiku since
/// 911f49cb) and Sonnet 4.6+, after any
/// provider namespace and `claude-` prefix. Eight-digit snapshot dates are not versions.
fn rejects_assistant_prefill(model: &str) -> bool {
    let model = model.trim().go_lower();
    let model = model.rsplit('/').next().unwrap_or_default();
    let model = model.strip_prefix("claude-").unwrap_or(model).replace('.', "-");
    let tokens: Vec<&str> = model.split('-').collect();
    if tokens[0] == "fable" {
        return true;
    }
    if tokens.len() < 2 || !matches!(tokens[0], "opus" | "sonnet" | "haiku") {
        return false;
    }
    let version = |token: &str| -> Option<u32> {
        (!token.is_empty() && token.len() < 8 && token.bytes().all(|b| b.is_ascii_digit()))
            .then(|| token.parse().ok())
            .flatten()
    };
    match version(tokens[1]) {
        Some(major) if major >= 5 => true,
        Some(4) => tokens[0] == "sonnet" && tokens.get(2).and_then(|t| version(t)).is_some_and(|minor| minor >= 6),
        _ => false,
    }
}
