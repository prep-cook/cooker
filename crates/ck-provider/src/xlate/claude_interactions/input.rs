//! Interactions input steps as Claude messages.

use super::*;

/// appendInteractionsInputItemToClaude.
pub(super) fn input_item(messages: &mut Accumulator, step: &Res<'_>, run: &mut UserRun) {
    let steps = step.get("steps");
    if steps.is_array() {
        let role = match step.get("role").bytes().as_ref() {
            b"model" | b"assistant" => "assistant",
            _ => "user",
        };
        let instruction = is_interactions_instruction_step(step, false);
        steps.each(|_, nested| {
            step_to_message(messages, &nested, role, instruction, run);
            true
        });
        return;
    }
    let parts = step.get("parts");
    if parts.exists() {
        let mut wrapped = br#"{"type":"user_input","content":[]}"#.to_vec();
        if matches!(step.get("role").bytes().as_ref(), b"model" | b"assistant") {
            gj::set_str(&mut wrapped, "type", "model_output");
        }
        gj::set_raw(&mut wrapped, "content", &parts.raw);
        let instruction = is_interactions_instruction_step(step, false);
        step_to_message(messages, &gj::parse(&wrapped), "user", instruction, run);
        return;
    }
    match step.get("type").bytes().as_ref() {
        b"function_call" => {
            let mut tool_use = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
            gj::set_str(&mut tool_use, "id", tool_id(step));
            gj::set_str(
                &mut tool_use,
                "name",
                sanitize_claude_function_name(&step.get("name").bytes()),
            );
            let args = first_existing(step, &["arguments", "args"]);
            if args.is_object() {
                gj::set_raw(&mut tool_use, "input", &args.raw);
            }
            let mut message = br#"{"role":"assistant","content":[]}"#.to_vec();
            gj::set_raw(&mut message, "content", gj::join(&[tool_use]));
            run.end();
            messages.append(&message);
        }
        b"function_result" => {
            let mut result = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
            gj::set_str(&mut result, "tool_use_id", tool_id(step));
            if step.get("is_error").bool() {
                gj::set_bool(&mut result, "is_error", true);
            }
            let value = first_existing(step, &["result", "output"]);
            if value.is_array() {
                let mut items = vec![];
                value.each(|_, part| {
                    items.extend(content_to_claude(&part, "tool_result"));
                    true
                });
                gj::set_raw(&mut result, "content", gj::join(&items));
            } else if value.exists() && !value.raw.is_empty() {
                gj::set_str(&mut result, "content", &value.raw);
            } else {
                gj::set_str(&mut result, "content", "");
            }
            let mut message = br#"{"role":"user","content":[]}"#.to_vec();
            gj::set_raw(&mut message, "content", gj::join(&[result]));
            // A tool result is content the model reads, so it keeps the user turn.
            run.add();
            messages.append(&message);
        }
        b"model_output" | b"thought" => step_to_message(messages, step, "assistant", false, run),
        _ => step_to_message(messages, step, "user", false, run),
    }
}

/// appendInteractionsStepToClaude. `instruction` says the step sits in a developer or
/// system wrapper: that content is sent as user content but is not the user's own
/// turn, so it closes the open user turn and never keeps an emptied one alive.
pub(super) fn step_to_message(
    messages: &mut Accumulator,
    step: &Res<'_>,
    default_role: &str,
    instruction: bool,
    run: &mut UserRun,
) {
    let role = match step.get("role").bytes().as_ref() {
        b"user" => "user",
        b"assistant" => "assistant",
        _ => default_role,
    };
    let user_content = role == "user" && !is_interactions_instruction_step(step, instruction);
    let mut items = vec![];
    let mut append = |part: &Res<'_>| {
        let Some(converted) = content_to_claude(part, role) else {
            let dropped = dropped_part(part);
            if user_content && !dropped.is_empty() {
                run.drop_part(&dropped);
            }
            return;
        };
        let block = gj::parse(&converted);
        if user_content
            && (&*block.get("type").bytes() != b"text" || !trim_space(&block.get("text").bytes()).is_empty())
        {
            run.add();
        }
        items.push(converted);
    };
    let text_part = |text: &[u8]| {
        let mut part = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut part, "text", text);
        part
    };
    let content = step.get("content");
    let text = step.get("text");
    if content.kind == Kind::String {
        append(&gj::parse(&text_part(&content.bytes())));
    } else if content.is_array() {
        content.each(|_, part| {
            append(&part);
            true
        });
    } else if text.exists() {
        append(&gj::parse(&text_part(&text.bytes())));
    } else if dropped_media(step).is_some() {
        // A bare media content object stands for a step of its own.
        append(step);
    }
    if items.is_empty() {
        return;
    }
    if !user_content {
        run.end();
    }
    let mut message = br#"{"role":"","content":[]}"#.to_vec();
    gj::set_str(&mut message, "role", role);
    gj::set_raw(&mut message, "content", gj::join(&items));
    messages.append(&message);
}

/// interactionsContentToClaude.
fn content_to_claude(part: &Res<'_>, role: &str) -> Option<Vec<u8>> {
    let text_part = |text: &[u8]| {
        let mut out = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut out, "text", text);
        out
    };
    let mut kind = string(&part.get("type"));
    if kind.is_empty() && part.get("text").exists() {
        kind = b"text".to_vec();
    }
    match kind.as_slice() {
        b"text" => Some(text_part(&part.get("text").bytes())),
        b"thinking" | b"reasoning" => {
            if role != "assistant" {
                return None;
            }
            let mut out = br#"{"type":"thinking","thinking":""}"#.to_vec();
            gj::set_str(&mut out, "thinking", claude_text(part));
            Some(out)
        }
        b"image" => media_part(part, "image"),
        b"document" | b"file" => media_part(part, "document"),
        _ => {
            let text = claude_text(part);
            if !text.is_empty() {
                return Some(text_part(&text));
            }
            // A user attachment Claude cannot carry is never replaced by placeholder
            // text; assistant and tool result content only echoes earlier output.
            if role != "user" && (!part.get("data").bytes().is_empty() || !part.get("file_data").bytes().is_empty()) {
                return Some(text_part(&[&b"["[..], &kind, b" content omitted]"].concat()));
            }
            None
        }
    }
}

/// interactionsClaudeDroppedMedia: the media type of a part, if it is media.
fn dropped_media(part: &Res<'_>) -> Option<&'static str> {
    match part.get("type").bytes().as_ref() {
        b"image" => Some("image"),
        b"audio" => Some("audio"),
        b"video" => Some("video"),
        b"document" | b"file" => Some("document"),
        _ => None,
    }
}

/// interactionsClaudeDroppedPart: the reported type of a user part that did not
/// convert, or empty when it holds nothing to report.
fn dropped_part(part: &Res<'_>) -> String {
    if let Some(media) = dropped_media(part) {
        return media.into();
    }
    if !part.get("data").bytes().is_empty() || !part.get("file_data").bytes().is_empty() {
        return interactions_attachment_type(part);
    }
    String::new()
}

/// interactionsClaudeMediaPart.
fn media_part(part: &Res<'_>, kind: &str) -> Option<Vec<u8>> {
    let mut mime = string(&first_existing(
        part,
        &["mime_type", "mimeType", "media_type", "mediaType"],
    ));
    let mut data = string(&first_existing(part, &["data", "file_data", "fileData"]));
    let source = part.get("source");
    if source.exists() {
        if mime.is_empty() {
            mime = string(&source.get("media_type"));
        }
        if data.is_empty() {
            data = string(&source.get("data"));
        }
    }
    if !mime.is_empty() && !data.is_empty() {
        let mut out = br#"{"type":"","source":{"type":"base64","media_type":"","data":""}}"#.to_vec();
        gj::set_str(&mut out, "type", kind);
        gj::set_str(&mut out, "source.media_type", &mime);
        gj::set_str(&mut out, "source.data", &data);
        return Some(out);
    }
    // An http(s) uri becomes a url source.
    for path in ["uri", "file_uri", "fileUri", "url"] {
        let uri = part.get(path).bytes();
        let uri = trim_space(&uri);
        if is_http_url(uri) {
            let mut out = br#"{"type":"","source":{"type":"url","url":""}}"#.to_vec();
            gj::set_str(&mut out, "type", kind);
            gj::set_str(&mut out, "source.url", uri);
            return Some(out);
        }
    }
    None
}
