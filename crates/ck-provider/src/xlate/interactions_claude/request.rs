//! The Claude request as an Interactions request.

use super::*;

pub(super) fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

// ---------------------------------------------------------------------------------------
// Request

/// convertClaudeRequestToInteractions. A user turn left empty because its only
/// attachment cannot be sent is refused.
pub(super) fn convert(model: &str, raw: &[u8], stream: bool, preserve_empty_thinking: bool) -> Result<Vec<u8>, Error> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","input":[]}"#.to_vec();
    gj::set_str(
        &mut out,
        "model",
        first_nonblank(&[model.as_bytes(), &root.get("model").bytes()]),
    );
    let stream_value = root.get("stream");
    if stream_value.exists() {
        gj::set_bool(&mut out, "stream", stream_value.bool());
    } else if stream {
        gj::set_bool(&mut out, "stream", true);
    }
    let system = claude_text(&root.get("system"));
    if !system.is_empty() {
        gj::set_str(&mut out, "system_instruction", &system);
    }
    for (from, to) in [
        ("max_tokens", "generation_config.max_output_tokens"),
        ("temperature", "generation_config.temperature"),
        ("top_p", "generation_config.top_p"),
        ("stop_sequences", "generation_config.stop_sequences"),
    ] {
        let value = root.get(from);
        if value.exists() {
            gj::set_raw(&mut out, to, &value.raw);
        }
    }
    copy_thinking(&mut out, &root);
    copy_tool_choice(&mut out, &root.get("tool_choice"));
    let dropped = append_messages(&mut out, &root.get("messages"), preserve_empty_thinking);
    copy_tools(&mut out, &root);
    dropped?;
    Ok(out)
}

/// copyClaudeThinkingToInteractions.
fn copy_thinking(out: &mut Vec<u8>, root: &Res<'_>) {
    let thinking = root.get("thinking");
    if thinking.exists() {
        match go_lower(trim_space(&thinking.get("type").bytes())).as_slice() {
            b"disabled" => {
                gj::set_str(out, "generation_config.thinking_level", "none");
            }
            b"enabled" => {
                let budget = thinking.get("budget_tokens");
                if budget.exists() {
                    gj::set_raw(out, "generation_config.thinking_config.thinking_budget", &budget.raw);
                } else {
                    gj::set_str(out, "generation_config.thinking_level", "high");
                }
            }
            b"adaptive" => {
                gj::set_str(out, "generation_config.thinking_level", "auto");
            }
            _ => {}
        }
    }
    let effort = root.get("output_config.effort");
    if effort.kind == Kind::String {
        gj::set_str(
            out,
            "generation_config.thinking_level",
            go_lower(trim_space(&effort.bytes())),
        );
    }
}

/// copyClaudeToolChoiceToInteractions.
fn copy_tool_choice(out: &mut Vec<u8>, choice: &Res<'_>) {
    let kind = match choice.kind {
        Kind::String => go_lower(trim_space(&choice.bytes())),
        Kind::Json => go_lower(trim_space(&choice.get("type").bytes())),
        _ => return,
    };
    match kind.as_slice() {
        b"auto" => {
            gj::set_str(out, "generation_config.tool_choice", "auto");
        }
        b"any" | b"required" => {
            gj::set_str(out, "generation_config.tool_choice", "required");
        }
        b"tool" if choice.kind == Kind::Json => {
            let name = trim_space(&choice.get("name").bytes()).to_vec();
            if !name.is_empty() {
                let mut tool = br#"{"type":"function","name":""}"#.to_vec();
                gj::set_str(&mut tool, "name", &name);
                gj::set_raw(out, "generation_config.tool_choice", tool);
            }
        }
        _ => {}
    }
}

/// The input being built from Claude messages, with system reminders held back while
/// tool results are pending.
#[derive(Default)]
struct Input {
    items: Vec<Vec<u8>>,
    pending_tool_uses: Vec<Vec<u8>>,
    pending_reminders: Vec<Vec<u8>>,
    names: HashMap<Vec<u8>, Vec<u8>>,
    preserve_empty_thinking: bool,
    drops: UserTurnDrops,
}

impl Input {
    fn release_reminders(&mut self) {
        self.items.append(&mut self.pending_reminders);
    }

    /// appendClaudeMessageToInteractions: returns how many parts the turn itself sends,
    /// not counting reminders flushed beside it. Whitespace-only text never keeps an
    /// emptied turn alive.
    fn message(&mut self, role: &[u8], content: &Res<'_>, parts: Option<Vec<Res<'_>>>) -> usize {
        let step_type = if role == b"assistant" {
            "model_output"
        } else {
            "user_input"
        };
        if content.kind == Kind::String {
            self.release_reminders();
            let mut step = br#"{"type":"","content":[{"type":"text","text":""}]}"#.to_vec();
            gj::set_str(&mut step, "type", step_type);
            gj::set_str(&mut step, "content.0.text", content.bytes());
            self.items.push(step);
            return 1;
        }
        let Some(parts) = parts else {
            return 0;
        };
        let mut sendable = 0;
        let mut pending: Vec<Vec<u8>> = vec![];
        let flush = |items: &mut Vec<Vec<u8>>, pending: &mut Vec<Vec<u8>>| {
            if pending.is_empty() {
                return;
            }
            let mut step = br#"{"type":"","content":[]}"#.to_vec();
            gj::set_str(&mut step, "type", step_type);
            gj::set_raw(&mut step, "content", gj::join(pending));
            items.push(step);
            pending.clear();
        };
        for part in &parts {
            let kind = go_lower(trim_space(&part.get("type").bytes()));
            match kind.as_slice() {
                b"text" => {
                    let text = part.get("text").bytes();
                    if !text.is_empty() {
                        if !self.pending_reminders.is_empty() {
                            flush(&mut self.items, &mut pending);
                            self.release_reminders();
                        }
                        let mut item = br#"{"type":"text","text":""}"#.to_vec();
                        gj::set_str(&mut item, "text", &text);
                        pending.push(item);
                        sendable += usize::from(!trim_space(&text).is_empty());
                    }
                }
                b"thinking" => {
                    flush(&mut self.items, &mut pending);
                    let text = part.get("thinking").bytes();
                    if !text.is_empty() || self.preserve_empty_thinking {
                        let mut step = br#"{"type":"thought","content":[{"type":"text","text":""}]}"#.to_vec();
                        gj::set_str(&mut step, "content.0.text", &text);
                        self.items.push(step);
                        sendable += 1;
                    }
                }
                b"image" | b"document" | b"container_upload" => {
                    if let Some(media) = media_part(part, &kind) {
                        if !self.pending_reminders.is_empty() {
                            flush(&mut self.items, &mut pending);
                            self.release_reminders();
                        }
                        pending.push(media);
                        sendable += 1;
                    } else if role == b"user" {
                        self.drops.drop_part(&String::from_utf8_lossy(&kind));
                    }
                }
                b"tool_use" => {
                    flush(&mut self.items, &mut pending);
                    let id = string(&part.get("id"));
                    if !id.is_empty() {
                        self.pending_tool_uses.push(id.clone());
                        let name = string(&part.get("name"));
                        if !name.is_empty() {
                            self.names.insert(id, name);
                        }
                    }
                    let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
                    gj::set_str(&mut step, "name", part.get("name").bytes());
                    let id = part.get("id").bytes();
                    if !id.is_empty() {
                        gj::set_str(&mut step, "id", &id);
                    }
                    let input = part.get("input");
                    if input.is_object() {
                        gj::set_raw(&mut step, "arguments", &input.raw);
                    }
                    self.items.push(step);
                    sendable += 1;
                }
                b"tool_result" => {
                    flush(&mut self.items, &mut pending);
                    let step = tool_result(part, &self.names);
                    self.items.push(step);
                    sendable += 1;
                }
                _ => {}
            }
        }
        flush(&mut self.items, &mut pending);
        sendable
    }
}

/// appendClaudeMessagesToInteractions.
fn append_messages(out: &mut Vec<u8>, messages: &Res<'_>, preserve_empty_thinking: bool) -> Result<(), Error> {
    if !messages.is_array() {
        return Ok(());
    }
    let mut input = Input {
        preserve_empty_thinking,
        ..Input::default()
    };
    messages.each(|_, message| {
        let role = go_lower(trim_space(&message.get("role").bytes()));
        let content = message.get("content");
        if role == b"system" {
            if let Some(reminder) = claude_message_system_reminder_text(&content) {
                let mut step = br#"{"type":"user_input","content":[{"type":"text","text":""}]}"#.to_vec();
                gj::set_str(&mut step, "content.0.text", &reminder);
                if input.pending_tool_uses.is_empty() {
                    input.items.push(step);
                } else {
                    input.pending_reminders.push(step);
                }
            }
            return true;
        }
        let parts = content.is_array().then(|| {
            let parts = content.array();
            if role == b"user" && !input.pending_tool_uses.is_empty() {
                align_claude_tool_results(parts, &input.pending_tool_uses)
            } else {
                parts
            }
        });
        input.pending_tool_uses.clear();
        let sendable = input.message(&role, &content, parts);
        if role == b"user" {
            input.drops.end_turn(sendable);
        }
        input.release_reminders();
        true
    });
    input.release_reminders();
    gj::set_items(out, "input", &input.items);
    input.drops.result()
}

/// claudeMediaPartToInteractions.
fn media_part(part: &Res<'_>, kind: &[u8]) -> Option<Vec<u8>> {
    let source = part.get("source");
    let mut mime = string(&source.get("media_type"));
    let mut data = string(&source.get("data"));
    if data.is_empty() {
        data = string(&part.get("data"));
    }
    if mime.is_empty() {
        mime = string(&part.get("mime_type"));
    }
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    let mut out = br#"{"type":"","mime_type":"","data":""}"#.to_vec();
    gj::set_str(&mut out, "type", kind);
    gj::set_str(&mut out, "mime_type", &mime);
    gj::set_str(&mut out, "data", &data);
    Some(out)
}

/// claudeToolResultToInteractions.
fn tool_result(part: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut step = br#"{"type":"function_result","call_id":"","result":""}"#.to_vec();
    let id = string(&part.get("tool_use_id"));
    if !id.is_empty() {
        gj::set_str(&mut step, "call_id", &id);
    }
    let mut name = string(&part.get("name"));
    if name.is_empty() && !id.is_empty() {
        name = names.get(&id).cloned().unwrap_or_default();
    }
    if !name.is_empty() {
        gj::set_str(&mut step, "name", &name);
    }
    if part.get("is_error").bool() {
        gj::set_bool(&mut step, "is_error", true);
    }
    let result = part.get("content");
    if !result.exists() {
        return step;
    }
    if result.kind == Kind::String {
        gj::set_str(&mut step, "result", result.bytes());
    } else if result.is_array() {
        let mut items: Vec<Vec<u8>> = vec![];
        result.each(|_, item| {
            let raw = trim_space(&item.raw).to_vec();
            let kind = string(&item.get("type"));
            match kind.as_slice() {
                b"text" => {
                    let mut pure = true;
                    if item.is_object() {
                        item.each(|key, _| {
                            pure = matches!(key.bytes().as_ref(), b"type" | b"text" | b"cache_control");
                            pure
                        });
                    }
                    if pure {
                        let mut text = br#"{"type":"text","text":""}"#.to_vec();
                        gj::set_str(&mut text, "text", item.get("text").bytes());
                        items.push(text);
                    } else if !raw.is_empty() {
                        items.push(raw);
                    }
                }
                b"image" | b"document" | b"container_upload" => match media_part(&item, &kind) {
                    Some(media) => items.push(media),
                    None if !raw.is_empty() => items.push(raw),
                    None => {}
                },
                _ if !raw.is_empty() => items.push(raw),
                _ => {}
            }
            true
        });
        gj::set_raw(&mut step, "result", gj::join(&items));
    } else {
        gj::set_raw(&mut step, "result", &result.raw);
    }
    step
}

/// copyClaudeToolsToInteractions.
fn copy_tools(out: &mut Vec<u8>, root: &Res<'_>) {
    let tools = root.get("tools");
    if !tools.is_array() {
        return;
    }
    let mut items = vec![];
    tools.each(|_, tool| {
        let name = trim_space(&tool.get("name").bytes()).to_vec();
        if name.is_empty() {
            return true;
        }
        let mut item = br#"{"type":"function","name":"","parameters":{}}"#.to_vec();
        gj::set_str(&mut item, "name", &name);
        let description = tool.get("description");
        if description.exists() {
            gj::set_str(&mut item, "description", description.bytes());
        }
        let schema = tool.get("input_schema");
        if schema.is_object() {
            gj::set_raw(&mut item, "parameters", &schema.raw);
        }
        items.push(item);
        true
    });
    if !items.is_empty() {
        gj::set_raw(out, "tools", gj::join(&items));
    }
}
