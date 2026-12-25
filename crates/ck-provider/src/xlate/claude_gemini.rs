//! Gemini client, Claude upstream (internal/translator/claude/gemini):
//! ConvertGeminiRequestToClaude, ConvertClaudeResponseToGemini, its NonStream and
//! GeminiTokenCount.

use std::collections::HashMap;

use crate::json::{self as gj, AnyValue, Kind, Res};
use crate::signature::{BlockKind, gemini_replay_signature_or_bypass};

use crate::xlate::claude_interactions::Accumulator;
use crate::xlate::common::{
    UserTurnDrops, derive_claude_user_id, format_rfc3339_utc, go_lower, is_gemini_thought_part, now_unix,
    sanitize_claude_function_name, trim_space,
};
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, ResponseCtx, thinking};

mod response;

use response::*;

pub static PAIR: Registered = registered!(
    Gemini -> Claude,
    request: |ctx, body| convert(ctx.model, body, ctx.stream),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: Some(crate::xlate::gemini_gemini::token_count),
);

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

// ---------------------------------------------------------------------------------------
// Request

/// ConvertGeminiRequestToClaude. A user turn left empty because its only attachment
/// has no Claude equivalent is refused.
fn convert(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, Error> {
    let mut out = br#"{"model":"","max_tokens":0,"messages":[],"metadata":{}}"#.to_vec();
    gj::set_str(&mut out, "metadata.user_id", derive_claude_user_id(raw));
    let root = gj::parse(raw);
    gj::set_str(&mut out, "model", model);
    let tier = root.get("service_tier");
    if tier.kind == Kind::String {
        gj::set_str(&mut out, "service_tier", tier.bytes());
    }
    let config = root.get("generationConfig");
    if config.exists() {
        copy_generation_config(&mut out, &config, model);
    }
    // Without a client limit the body carries none: the executor fills the configured or
    // registered one, never a guess (owner ruling).
    if !config.get("maxOutputTokens").exists() {
        gj::delete(&mut out, "max_tokens");
    }
    let mut messages = Accumulator::default();
    let parts = first(&root, "systemInstruction", "system_instruction").get("parts");
    if parts.is_array() {
        let mut system = vec![];
        parts.each(|_, part| {
            if is_gemini_thought_part(&part) {
                return true;
            }
            let text = part.get("text");
            if text.exists() {
                if !system.is_empty() {
                    system.push(b'\n');
                }
                system.extend_from_slice(&text.bytes());
            }
            true
        });
        if !system.is_empty() {
            let mut message = br#"{"role":"user","content":[{"type":"text","text":""}]}"#.to_vec();
            gj::set_str(&mut message, "content.0.text", &system);
            messages.append(&message);
            messages.flush();
        }
    }
    let mut drops = UserTurnDrops::default();
    let contents = root.get("contents");
    if contents.is_array() {
        let mut ids = ToolIds::default();
        contents.each(|_, content| {
            let role = match content.get("role").bytes().as_ref() {
                b"model" => b"assistant".to_vec(),
                b"function" | b"tool" => b"user".to_vec(),
                other => other.to_vec(),
            };
            let mut items = vec![];
            // Whitespace-only text is forwarded but never sendable.
            let mut sendable = 0;
            let parts = content.get("parts");
            if parts.is_array() {
                parts.each(|_, part| {
                    if let Some((item, counts)) = ids.part(&part, &role, &mut drops) {
                        items.push(item);
                        sendable += usize::from(counts);
                    }
                    true
                });
            }
            if role != b"assistant" {
                drops.end_turn(sendable);
            }
            if !items.is_empty() {
                let mut message = br#"{"role":"","content":[]}"#.to_vec();
                gj::set_str(&mut message, "role", &role);
                gj::set_raw(&mut message, "content", gj::join(&items));
                messages.append(&message);
            }
            true
        });
    }
    gj::set_items(&mut out, "messages", &messages.into_messages());
    copy_tools(&mut out, &root);
    let tool_config = root.get("tool_config");
    if tool_config.exists() {
        set_tool_choice(&mut out, &tool_config.get("function_calling_config"));
    } else {
        let tool_config = root.get("toolConfig");
        if tool_config.exists() {
            set_tool_choice(&mut out, &tool_config.get("functionCallingConfig"));
        }
    }
    gj::set_bool(&mut out, "stream", stream);
    drops.result()?;
    Ok(thinking::apply_translated_summary_to_claude(out, raw, "gemini", model))
}

/// generationConfig: max tokens, top_p, stop sequences and thinking.
fn copy_generation_config(out: &mut Vec<u8>, config: &Res<'_>, model: &str) {
    let max = config.get("maxOutputTokens");
    if max.exists() {
        gj::set_int(out, "max_tokens", max.int());
    }
    let top_p = config.get("topP");
    if top_p.exists() {
        gj::set_f64(out, "top_p", top_p.float());
    }
    let stops = config.get("stopSequences");
    if stops.is_array() {
        let values: Vec<Vec<u8>> = stops.array().iter().map(string).collect();
        if !values.is_empty() {
            gj::set_strs(out, "stop_sequences", &values);
        }
    }
    let thinking_config = config.get("thinkingConfig");
    if !thinking_config.is_object() {
        return;
    }
    let support = thinking::lookup_model_info(model, "claude")
        .and_then(|m| m.thinking)
        .unwrap_or_default();
    let levels = support.levels;
    let adaptive = !levels.is_empty();
    let supports_max = adaptive && thinking::has_level(&levels, "max");
    let dynamic = adaptive && support.dynamic_allowed;
    // A level the model lists is sent as is; only unlisted ones are mapped.
    let set_adaptive = |out: &mut Vec<u8>, level: &[u8]| {
        let mapped = std::str::from_utf8(level)
            .ok()
            .filter(|l| !thinking::has_level(&levels, l))
            .and_then(|l| thinking::map_to_claude_effort(l, supports_max));
        gj::set_str(out, "thinking.type", "adaptive");
        gj::delete(out, "thinking.budget_tokens");
        gj::set_str(out, "output_config.effort", mapped.map_or(level, str::as_bytes));
    };
    // Dynamic thinking on an adaptive model leaves the effort to the model.
    let model_default = |out: &mut Vec<u8>| {
        gj::set_str(out, "thinking.type", "adaptive");
        gj::delete(out, "thinking.budget_tokens");
        gj::delete(out, "output_config.effort");
    };
    let disable = |out: &mut Vec<u8>| {
        gj::set_str(out, "thinking.type", "disabled");
        gj::delete(out, "thinking.budget_tokens");
        if adaptive {
            gj::delete(out, "output_config.effort");
        }
    };
    let mut level = thinking_config.get("thinkingLevel");
    if !level.exists() {
        level = thinking_config.get("thinking_level");
    }
    if level.exists() {
        let level = go_lower(trim_space(&level.bytes()));
        match level.as_slice() {
            b"" => {}
            b"none" => disable(out),
            b"auto" if dynamic => model_default(out),
            _ if adaptive => set_adaptive(out, &level),
            b"auto" => {
                gj::set_str(out, "thinking.type", "enabled");
                gj::delete(out, "thinking.budget_tokens");
            }
            _ => {
                let budget = std::str::from_utf8(&level)
                    .ok()
                    .and_then(thinking::convert_level_to_budget);
                if let Some(budget) = budget {
                    gj::set_str(out, "thinking.type", "enabled");
                    gj::set_int(out, "thinking.budget_tokens", budget);
                }
            }
        }
        return;
    }
    let mut budget = thinking_config.get("thinkingBudget");
    if !budget.exists() {
        budget = thinking_config.get("thinking_budget");
    }
    if !budget.exists() {
        return;
    }
    let budget = budget.int();
    match budget {
        0 => disable(out),
        -1 if dynamic => model_default(out),
        _ if adaptive => {
            if let Some(level) = thinking::convert_budget_to_level(budget) {
                set_adaptive(out, level.as_bytes());
            }
        }
        -1 => {
            gj::set_str(out, "thinking.type", "enabled");
            gj::delete(out, "thinking.budget_tokens");
        }
        _ => {
            gj::set_str(out, "thinking.type", "enabled");
            gj::set_int(out, "thinking.budget_tokens", budget);
        }
    }
}

/// Tool-use IDs paired across turns: generated in sequence when Gemini omits them, and
/// handed to responses in call order.
#[derive(Default)]
struct ToolIds {
    pending: Vec<Vec<u8>>,
    counter: u64,
}

/// getGeminiToolID: the trimmed `id`, else the trimmed `call_id`.
fn gemini_tool_id(value: &Res<'_>) -> Vec<u8> {
    let id = trim_space(&value.get("id").bytes()).to_vec();
    if !id.is_empty() {
        return id;
    }
    trim_space(&value.get("call_id").bytes()).to_vec()
}

impl ToolIds {
    fn generate(&mut self) -> Vec<u8> {
        self.counter += 1;
        format!("toolu_gemini_{:016}", self.counter).into_bytes()
    }

    /// One Gemini part as Claude content, if it converts, and whether it counts as
    /// sendable. A user attachment Claude cannot read is recorded in `drops`.
    fn part(&mut self, part: &Res<'_>, role: &[u8], drops: &mut UserTurnDrops) -> Option<(Vec<u8>, bool)> {
        if is_gemini_thought_part(part) {
            return None;
        }
        let text = part.get("text");
        if text.exists() {
            let mut out = br#"{"type":"text","text":""}"#.to_vec();
            let text = text.bytes();
            gj::set_str(&mut out, "text", &text);
            return Some((out, !trim_space(&text).is_empty()));
        }
        let assistant = role == b"assistant";
        let attachment = |converted: Option<Vec<u8>>, kind: &str, drops: &mut UserTurnDrops| {
            if converted.is_none() && !assistant {
                drops.drop_part(kind);
            }
            converted.map(|item| (item, true))
        };
        let call = part.get("functionCall");
        if call.exists() && assistant {
            let mut out = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
            let mut id = gemini_tool_id(&call);
            if id.is_empty() {
                id = self.generate();
            }
            self.pending.push(id.clone());
            gj::set_str(&mut out, "id", &id);
            let name = call.get("name");
            if name.exists() {
                gj::set_str(&mut out, "name", sanitize_claude_function_name(&name.bytes()));
            }
            let args = call.get("args");
            if args.is_object() {
                gj::set_raw(&mut out, "input", &args.raw);
            }
            return Some((out, true));
        }
        let response = part.get("functionResponse");
        if response.exists() {
            let mut out = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
            let custom = gemini_tool_id(&response);
            let id = if !custom.is_empty() {
                if let Some(i) = self.pending.iter().position(|p| *p == custom) {
                    self.pending.remove(i);
                }
                custom
            } else if !self.pending.is_empty() {
                self.pending.remove(0)
            } else {
                self.generate()
            };
            gj::set_str(&mut out, "tool_use_id", &id);
            let result = response.get("response.result");
            let body = response.get("response");
            if result.exists() {
                gj::set_str(&mut out, "content", result.bytes());
            } else if body.exists() {
                gj::set_str(&mut out, "content", &body.raw);
            }
            return Some((out, true));
        }
        let inline = first(part, "inlineData", "inline_data");
        if inline.exists() {
            return attachment(inline_part(&inline, assistant), "inlineData", drops);
        }
        let file = first(part, "fileData", "file_data");
        if file.exists() {
            return attachment(file_part(&file), "fileData", drops);
        }
        None
    }
}

fn first<'a>(value: &Res<'a>, a: &str, b: &str) -> Res<'a> {
    let found = value.get(a);
    if found.exists() { found } else { value.get(b) }
}

fn text_part(text: &[u8]) -> Vec<u8> {
    let mut out = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut out, "text", text);
    out
}

fn first_string(value: &Res<'_>, a: &str, b: &str) -> Vec<u8> {
    let found = string(&value.get(a));
    if found.is_empty() { string(&value.get(b)) } else { found }
}

/// Image and document MIME types (by lowercase prefix).
fn media_kind(mime: &[u8]) -> Option<&'static str> {
    let lower = go_lower(mime);
    if lower.starts_with(b"image/") {
        Some("image")
    } else if lower.starts_with(b"application/") || lower.starts_with(b"text/") {
        Some("document")
    } else {
        None
    }
}

/// claudeContentPartFromGeminiInlineData: media Claude cannot read becomes placeholder
/// text only in model content; a user attachment is never replaced by text.
fn inline_part(inline: &Res<'_>, keep_placeholder: bool) -> Option<Vec<u8>> {
    let mime = first_string(inline, "mimeType", "mime_type");
    let data = string(&inline.get("data"));
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    Some(match media_kind(&mime) {
        Some(kind) => {
            let mut out = br#"{"type":"","source":{"type":"base64","media_type":"","data":""}}"#.to_vec();
            gj::set_str(&mut out, "type", kind);
            gj::set_str(&mut out, "source.media_type", &mime);
            gj::set_str(&mut out, "source.data", &data);
            out
        }
        None if keep_placeholder => text_part(&[&b"Media content: inline data (Type: "[..], &mime, b")"].concat()),
        None => return None,
    })
}

/// claudeContentPartFromGeminiFileData.
fn file_part(file: &Res<'_>) -> Option<Vec<u8>> {
    let uri = first_string(file, "fileUri", "file_uri");
    if uri.is_empty() {
        return None;
    }
    let mime = first_string(file, "mimeType", "mime_type");
    Some(match media_kind(&mime) {
        Some("image") => {
            let mut out = br#"{"type":"image","source":{"type":"url","url":""}}"#.to_vec();
            gj::set_str(&mut out, "source.url", &uri);
            out
        }
        Some(_) => {
            let mut out = br#"{"type":"document","source":{"type":"url","url":""}}"#.to_vec();
            gj::set_str(&mut out, "source.url", &uri);
            if !mime.is_empty() {
                gj::set_str(&mut out, "source.media_type", &mime);
            }
            out
        }
        None => {
            let mut info = [&b"File: "[..], &uri].concat();
            if !mime.is_empty() {
                info.extend_from_slice(b" (Type: ");
                info.extend_from_slice(&mime);
                info.push(b')');
            }
            text_part(&info)
        }
    })
}

const DRAFT_07: &[u8] = b"http://json-schema.org/draft-07/schema#";

/// normalizeClaudeToolSchema: closed objects with the draft-07 `$schema`.
pub(crate) fn normalize_schema(params: &Res<'_>) -> Vec<u8> {
    let mut cleaned = params.raw.to_vec();
    if params.get("additionalProperties").kind != Kind::False {
        gj::set_bool(&mut cleaned, "additionalProperties", false);
    }
    let schema = params.get("$schema");
    if schema.kind != Kind::String || schema.bytes().as_ref() != DRAFT_07 {
        gj::set_str(&mut cleaned, "$schema", DRAFT_07);
    }
    cleaned
}

/// lowercaseClaudeToolSchemaTypes: every `type` value as a lowercase string.
pub(crate) fn lowercase_types(mut tool: Vec<u8>) -> Vec<u8> {
    for path in crate::gemini_schema::walk(&gj::parse(&tool), b"type") {
        let value = gj::get(&tool, &path);
        let lower = go_lower(&value.bytes());
        if value.kind == Kind::String && lower == value.bytes().as_ref() {
            continue;
        }
        gj::set_str(&mut tool, &path, &lower);
    }
    tool
}

/// The Gemini function declarations as Claude tools (decoded and re-marshaled as Go's
/// `[]interface{}` of gjson values).
fn copy_tools(out: &mut Vec<u8>, root: &Res<'_>) {
    let tools = root.get("tools");
    if !tools.is_array() {
        return;
    }
    let mut converted = vec![];
    tools.each(|_, tool| {
        let decls = tool.get("functionDeclarations");
        if !decls.is_array() {
            return true;
        }
        decls.each(|_, decl| {
            let mut item = br#"{"name":"","description":"","input_schema":{"type":"object","properties":{}}}"#.to_vec();
            let name = decl.get("name");
            if name.exists() {
                gj::set_str(&mut item, "name", sanitize_claude_function_name(&name.bytes()));
            }
            let description = decl.get("description");
            if description.exists() {
                gj::set_str(&mut item, "description", description.bytes());
            }
            let params = first(&decl, "parameters", "parametersJsonSchema");
            if params.exists() {
                gj::set_raw(&mut item, "input_schema", normalize_schema(&params));
            } else {
                gj::set_raw(&mut item, "input_schema", br#"{"type":"object","properties":{}}"#);
            }
            let item = lowercase_types(item);
            converted.push(AnyValue::from_res(&gj::parse(&item)));
            true
        });
        true
    });
    if !converted.is_empty() {
        AnyValue::Array(converted).set(out, "tools");
    }
}

/// setClaudeToolChoiceFromGeminiToolConfig.
fn set_tool_choice(out: &mut Vec<u8>, calling: &Res<'_>) {
    let mode = calling.get("mode");
    if !mode.exists() {
        return;
    }
    match mode.bytes().as_ref() {
        b"AUTO" => {
            gj::set_raw(out, "tool_choice", br#"{"type":"auto"}"#);
        }
        b"NONE" => {
            gj::set_raw(out, "tool_choice", br#"{"type":"none"}"#);
        }
        b"ANY" => {
            let allowed = first(calling, "allowedFunctionNames", "allowed_function_names");
            let names = allowed.array();
            if allowed.is_array() && names.len() == 1 {
                let mut choice = br#"{"type":"tool","name":""}"#.to_vec();
                gj::set_str(&mut choice, "name", sanitize_claude_function_name(&names[0].bytes()));
                gj::set_raw(out, "tool_choice", choice);
            } else {
                gj::set_raw(out, "tool_choice", br#"{"type":"any"}"#);
            }
        }
        _ => {}
    }
}
