//! Gemini Interactions client, Claude upstream (internal/translator/claude/interactions):
//! ConvertInteractionsRequestToClaude, ConvertClaudeResponseToInteractions and its
//! NonStream.

use std::collections::HashMap;

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{
    UserRun, format_rfc3339_utc, go_lower, interactions_attachment_type, is_http_url, is_interactions_instruction_step,
    normalize_claude_tool_input_schema, now_nanos, now_unix, sanitize_claude_function_name, sanitize_claude_tool_id,
    sse_event, trim_space,
};
use crate::xlate::gemini_interactions::first_existing;
use crate::xlate::stream::GoStream;
use crate::xlate::{Error, Registered, ResponseCtx};

mod input;
mod response;

use input::*;
use response::*;

pub static PAIR: Registered = registered!(
    Interactions -> Claude,
    request: |ctx, body| convert(ctx.model, body, ctx.stream),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// firstNonEmptyString (this package): the first non-empty value.
fn first_nonempty(values: &[&[u8]]) -> Vec<u8> {
    values
        .iter()
        .find(|v| !v.is_empty())
        .map(|v| v.to_vec())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Request

/// common.ClaudeMessageAccumulator: consecutive same-role messages merge into one, with
/// an assistant turn's tool_use blocks moved after its other content.
#[derive(Default)]
pub(crate) struct Accumulator {
    messages: Vec<Vec<u8>>,
    role: Vec<u8>,
    content: Vec<Vec<u8>>,
    tool_uses: Vec<Vec<u8>>,
}

impl Accumulator {
    pub(crate) fn append(&mut self, message: &[u8]) {
        let root = gj::parse(message);
        let role = string(&root.get("role"));
        if role != b"user" && role != b"assistant" {
            return;
        }
        let parts = content_parts(&root.get("content"));
        if parts.is_empty() {
            return;
        }
        if !self.role.is_empty() && self.role != role {
            self.flush();
        }
        for part in parts {
            if role == b"assistant" && gj::get(&part, "type").bytes().as_ref() == b"tool_use" {
                self.tool_uses.push(part);
            } else {
                self.content.push(part);
            }
        }
        self.role = role;
    }

    pub(crate) fn flush(&mut self) {
        if self.role.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.content);
        parts.append(&mut self.tool_uses);
        if !parts.is_empty() {
            let mut message = br#"{"role":"","content":[]}"#.to_vec();
            gj::set_str(&mut message, "role", &self.role);
            gj::set_raw(&mut message, "content", gj::join(&parts));
            self.messages.push(message);
        }
        self.role.clear();
    }

    pub(crate) fn into_messages(mut self) -> Vec<Vec<u8>> {
        self.flush();
        self.messages
    }
}

/// claudeMessageContentParts.
fn content_parts(content: &Res<'_>) -> Vec<Vec<u8>> {
    if !content.exists() || content.kind == Kind::Null {
        return vec![];
    }
    if content.kind == Kind::String {
        let text = content.bytes();
        if text.is_empty() {
            return vec![];
        }
        let mut part = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut part, "text", &text);
        return vec![part];
    }
    let mut parts = vec![];
    if content.is_array() {
        content.each(|_, part| {
            if part.is_object() {
                parts.push(part.raw.to_vec());
            }
            true
        });
    }
    parts
}

/// ConvertInteractionsRequestToClaude. A user turn left empty because its only media
/// part has no Claude equivalent is refused.
fn convert(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, Error> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","max_tokens":32000,"messages":[]}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    if stream || root.get("stream").bool() {
        gj::set_bool(&mut out, "stream", true);
    }
    let system = claude_text(&first_existing(&root, &["system_instruction", "systemInstruction"]));
    if !system.is_empty() {
        gj::set_str(&mut out, "system", &system);
    }
    copy_generation_config(&mut out, &root);
    let mut messages = Accumulator::default();
    let mut run = UserRun::default();
    let input = root.get("input");
    if input.kind == Kind::String {
        let mut step = br#"{"type":"user_input","content":[{"type":"text","text":""}]}"#.to_vec();
        gj::set_str(&mut step, "content.0.text", input.bytes());
        step_to_message(&mut messages, &gj::parse(&step), "user", false, &mut run);
    } else if input.is_object() {
        input_item(&mut messages, &input, &mut run);
    } else {
        input.each(|_, step| {
            input_item(&mut messages, &step, &mut run);
            true
        });
    }
    run.end();
    gj::set_items(&mut out, "messages", &messages.into_messages());
    copy_tools(&mut out, &root);
    run.result()?;
    Ok(out)
}

fn copy_raw(out: &mut Vec<u8>, root: &Res<'_>, from: &str, to: &str) {
    let value = root.get(from);
    if value.exists() {
        gj::set_raw(out, to, &value.raw);
    }
}

/// copyInteractionsGenerationConfigToClaude.
fn copy_generation_config(out: &mut Vec<u8>, root: &Res<'_>) {
    let cfg = first_existing(root, &["generation_config", "generationConfig"]);
    if cfg.exists() {
        for (from, to) in [
            ("max_output_tokens", "max_tokens"),
            ("maxOutputTokens", "max_tokens"),
            ("top_p", "top_p"),
            ("topP", "top_p"),
            ("temperature", "temperature"),
            ("stop_sequences", "stop_sequences"),
            ("stopSequences", "stop_sequences"),
        ] {
            copy_raw(out, &cfg, from, to);
        }
        let level = first_existing(&cfg, &["thinking_level", "thinkingLevel", "reasoning.effort"]);
        if level.exists() {
            set_thinking_from_level(out, &level.bytes());
        }
        copy_tool_choice(out, &cfg.get("tool_choice"));
        copy_tool_choice(out, &cfg.get("toolChoice"));
    }
    let reasoning = root.get("reasoning");
    if reasoning.exists() {
        let level = first_existing(&reasoning, &["effort", "thinking_level"]);
        if level.exists() {
            set_thinking_from_level(out, &level.bytes());
        }
    }
    copy_tool_choice(out, &root.get("tool_choice"));
    copy_tool_choice(out, &root.get("toolChoice"));
}

/// setClaudeThinkingFromLevel.
fn set_thinking_from_level(out: &mut Vec<u8>, level: &[u8]) {
    let normalized = go_lower(trim_space(level));
    if normalized.is_empty() {
        return;
    }
    match normalized.as_slice() {
        b"none" | b"disabled" | b"off" | b"false" => {
            gj::set_str(out, "thinking.type", "disabled");
            gj::delete(out, "thinking.budget_tokens");
            return;
        }
        b"auto" | b"adaptive" => {
            gj::set_str(out, "thinking.type", "adaptive");
            gj::delete(out, "thinking.budget_tokens");
            return;
        }
        _ => {}
    }
    match crate::thinking::convert_level_to_budget(&String::from_utf8_lossy(&normalized)) {
        Some(0) => {
            gj::set_str(out, "thinking.type", "disabled");
        }
        Some(budget) if budget < 0 => {
            gj::set_str(out, "thinking.type", "enabled");
        }
        Some(budget) => {
            gj::set_str(out, "thinking.type", "enabled");
            gj::set_int(out, "thinking.budget_tokens", budget);
        }
        None => {
            gj::set_str(out, "thinking.type", "adaptive");
            gj::set_str(out, "output_config.effort", &normalized);
        }
    }
}

/// copyInteractionsToolChoiceToClaude.
fn copy_tool_choice(out: &mut Vec<u8>, choice: &Res<'_>) {
    let kind = match choice.kind {
        Kind::String => go_lower(trim_space(&choice.bytes())),
        Kind::Json => go_lower(trim_space(&choice.get("type").bytes())),
        _ => return,
    };
    match kind.as_slice() {
        b"auto" => {
            gj::set_raw(out, "tool_choice", br#"{"type":"auto"}"#);
        }
        b"required" | b"any" => {
            gj::set_raw(out, "tool_choice", br#"{"type":"any"}"#);
        }
        b"function" | b"tool" if choice.kind == Kind::Json => {
            let mut name = string(&choice.get("name"));
            if name.is_empty() {
                name = string(&choice.get("function.name"));
            }
            if !name.is_empty() {
                let mut tool = br#"{"type":"tool","name":""}"#.to_vec();
                gj::set_str(&mut tool, "name", sanitize_claude_function_name(&name));
                gj::set_raw(out, "tool_choice", tool);
            }
        }
        _ => {}
    }
}

/// copyInteractionsToolsToClaude.
fn copy_tools(out: &mut Vec<u8>, root: &Res<'_>) {
    let tools = root.get("tools");
    if !tools.is_array() {
        return;
    }
    let mut items = vec![];
    tools.each(|_, tool| {
        for path in ["function_declarations", "functionDeclarations"] {
            let decls = tool.get(path);
            if decls.is_array() {
                decls.each(|_, decl| {
                    items.extend(claude_tool(&decl));
                    true
                });
                return true;
            }
        }
        items.extend(claude_tool(&tool));
        true
    });
    if !items.is_empty() {
        gj::set_raw(out, "tools", gj::join(&items));
    }
}

/// interactionsClaudeTool.
fn claude_tool(tool: &Res<'_>) -> Option<Vec<u8>> {
    let mut name = string(&tool.get("name"));
    if name.is_empty() {
        name = string(&tool.get("function.name"));
    }
    if name.is_empty() {
        return None;
    }
    let mut out = br#"{"name":"","input_schema":{"type":"object","properties":{}}}"#.to_vec();
    gj::set_str(&mut out, "name", sanitize_claude_function_name(&name));
    let description = first_existing(tool, &["description", "function.description"]);
    if description.exists() {
        gj::set_str(&mut out, "description", description.bytes());
    }
    let params = first_existing(
        tool,
        &[
            "parameters",
            "parametersJsonSchema",
            "parameters_json_schema",
            "input_schema",
        ],
    );
    if params.is_object() {
        gj::set_raw(
            &mut out,
            "input_schema",
            normalize_claude_tool_input_schema(Some(&params.raw)),
        );
    }
    Some(out)
}

/// interactionsClaudeToolID.
fn tool_id(step: &Res<'_>) -> Vec<u8> {
    for path in ["call_id", "id", "tool_use_id"] {
        let value = step.get(path).bytes();
        if !value.is_empty() {
            return sanitize_claude_tool_id(&value);
        }
    }
    let name = step.get("name").bytes();
    if !name.is_empty() {
        return sanitize_claude_tool_id(&[&b"toolu_"[..], &name].concat());
    }
    b"toolu_interactions".to_vec()
}

/// interactionsClaudeText.
fn claude_text(value: &Res<'_>) -> Vec<u8> {
    if !value.exists() {
        return vec![];
    }
    if value.kind == Kind::String {
        return string(value);
    }
    for path in ["text", "thinking"] {
        let field = value.get(path);
        if field.exists() {
            return string(&field);
        }
    }
    let content = value.get("content");
    if content.exists() {
        return claude_text(&content);
    }
    let mut out = vec![];
    let parts = value.get("parts");
    if parts.is_array() {
        parts.each(|_, part| {
            let text = claude_text(&part);
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push(b'\n');
                }
                out.extend_from_slice(&text);
            }
            true
        });
    }
    out
}
