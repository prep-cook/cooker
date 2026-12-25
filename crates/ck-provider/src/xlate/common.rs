//! Shared translator helpers: internal/translator/common and the translator-facing parts
//! of internal/util. Strings are bytes, as in Go.

use crate::json::{self as gj, Kind, Res};
pub(crate) use crate::schema::{SCHEMA_MAP_KEYWORDS, SCHEMA_VALUE_KEYWORDS, has_unsupported_unicode_property_escape};
use ck_config::gostr::GoStr;
use rand::Rng;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

mod claude_messages;
mod claude_sse;
mod rfc3339;
mod tool_alignment;
mod tool_names;
mod tool_schema;
mod user_turns;

pub use claude_messages::{
    ClaudeMessages, attach_cache_control, attach_message_cache_control, attach_tool_message_cache_control,
};
pub use claude_sse::claude_messages_json_to_sse;
pub use rfc3339::{format_rfc3339_utc, parse_rfc3339_unix};
pub use tool_alignment::{
    align_claude_tool_results, align_openai_tool_call_messages, align_openai_tool_call_messages_with,
};
pub(crate) use tool_names::canonical_tool_name;
pub use tool_names::{
    map_tool_name, restore_sanitized_tool_name, sanitize_function_name, sanitized_tool_name_map,
    tool_name_map_from_claude_request,
};
pub use tool_schema::{
    claude_structured_output_instruction, generate_claude_tool_call_id, normalize_claude_tool_input_schema, sanitize,
    sanitize_claude_function_name, sanitize_claude_tool_id,
};
pub use user_turns::{
    UserRun, UserTurnDrops, gemini_part_is_sendable, interactions_attachment_type, is_http_url,
    is_interactions_instruction_step,
};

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

/// Trimmed, lowercased text for comparisons (strings.ToLower(strings.TrimSpace(x))).
pub fn norm(r: &Res<'_>) -> String {
    r.str().trim().go_lower()
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

pub fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

// ---------------------------------------------------------------------------------------
// Claude user ID (common/claude_user_id.go)

pub fn derive_claude_user_id(raw: &[u8]) -> Vec<u8> {
    let root = gj::parse(raw);
    for path in ["metadata.user_id", "user"] {
        let v = root.get(path);
        if v.kind == Kind::String && !trim_space(&v.s).is_empty() {
            return v.s.to_vec();
        }
    }
    let mut seed: Vec<u8> = vec![];
    let write = |seed: &mut Vec<u8>, prefix: &str, value: &[u8]| {
        seed.extend_from_slice(prefix.as_bytes());
        seed.extend_from_slice(value);
    };
    let v = root.get("prompt_cache_key");
    if v.exists() && !trim_space(&v.bytes()).is_empty() {
        write(&mut seed, "prompt_cache_key:", trim_space(&v.bytes()));
    }
    if seed.is_empty() {
        for path in ["session_id", "sessionId"] {
            let v = root.get(path);
            if v.exists() && !trim_space(&v.bytes()).is_empty() {
                write(&mut seed, "session_id:", trim_space(&v.bytes()));
                break;
            }
        }
    }
    if seed.is_empty() {
        let conversation = root.get("conversation");
        let id = conversation.get("id").bytes();
        if !trim_space(&id).is_empty() {
            write(&mut seed, "conversation_id:", trim_space(&id));
        } else if conversation.kind == Kind::String {
            let text = conversation.bytes();
            if !trim_space(&text).is_empty() {
                write(&mut seed, "conversation_id:", trim_space(&text));
            }
        } else {
            let v = root.get("conversation_id");
            if v.exists() && !trim_space(&v.bytes()).is_empty() {
                write(&mut seed, "conversation_id:", trim_space(&v.bytes()));
            }
        }
    }
    if seed.is_empty() {
        let content = first_stable_request_content(&root);
        if !content.is_empty() {
            write(&mut seed, "content:", &content);
        }
    }
    if seed.is_empty() {
        let v = root.get("model");
        if v.exists() && !trim_space(&v.bytes()).is_empty() {
            write(&mut seed, "model:", trim_space(&v.bytes()));
        }
        for path in ["instructions", "system", "systemInstruction", "system_instruction"] {
            let v = root.get(path);
            if v.exists() {
                write(&mut seed, &format!(";{path}:"), &v.bytes());
            }
        }
    }
    if seed.is_empty() {
        return b"unknown".to_vec();
    }
    hex(&Sha256::digest(&seed)).into_bytes()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn joined_texts(content: &Res<'_>, accept: impl Fn(&Res<'_>) -> bool) -> Vec<u8> {
    if content.kind == Kind::String {
        return trim_space(&content.bytes()).to_vec();
    }
    if !content.is_array() {
        return vec![];
    }
    let mut texts: Vec<Vec<u8>> = vec![];
    content.each(|_, part| {
        if accept(&part) {
            let text = part.get("text");
            if text.exists() {
                let value = trim_space(&text.bytes()).to_vec();
                if !value.is_empty() {
                    texts.push(value);
                }
            }
        }
        true
    });
    trim_space(&texts.join(&b'\n')).to_vec()
}

fn first_stable_request_content(root: &Res<'_>) -> Vec<u8> {
    let messages = root.get("messages");
    if messages.is_array() {
        let mut content = vec![];
        messages.each(|_, message| {
            if norm(&message.get("role")) == "user" {
                content = joined_texts(&message.get("content"), |p| p.get("type").str() == "text");
                if !content.is_empty() {
                    return false;
                }
            }
            true
        });
        if !content.is_empty() {
            return content;
        }
    }
    let input = root.get("input");
    if input.exists() {
        if input.kind == Kind::String {
            let text = trim_space(&input.bytes()).to_vec();
            if !text.is_empty() {
                return text;
            }
        } else if input.is_array() {
            let mut content = vec![];
            input.each(|_, item| {
                if is_responses_user_item(&item) {
                    content = joined_texts(&item.get("content"), |p| {
                        matches!(&*p.get("type").str(), "input_text" | "output_text" | "text")
                    });
                    if !content.is_empty() {
                        return false;
                    }
                }
                true
            });
            if !content.is_empty() {
                return content;
            }
        }
    }
    let contents = root.get("contents");
    if contents.is_array() {
        let mut content = vec![];
        contents.each(|_, item| {
            let role = norm(&item.get("role"));
            if role.is_empty() || role == "user" {
                let parts = item.get("parts");
                if parts.is_array() {
                    let mut texts: Vec<Vec<u8>> = vec![];
                    parts.each(|_, part| {
                        if is_gemini_thought_part(&part) {
                            return true;
                        }
                        let text = part.get("text");
                        if text.exists() {
                            let value = trim_space(&text.bytes()).to_vec();
                            if !value.is_empty() {
                                texts.push(value);
                            }
                        }
                        true
                    });
                    if !texts.is_empty() {
                        content = texts.join(&b'\n');
                        return false;
                    }
                }
            }
            true
        });
        if !content.is_empty() {
            return content;
        }
    }
    vec![]
}

fn is_responses_user_item(item: &Res<'_>) -> bool {
    match norm(&item.get("role")).as_str() {
        "user" => true,
        "system" | "developer" | "assistant" => false,
        _ => norm(&item.get("type")) == "message",
    }
}

pub fn is_gemini_thought_part(part: &Res<'_>) -> bool {
    part.get("thought").bool()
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

/// util.FixJSON: converts single-quoted strings to double-quoted ones. Go walks `[]rune`,
/// so invalid bytes come out as U+FFFD.
pub fn fix_json(input: &[u8]) -> Vec<u8> {
    let runes: Vec<char> = go_runes(input).collect();
    let mut out = Vec::with_capacity(input.len());
    let mut buf = [0; 4];
    let mut put = |out: &mut Vec<u8>, c: char| out.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
    let (mut in_double, mut in_single, mut escaped) = (false, false, false);
    let mut i = 0;
    while i < runes.len() {
        let r = runes[i];
        if in_double {
            put(&mut out, r);
            if escaped {
                escaped = false;
            } else if r == '\\' {
                escaped = true;
            } else if r == '"' {
                in_double = false;
            }
        } else if in_single {
            if escaped {
                escaped = false;
                match r {
                    'n' | 'r' | 't' | 'b' | 'f' | '/' | '"' => {
                        out.push(b'\\');
                        put(&mut out, r);
                    }
                    '\\' => out.extend_from_slice(b"\\\\"),
                    '\'' => out.push(b'\''),
                    'u' => {
                        out.extend_from_slice(b"\\u");
                        for _ in 0..4 {
                            match runes.get(i + 1) {
                                Some(&p) if p.is_ascii_hexdigit() => {
                                    put(&mut out, p);
                                    i += 1;
                                }
                                _ => break,
                            }
                        }
                    }
                    _ => {
                        out.push(b'\\');
                        put(&mut out, r);
                    }
                }
            } else if r == '\\' {
                escaped = true;
            } else if r == '\'' {
                out.push(b'"');
                in_single = false;
            } else if r == '"' {
                out.extend_from_slice(b"\\\"");
            } else {
                put(&mut out, r);
            }
        } else if r == '"' {
            in_double = true;
            put(&mut out, r);
        } else if r == '\'' {
            in_single = true;
            out.push(b'"');
        } else {
            put(&mut out, r);
        }
        i += 1;
    }
    if in_single {
        out.push(b'"');
    }
    out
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
