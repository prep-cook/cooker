//! What the Codex backend requires of a Responses request (`ConvertOpenAIResponsesRequestToCodex`,
//! internal/translator/codex/openai/responses), applied by the executor to its own encoded
//! upload for every client protocol: `store` off, explicit parallel-tool control retained, encrypted reasoning
//! included, the sampling and limit members the backend refuses removed (the output cap
//! stays), the service tier normalized, prompt cache breakpoints stripped, system input as developer input, and the
//! preview web search tools under their current name.
//!
//! The Responses request egress always writes `input` as an array and `stream` as the call
//! needs, and every request codec refuses blank call arguments, so Go's string-input wrap,
//! `stream` rule and empty-arguments rewrite have no counterpart here.

use crate::json::{self as gj, Kind};
use ck_config::gostr::GoStr;
use std::borrow::Cow;

mod parked;
pub(crate) use parked::{Upload, configuration_update, text, utf8};

/// The Codex backend's rules on a Responses `upload`.
pub(crate) fn require(upload: &mut Upload) {
    upload.top(|mut raw| {
        set_required_bool(&mut raw, "store", false);
        if !matches!(gj::get(&raw, "parallel_tool_calls").kind, Kind::True | Kind::False) {
            gj::set_bool(&mut raw, "parallel_tool_calls", true);
        }
        set_required_include(&mut raw);
        delete_fields(&mut raw, &["max_completion_tokens", "temperature", "top_p"]);
        service_tier(&mut raw);
        delete_fields(&mut raw, &["truncation", "prompt_cache_retention", "user"]);
        raw
    });
    normalize_input_and_tools(upload);
}

/// Shared input/tool normalization without changing generation controls.
pub(crate) fn normalize(raw: Vec<u8>) -> Vec<u8> {
    let mut upload = Upload::park(raw);
    normalize_input_and_tools(&mut upload);
    upload.join()
}

fn normalize_input_and_tools(upload: &mut Upload) {
    if upload.mentions("\"prompt_cache_breakpoint\"") {
        upload.items(strip_cache_breakpoints);
    }
    upload.top(|mut raw| {
        delete_fields(&mut raw, &["context_management"]);
        raw
    });
    upload.items(|raw| rename_role(raw, b"system", r#""developer""#));
    upload.top(normalize_builtin_tools);
}

fn set_required_bool(raw: &mut Vec<u8>, path: &str, value: bool) {
    let current = gj::get(raw, path).kind;
    if (value && current == Kind::True) || (!value && current == Kind::False) {
        return;
    }
    gj::set_bool(raw, path, value);
}

/// Encrypted reasoning is required; retain the supported optional inclusions.
fn set_required_include(raw: &mut Vec<u8>) {
    let current = gj::get(raw, "include");
    let values = if current.is_array() {
        current.array()
    } else {
        Vec::new()
    };
    let mut encoded = String::from(r#"["reasoning.encrypted_content""#);
    for name in [
        "web_search_call.action.sources",
        "web_search_call.results",
        "output.encrypted_content",
    ] {
        if values.iter().any(|v| v.kind == Kind::String && v.str() == name) {
            encoded.extend([",\"", name, "\""]);
        }
    }
    encoded.push(']');
    if current.raw != encoded.as_bytes() {
        gj::set_raw(raw, "include", &encoded);
    }
}

/// `priority` (also spelled `fast`) and `ultrafast` are the tiers the backend serves; any
/// other value is dropped.
fn service_tier(raw: &mut Vec<u8>) {
    let tier = gj::get(raw, "service_tier");
    if !tier.exists() {
        return;
    }
    let canonical = match tier.kind {
        Kind::String => match tier.str().trim().go_lower().as_str() {
            "priority" | "fast" => Some("priority"),
            "ultrafast" => Some("ultrafast"),
            _ => None,
        },
        _ => None,
    };
    match canonical {
        Some(value) if &*tier.bytes() != value.as_bytes() => {
            gj::set_str(raw, "service_tier", value);
        }
        Some(_) => {}
        None => delete_fields(raw, &["service_tier"]),
    }
}

fn delete_fields(raw: &mut Vec<u8>, paths: &[&str]) {
    for path in paths {
        if gj::get(raw, path).exists() {
            gj::delete(raw, path);
        }
    }
}

/// Rebuilds `input` with `edit` applied to each item; unchanged when nothing changed. An
/// item is copied only when `edit` takes it to write.
fn rebuild_input(mut raw: Vec<u8>, mut edit: impl FnMut(&gj::Res<'_>, &mut Cow<'_, [u8]>) -> bool) -> Vec<u8> {
    let input = gj::get(&raw, "input");
    if !input.is_array() {
        return raw;
    }
    let items = input.array();
    let mut changed = false;
    let mut rebuilt = Vec::with_capacity(items.len());
    for item in &items {
        let mut item_raw = Cow::Borrowed(item.raw());
        changed |= edit(item, &mut item_raw);
        rebuilt.push(item_raw);
    }
    if !changed {
        return raw;
    }
    let joined = gj::join(&rebuilt);
    gj::set_raw(&mut raw, "input", joined);
    raw
}

fn strip_cache_breakpoints(raw: Vec<u8>) -> Vec<u8> {
    rebuild_input(raw, |item, item_raw| {
        let mut changed = false;
        for path in ["content", "output"] {
            let array = item.get(path);
            if !array.is_array() {
                continue;
            }
            let parts = array.array();
            if !parts.iter().any(|p| p.get("prompt_cache_breakpoint").exists()) {
                continue;
            }
            let mut part_changed = false;
            let rebuilt: Vec<Vec<u8>> = parts
                .iter()
                .map(|p| {
                    let mut part = p.raw.to_vec();
                    if p.get("prompt_cache_breakpoint").exists() {
                        part_changed |= gj::delete(&mut part, "prompt_cache_breakpoint");
                    }
                    part
                })
                .collect();
            if part_changed && gj::set_raw(item_raw.to_mut(), path, gj::join(&rebuilt)) {
                changed = true;
            }
        }
        if item.get("prompt_cache_breakpoint").exists() && gj::delete(item_raw.to_mut(), "prompt_cache_breakpoint") {
            changed = true;
        }
        changed
    })
}

/// The ChatGPT Codex backend takes inline audio as an `audio_url` data URL, not as the
/// nested `input_audio` object of the Responses request.
pub(crate) fn audio_as_data_url(upload: &mut Upload) {
    if upload.mentions("\"input_audio\"") {
        upload.items(input_audio_as_data_url);
    }
}

fn input_audio_as_data_url(raw: Vec<u8>) -> Vec<u8> {
    rebuild_input(raw, |item, item_raw| {
        let content = item.get("content");
        if !content.is_array() {
            return false;
        }
        let mut changed = false;
        let parts = content.array();
        let rebuilt: Vec<Cow<'_, [u8]>> = parts
            .iter()
            .map(|part| {
                let data = part.get("input_audio.data");
                let supplied = !part.get("audio_url").bytes().is_empty();
                if &*part.get("type").bytes() != b"input_audio" || supplied || data.kind != Kind::String {
                    return Cow::Borrowed(part.raw());
                }
                // The request codec admits inline WAV and MP3 only.
                let mime = match &*part.get("input_audio.format").bytes() {
                    b"mp3" => "audio/mpeg",
                    _ => "audio/wav",
                };
                changed = true;
                let mut out = br#"{"type":"input_audio"}"#.to_vec();
                gj::set_str(&mut out, "audio_url", format!("data:{mime};base64,{}", data.str()));
                Cow::Owned(out)
            })
            .collect();
        changed && gj::set_raw(item_raw.to_mut(), "content", gj::join(&rebuilt))
    })
}

/// Writes the developer messages of `upload` as system messages.
pub(crate) fn developer_as_system(upload: &mut Upload) {
    upload.items(|raw| rename_role(raw, b"developer", r#""system""#));
}

/// convertSystemRoleToDeveloper. Go re-marshals the input through `[]json.RawMessage`,
/// which compacts every item and HTML-escapes it, and gives up if any item is invalid.
fn rename_role(mut raw: Vec<u8>, from: &[u8], to: &str) -> Vec<u8> {
    let input = gj::get(&raw, "input");
    if !input.is_array() {
        return raw;
    }
    let items = input.array();
    let named = |item: &gj::Res<'_>| item.is_object() && &*item.get("role").bytes() == from;
    if !items.iter().any(named) {
        return raw;
    }
    let mut rebuilt = Vec::with_capacity(items.len());
    for item in &items {
        let mut item_raw = Cow::Borrowed(item.raw());
        if named(item) && !gj::set_raw(item_raw.to_mut(), "role", to) {
            return raw;
        }
        if !gj::valid(&item_raw) {
            return raw;
        }
        rebuilt.push(item_raw);
    }
    let joined = gj::compact(&gj::join(&rebuilt), true);
    gj::set_raw(&mut raw, "input", joined);
    raw
}

fn builtin_tool_type(kind: &[u8]) -> Option<&'static str> {
    matches!(kind, b"web_search_preview" | b"web_search_preview_2025_03_11").then_some("web_search")
}

fn normalize_builtin_tools(raw: Vec<u8>) -> Vec<u8> {
    let mut raw = normalize_tool_array(raw, "tools");
    if let Some(kind) = builtin_tool_type(&gj::get(&raw, "tool_choice.type").bytes()) {
        gj::set_str(&mut raw, "tool_choice.type", kind);
    }
    normalize_tool_array(raw, "tool_choice.tools")
}

fn normalize_tool_array(mut raw: Vec<u8>, path: &str) -> Vec<u8> {
    let tools = gj::get(&raw, path);
    if !tools.is_array() {
        return raw;
    }
    let mut changed = false;
    let mut items = vec![];
    tools.each(|_, tool| {
        let mut item = tool.raw.clone();
        if let Some(kind) = builtin_tool_type(&tool.get("type").bytes())
            && gj::set_str(item.to_mut(), "type", kind)
        {
            changed = true;
        }
        items.push(item);
        true
    });
    if !changed {
        return raw;
    }
    let joined = gj::join(&items);
    gj::set_raw(&mut raw, path, joined);
    raw
}
