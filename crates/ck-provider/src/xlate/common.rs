//! Shared translator helpers: internal/translator/common and the translator-facing parts
//! of internal/util. Strings are bytes, as in Go.

use crate::json::{self as gj, Kind, Res};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

mod rfc3339;
mod tool_alignment;
mod tool_names;
mod tool_schema;
mod user_turns;

pub use rfc3339::{parse_rfc3339_strict, parse_rfc3339_unix};
pub use tool_alignment::align_claude_tool_results;
pub use tool_names::{restore_sanitized_tool_name, sanitize_function_name, sanitized_tool_name_map};
pub use tool_schema::sanitize_claude_tool_id;
pub use user_turns::{UserRun, UserTurnDrops, gemini_part_is_sendable};

/// strings.TrimSpace on bytes: Unicode whitespace from both ends; invalid UTF-8 is not
/// whitespace.
pub fn trim_space(s: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < s.len() {
        match gj::decode_rune(&s[start..]) {
            (Some(c), n) if c.is_whitespace() => start += n,
            _ => break,
        }
    }
    let mut end = s.len();
    while end > start {
        let tail = &s[start..end];
        let from = tail.len().saturating_sub(4);
        let Some(i) = (from..tail.len()).rev().find(|&i| tail[i] & 0xC0 != 0x80) else {
            break;
        };
        match gj::decode_rune(&tail[i..]) {
            (Some(c), n) if i + n == tail.len() && c.is_whitespace() => end = start + i,
            _ => break,
        }
    }
    &s[start..end]
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------------------
// Request model (common/request.go)

/// `event: <event>\ndata: <payload>\n\n` (common.SSEEventData).
pub fn sse_event(event: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(event.len() + payload.len() + 16);
    out.extend_from_slice(b"event: ");
    out.extend_from_slice(event.as_bytes());
    out.extend_from_slice(b"\ndata: ");
    out.extend_from_slice(payload);
    out.extend_from_slice(b"\n\n");
    out
}

/// common.RequestModelName: the first non-blank `model` or `request.model` string.
pub fn request_model_name(original: &[u8], request: &[u8]) -> Vec<u8> {
    for raw in [original, request] {
        if raw.is_empty() || !gj::valid(raw) {
            continue;
        }
        let root = gj::parse(raw);
        for path in ["model", "request.model"] {
            let model = root.get(path);
            if model.kind == Kind::String && !trim_space(&model.s).is_empty() {
                return model.s.to_vec();
            }
        }
    }
    vec![]
}

// ---------------------------------------------------------------------------------------
// Go string helpers on bytes

/// strings.TrimLeftFunc(s, unicode.IsSpace).
pub fn trim_left_space(s: &[u8]) -> &[u8] {
    let mut start = 0;
    while start < s.len() {
        match gj::decode_rune(&s[start..]) {
            (Some(c), n) if c.is_whitespace() => start += n,
            _ => break,
        }
    }
    &s[start..]
}

/// Each rune of `s` as Go's `range` and `[]rune` see it: invalid bytes are U+FFFD, one
/// per byte.
pub fn go_runes(s: &[u8]) -> impl Iterator<Item = char> + '_ {
    let mut i = 0;
    std::iter::from_fn(move || {
        if i >= s.len() {
            return None;
        }
        let (c, n) = gj::decode_rune(&s[i..]);
        i += n.max(1);
        Some(c.unwrap_or(char::REPLACEMENT_CHARACTER))
    })
}

/// strings.ToLower: Go's simple case mapping, and invalid bytes become U+FFFD once any
/// rune is not ASCII.
pub fn go_lower(s: &[u8]) -> Vec<u8> {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0; 4];
    for c in go_runes(s) {
        out.extend_from_slice(crate::gostr::to_lower_rune(c).encode_utf8(&mut buf).as_bytes());
    }
    out
}

/// util.IsClaudeCodeAttributionSystemText: Claude Code's billing header line.
pub fn is_claude_code_attribution_text(text: &[u8]) -> bool {
    trim_left_space(text).starts_with(b"x-anthropic-billing-header:")
}

/// thinking.GetThinkingText on bytes: `text`, then `thinking` as a string or an object
/// holding `text` or `thinking`.
// ponytail: crate::thinking::get_thinking_text takes a UTF-8 gjson value; this keeps
// Go's byte handling for translator inputs.
pub fn thinking_text(part: &Res<'_>) -> Vec<u8> {
    let text = part.get("text");
    if text.kind == Kind::String {
        return text.s.to_vec();
    }
    let thinking = part.get("thinking");
    if thinking.kind == Kind::String {
        return thinking.s.to_vec();
    }
    if thinking.is_object() {
        for key in ["text", "thinking"] {
            let inner = thinking.get(key);
            if inner.kind == Kind::String {
                return inner.s.to_vec();
            }
        }
    }
    vec![]
}

// ---------------------------------------------------------------------------------------
// Claude system text (common/claude_system.go)

/// `<system-reminder>\n{text}\n</system-reminder>` (common.SystemReminderText).
pub fn system_reminder_text(text: &[u8]) -> Vec<u8> {
    [&b"<system-reminder>\n"[..], text, b"\n</system-reminder>"].concat()
}

/// common.ClaudeMessageSystemReminderText: a Claude `system`-role message's text parts
/// (attribution lines dropped) joined with newlines and wrapped as a reminder.
pub fn claude_message_system_reminder_text(content: &Res<'_>) -> Option<Vec<u8>> {
    let mut parts: Vec<Vec<u8>> = vec![];
    let mut keep = |text: Vec<u8>| {
        if !text.is_empty() && !is_claude_code_attribution_text(&text) {
            parts.push(text);
        }
    };
    if content.kind == Kind::String {
        keep(content.s.to_vec());
    } else if content.is_array() {
        content.each(|_, item| {
            if item.get("type").bytes().as_ref() == b"text" {
                keep(item.get("text").bytes().into_owned());
            }
            true
        });
    }
    let text = parts.join(&b'\n');
    (!parts.is_empty() && !trim_space(&text).is_empty()).then(|| system_reminder_text(&text))
}

/// filepath.Ext: the suffix from the last dot of the final path element.
pub(crate) fn file_ext(name: &[u8]) -> &[u8] {
    for i in (0..name.len()).rev() {
        match name[i] {
            b'/' => break,
            b'.' => return &name[i..],
            _ => {}
        }
    }
    b""
}

/// common.NormalizeOpenAIFileData: the MIME type and base64 payload of OpenAI file
/// content, from a `data:` URL or (for raw base64) the filename's extension.
pub fn normalize_openai_file_data(filename: &[u8], fallback: &[u8], data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    if data.is_empty() {
        return None;
    }
    let mut fallback = fallback.to_vec();
    if fallback.is_empty() {
        let ext = file_ext(filename);
        let ext = go_lower(ext.strip_prefix(b".").unwrap_or(ext));
        fallback = crate::xlate::mime::mime_type(&ext)
            .unwrap_or_default()
            .as_bytes()
            .to_vec();
    }
    if data.len() < 5 || !data[..5].eq_ignore_ascii_case(b"data:") {
        return (!fallback.is_empty()).then(|| (fallback, data.to_vec()));
    }
    let rest = &data[5..];
    let comma = rest.iter().position(|&c| c == b',')?;
    let (metadata, payload) = (&rest[..comma], &rest[comma + 1..]);
    if payload.is_empty() {
        return None;
    }
    let mut fields = metadata.split(|&c| c == b';');
    let mime = trim_space(fields.next().unwrap_or_default());
    if mime.is_empty() {
        return None;
    }
    use crate::gostr::GoStr;
    fields
        .any(|f| String::from_utf8_lossy(trim_space(f)).go_eq_fold("base64"))
        .then(|| (mime.to_vec(), payload.to_vec()))
}

/// strings.ToUpper (Go's simple case mapping; invalid bytes become U+FFFD once any rune
/// is not ASCII).
pub fn go_upper(s: &[u8]) -> Vec<u8> {
    if s.is_ascii() {
        return s.to_ascii_uppercase();
    }
    let mut out = Vec::with_capacity(s.len());
    let mut buf = [0; 4];
    for c in go_runes(s) {
        out.extend_from_slice(crate::gostr::to_upper_rune(c).encode_utf8(&mut buf).as_bytes());
    }
    out
}

#[cfg(test)]
mod tests;
