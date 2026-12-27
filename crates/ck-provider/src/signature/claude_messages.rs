//! Claude Messages history sanitizing for a target provider (claude_messages_sanitize.go).

use std::borrow::Cow;

use super::{BlockKind, Provider, compatible_signature_for_provider_block};
use crate::json::{self, Res};

/// Returns `None` when the payload is unchanged. Untouched messages and blocks
/// are borrowed so only edited parts and the rebuilt document are copied.
pub fn sanitize_claude_messages_for_claude_upstream(payload: &[u8], preserve_thinking_blocks: bool) -> Option<Vec<u8>> {
    let messages = json::get(payload, "messages");
    if !messages.is_array() {
        return None;
    }
    let mut kept_messages: Vec<Cow<'_, [u8]>> = Vec::new();
    let mut modified = false;
    for message in messages.array() {
        let content = message.get("content");
        if !content.is_array() {
            kept_messages.push(message.raw.clone());
            continue;
        }
        let mut kept_parts: Vec<Cow<'_, [u8]>> = Vec::new();
        let mut message_modified = false;
        for part in content.array() {
            let part_type = part.get("type").bytes();
            if &*part_type == b"tool_use" {
                let (updated, changed) = strip_tool_use_signature_fields(&part);
                if changed {
                    message_modified = true;
                    kept_parts.push(Cow::Owned(updated));
                } else {
                    kept_parts.push(part.raw.clone());
                }
                continue;
            }
            if &*part_type != b"thinking" || preserve_thinking_blocks {
                kept_parts.push(part.raw.clone());
                continue;
            }
            let raw = part.get("signature").bytes();
            match compatible_signature_for_provider_block(Provider::Claude, &raw, BlockKind::ClaudeThinking) {
                Some(normalized) if normalized.as_bytes() == &*raw => kept_parts.push(part.raw.clone()),
                Some(normalized) => {
                    let mut updated = part.raw().to_vec();
                    json::set_str(&mut updated, "signature", &normalized);
                    kept_parts.push(Cow::Owned(updated));
                    message_modified = true;
                }
                None => message_modified = true,
            }
        }
        if message_modified {
            modified = true;
            if kept_parts.is_empty() {
                continue;
            }
            // sjson leaves the document unchanged when it cannot set the path.
            let updated = json::try_set_raw(message.raw(), "content", json::join(&kept_parts))
                .unwrap_or_else(|_| message.raw().to_vec());
            kept_messages.push(Cow::Owned(updated));
            continue;
        }
        kept_messages.push(message.raw.clone());
    }
    if !modified {
        return None;
    }
    let joined = json::join(&kept_messages);
    drop(kept_messages);
    let out = json::try_set_raw(payload, "messages", joined).unwrap_or_else(|_| payload.to_vec());
    Some(out)
}

const TOOL_USE_SIGNATURE_PATHS: [&str; 4] = [
    "signature",
    "thoughtSignature",
    "thought_signature",
    "extra_content.google.thought_signature",
];

fn strip_tool_use_signature_fields(part: &Res<'_>) -> (Vec<u8>, bool) {
    let mut updated = part.raw().to_vec();
    let mut changed = false;
    for path in TOOL_USE_SIGNATURE_PATHS.iter().copied().chain(["model"]) {
        if !json::get(&updated, path).exists() {
            continue;
        }
        json::delete(&mut updated, path);
        changed = true;
    }
    for path in ["extra_content.google", "extra_content"] {
        changed |= delete_empty_object(&mut updated, path);
    }
    (updated, changed)
}

/// `deleteEmptyJSONObjectPath`: true when an empty object at `path` was removed.
fn delete_empty_object(raw: &mut Vec<u8>, path: &str) -> bool {
    let value = json::get(raw, path);
    if !value.exists() || !value.is_object() || !value.map().is_empty() {
        return false;
    }
    json::try_delete(raw, path).map(|next| *raw = next).is_ok()
}
