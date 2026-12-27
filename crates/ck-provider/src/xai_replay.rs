//! Stateless Grok reasoning replay (internal/runtime/executor/xai_reasoning_replay.go,
//! internal/cache/xai_reasoning_replay_cache.go and the codex_executor_reasoning.go
//! helpers it reuses).
//!
//! Grok returns encrypted reasoning that clients without server-side state drop from the
//! next turn. After a completed response the executor caches the replayable output items
//! (reasoning, assistant message, tool calls) per (model, session), and the next request
//! of that session gets the items its input lacks inserted before the matching turn.

use std::collections::{HashMap, HashSet};

use crate::format::Format;
use crate::gostr::GoStr;
use crate::json::{self as gj, Kind, Res};
use crate::thinking::parse_suffix;
use sha2::{Digest, Sha256};

use crate::meta_codex::go_trim_space;
use crate::xai_shape::Inbound;

/// `xaiReasoningReplayScope`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReplayScope {
    pub model_name: String,
    pub session_key: String,
}

impl ReplayScope {
    pub(crate) fn valid(&self) -> bool {
        !self.model_name.trim().is_empty() && !self.session_key.trim().is_empty()
    }
}

pub(crate) use crate::xai_replay_store::{Reservation, Store};

/// `strings.TrimSpace(r.String())`.
fn text(r: &Res<'_>) -> String {
    String::from_utf8_lossy(go_trim_space(&r.bytes())).into_owned()
}

/// `xaiReasoningReplayScopeFromRequest`: Claude and OpenAI Responses clients only.
pub(crate) fn scope(inbound: &Inbound<'_>, body: &[u8]) -> ReplayScope {
    if !matches!(inbound.source, Format::Claude | Format::OpenAIResponse) {
        return ReplayScope::default();
    }
    ReplayScope {
        model_name: parse_suffix(inbound.model).model_name,
        session_key: crate::xai_replay_key::key(inbound, body),
    }
}

/// `applyXAIReasoningReplayCacheRequired` after the scope is known.
pub(crate) fn apply(store: &Store, scope: &ReplayScope, body: Vec<u8>) -> Vec<u8> {
    if !scope.valid() {
        return body;
    }
    let Some(items) = store.get(scope) else {
        return body;
    };
    let items = filter_for_input(&body, items);
    if items.is_empty() {
        return body;
    }
    insert_items(&body, &items).unwrap_or(body)
}

/// `clearXAIReasoningReplayAfterCompaction`.
pub(crate) fn clear(store: &Store, scope: &ReplayScope) {
    if scope.valid() {
        store.delete(scope);
    }
}

// --- request side (filterXAIReasoningReplayItemsForInput, insertCodexReasoningReplayItems) -

/// `util.SanitizeClaudeToolID` for a non-empty id: every rune outside `[A-Za-z0-9_-]`
/// (an invalid byte counts as one rune) becomes `_`.
fn sanitize_tool_id(id: &str) -> String {
    let bytes = id.as_bytes();
    let mut out = String::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let (c, n) = gj::decode_rune(&bytes[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => out.push(c),
            _ => out.push('_'),
        }
        i += n.max(1);
    }
    out
}

/// `shortenCodexReplayCallIDIfNeeded`.
fn shorten_call_id(id: String) -> String {
    const LIMIT: usize = 64;
    if id.len() <= LIMIT {
        return id;
    }
    let digest = Sha256::digest(id.as_bytes());
    let suffix: String = std::iter::once('_')
        .chain(
            digest[..8]
                .iter()
                .flat_map(|b| format!("{b:02x}").chars().collect::<Vec<_>>()),
        )
        .collect();
    format!("{}{suffix}", &id[..LIMIT - suffix.len()])
}

/// `codexReplayComparableCallIDs`: the id and its Claude-visible form.
fn comparable_call_ids(call_id: &str) -> Vec<String> {
    let call_id = call_id.trim();
    if call_id.is_empty() {
        return vec![];
    }
    let visible = shorten_call_id(sanitize_tool_id(call_id));
    if visible.is_empty() || visible == call_id {
        vec![call_id.to_owned()]
    } else {
        vec![call_id.to_owned(), visible]
    }
}

/// `codexReplayToolCallKeys`.
fn tool_call_keys(item: &Res<'_>) -> Vec<String> {
    let item_type = text(&item.get("type"));
    if item_type != "function_call" && item_type != "custom_tool_call" {
        return vec![];
    }
    comparable_call_ids(&item.get("call_id").str())
        .into_iter()
        .map(|id| format!("{item_type}:{id}"))
        .collect()
}

/// One part of an assistant message, for equality (`xaiAssistantMessagePart`).
fn message_parts(content: &Res<'_>) -> Option<Vec<(String, Vec<u8>)>> {
    if content.kind == Kind::String {
        return Some(vec![("output_text".into(), content.bytes().into_owned())]);
    }
    if !content.is_array() {
        return None;
    }
    let mut parts = vec![];
    for part in content.array() {
        let part_type = text(&part.get("type"));
        let field = match part_type.as_str() {
            "output_text" => "text",
            "refusal" => "refusal",
            _ => return None,
        };
        let value = part.get(field);
        if value.kind != Kind::String {
            return None;
        }
        parts.push((part_type, value.bytes().into_owned()));
    }
    (!parts.is_empty()).then_some(parts)
}

fn message_content_equal(left: &Res<'_>, right: &Res<'_>) -> bool {
    match (message_parts(left), message_parts(right)) {
        (Some(l), Some(r)) => l == r,
        _ => false,
    }
}

fn is_assistant(item: &Res<'_>) -> bool {
    text(&item.get("role")).go_eq_fold("assistant")
}

/// `filterXAIReasoningReplayItemsForInput`: the cached items the input still lacks.
fn filter_for_input(body: &[u8], items: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let input = gj::get(body, "input");
    if !input.is_array() {
        return vec![];
    }
    let input_items = input.array();
    let last_assistant = input_items.iter().rev().find(|item| {
        let t = text(&item.get("type"));
        (t.is_empty() || t == "message") && is_assistant(item)
    });
    let parsed: Vec<Res<'_>> = items.iter().map(|i| gj::parse(i)).collect();
    let cached_assistant = parsed
        .iter()
        .find(|item| text(&item.get("type")) == "message" && is_assistant(item));
    let message_matches = match (last_assistant, cached_assistant) {
        (Some(last), Some(cached)) => {
            if !message_content_equal(&last.get("content"), &cached.get("content")) {
                // Ambiguous history: the client's last assistant turn is not ours.
                return vec![];
            }
            true
        }
        _ => false,
    };
    let mut existing_calls = HashSet::new();
    let mut existing_outputs = HashSet::new();
    for item in &input_items {
        let item_type = text(&item.get("type"));
        if item_type == "function_call_output" || item_type == "custom_tool_call_output" {
            existing_outputs.extend(comparable_call_ids(&item.get("call_id").str()));
        }
        existing_calls.extend(tool_call_keys(item));
    }
    let mut filtered = vec![];
    for (item, r) in items.iter().zip(&parsed) {
        match text(&r.get("type")).as_str() {
            "reasoning" => {
                let encrypted = r.get("encrypted_content").bytes();
                let present = !encrypted.is_empty()
                    && input_items.iter().any(|i| {
                        let e = i.get("encrypted_content");
                        text(&i.get("type")) == "reasoning" && e.kind == Kind::String && *e.bytes() == *encrypted
                    });
                if present {
                    continue;
                }
            }
            "message" => {
                if message_matches {
                    continue;
                }
            }
            "function_call" | "custom_tool_call" => {
                let keys = tool_call_keys(r);
                if keys.is_empty() || keys.iter().any(|k| existing_calls.contains(k)) {
                    continue;
                }
                if !comparable_call_ids(&r.get("call_id").str())
                    .iter()
                    .any(|id| existing_outputs.contains(id))
                {
                    continue;
                }
                existing_calls.extend(keys);
            }
            _ => continue,
        }
        filtered.push(item.clone());
    }
    filtered
}

/// `codexReplayMessageRole`.
fn message_role(item: &Res<'_>) -> Option<String> {
    let item_type = text(&item.get("type"));
    let role = text(&item.get("role")).go_lower();
    (!role.is_empty() && (item_type.is_empty() || item_type == "message")).then_some(role)
}

fn is_call_output(item: &Res<'_>) -> bool {
    matches!(
        text(&item.get("type")).as_str(),
        "function_call_output" | "custom_tool_call_output"
    )
}

/// `codexReasoningReplayInsertIndex`.
fn insert_index(input: &[Res<'_>], replay: &[Res<'_>]) -> usize {
    let mut replay_ids = HashSet::new();
    for item in replay {
        if matches!(text(&item.get("type")).as_str(), "function_call" | "custom_tool_call") {
            replay_ids.extend(comparable_call_ids(&item.get("call_id").str()));
        }
    }
    if !replay_ids.is_empty()
        && let Some(index) = input.iter().position(|item| {
            let call_id = text(&item.get("call_id"));
            is_call_output(item) && (call_id.is_empty() || replay_ids.contains(&call_id))
        })
    {
        return index;
    }
    if let Some(index) = input
        .iter()
        .rposition(|item| message_role(item).as_deref() == Some("assistant"))
    {
        return index;
    }
    input
        .iter()
        .position(|item| !matches!(message_role(item).as_deref(), Some("developer" | "system")))
        .unwrap_or(input.len())
}

/// `codexAlignReasoningReplayToolCallIDs`: replayed calls take the call id their output
/// carries in the input.
fn align_call_ids(input: &[Res<'_>], replay: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut outputs: HashMap<String, String> = HashMap::new();
    for item in input.iter().filter(|i| is_call_output(i)) {
        let call_id = text(&item.get("call_id"));
        if call_id.is_empty() {
            continue;
        }
        for candidate in comparable_call_ids(&call_id) {
            outputs.insert(candidate, call_id.clone());
        }
    }
    if outputs.is_empty() {
        return replay.to_vec();
    }
    replay
        .iter()
        .map(|item| {
            let r = gj::parse(item);
            if !matches!(text(&r.get("type")).as_str(), "function_call" | "custom_tool_call") {
                return item.clone();
            }
            let call_id = text(&r.get("call_id"));
            let output = comparable_call_ids(&call_id)
                .into_iter()
                .find_map(|c| outputs.get(&c).filter(|v| !v.is_empty()).cloned());
            match output {
                Some(output) if output != call_id => {
                    gj::try_set_str(item, "call_id", output).unwrap_or_else(|_| item.clone())
                }
                _ => item.clone(),
            }
        })
        .collect()
}

/// `insertCodexReasoningReplayItems`.
fn insert_items(body: &[u8], replay: &[Vec<u8>]) -> Option<Vec<u8>> {
    let input = gj::get(body, "input");
    if !input.is_array() || replay.is_empty() {
        return None;
    }
    let input_items = input.array();
    let parsed: Vec<Res<'_>> = replay.iter().map(|i| gj::parse(i)).collect();
    let index = insert_index(&input_items, &parsed);
    let replay = align_call_ids(&input_items, replay);
    let mut items: Vec<&[u8]> = Vec::with_capacity(input_items.len() + replay.len());
    for (i, item) in input_items.iter().enumerate() {
        if i == index {
            items.extend(replay.iter().map(Vec::as_slice));
        }
        items.push(item.raw());
    }
    if index == input_items.len() {
        items.extend(replay.iter().map(Vec::as_slice));
    }
    let mut raw = b"[".to_vec();
    raw.extend_from_slice(&items.join(&b","[..]));
    raw.push(b']');
    gj::try_set_raw(body, "input", raw).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_call_ids_shorten_like_go() {
        // 70 sanitized characters: 47-byte prefix plus `_` and 16 hex digits.
        let id = "call.".to_owned() + &"x".repeat(65);
        let ids = comparable_call_ids(&id);
        assert_eq!(ids.len(), 2);
        assert_eq!(ids[1].len(), 64);
        assert!(ids[1].starts_with("call_xxx"));
        assert_eq!(comparable_call_ids("  call_1 "), vec!["call_1".to_owned()]);
    }
}
