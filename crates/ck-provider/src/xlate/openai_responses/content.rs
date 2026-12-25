//! Responses items and settings as Chat message content.

use super::*;

// ---------------------------------------------------------------------------------------
// Tool outputs (setFunctionCallOutputContent and helpers)

/// normalizeChatImageDetail: (detail, ok).
fn image_detail(detail: &Res<'_>) -> (Vec<u8>, bool) {
    if !detail.exists() {
        return (vec![], true);
    }
    if detail.kind != Kind::String {
        return (vec![], false);
    }
    let normalized = go_lower(trim_space(&detail.s));
    match normalized.as_slice() {
        b"auto" | b"low" | b"high" => (normalized, true),
        b"original" => (b"high".to_vec(), true),
        _ => (vec![], true),
    }
}

/// chatToolOutputImageFields.
fn image_fields(item: &Res<'_>) -> Option<(Vec<u8>, Vec<u8>)> {
    let (url, detail) = match item.get("type").bytes().as_ref() {
        b"image_url" => (item.get("image_url.url"), item.get("image_url.detail")),
        b"input_image" => (item.get("image_url"), item.get("detail")),
        _ => return None,
    };
    if url.kind != Kind::String {
        return None;
    }
    let url = trim_space(&url.s).to_vec();
    if url.is_empty() {
        return None;
    }
    let (detail, ok) = image_detail(&detail);
    ok.then_some((url, detail))
}

/// hasChatToolOutputImagePart.
fn has_image_part(content: &Res<'_>) -> bool {
    if !content.is_array() {
        return false;
    }
    let mut has_image = false;
    for item in content.array() {
        let kind = item.get("type");
        if kind.kind != Kind::String {
            continue;
        }
        match kind.s.as_ref() {
            b"text" | b"input_text" | b"output_text" => {
                if item.get("text").kind != Kind::String {
                    return false;
                }
            }
            b"image_url" | b"input_image" => {
                if image_fields(&item).is_none() {
                    return false;
                }
                has_image = true;
            }
            _ => {}
        }
    }
    has_image
}

fn text_content_part(text: &[u8]) -> Vec<u8> {
    let mut part = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut part, "text", text);
    part
}

/// chatToolOutputContentPart.
fn output_content_part(item: &Res<'_>) -> Vec<u8> {
    let fallback = || {
        let text = if item.kind == Kind::String || item.raw.is_empty() {
            item.bytes().into_owned()
        } else {
            item.raw.to_vec()
        };
        text_content_part(&text)
    };
    match item.get("type").bytes().as_ref() {
        b"text" | b"input_text" | b"output_text" => text_content_part(&item.get("text").bytes()),
        b"image_url" | b"input_image" => match image_fields(item) {
            Some((url, detail)) => {
                let mut part = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
                gj::set_str(&mut part, "image_url.url", &url);
                if !detail.is_empty() {
                    gj::set_str(&mut part, "image_url.detail", &detail);
                }
                part
            }
            None => fallback(),
        },
        _ => fallback(),
    }
}

/// setFunctionCallOutputContent: image-bearing outputs become content parts.
pub(super) fn set_function_output(message: &mut Vec<u8>, output: &Res<'_>) {
    let parsed;
    let structured = if output.kind == Kind::String {
        if !gj::valid(&output.s) {
            gj::set_str(message, "content", &output.s);
            return;
        }
        parsed = gj::parse(&output.s).into_owned();
        &parsed
    } else {
        output
    };
    if has_image_part(structured) {
        let parts: Vec<Vec<u8>> = structured.array().iter().map(output_content_part).collect();
        gj::set_items(message, "content", &parts);
        return;
    }
    gj::set_str(message, "content", output.bytes());
}

/// setCustomToolCallOutputContent.
pub(super) fn set_custom_output(message: &mut Vec<u8>, output: &Res<'_>) {
    let parsed;
    let structured = if output.kind == Kind::String && gj::valid(&output.s) {
        parsed = gj::parse(&output.s).into_owned();
        &parsed
    } else {
        output
    };
    if has_image_part(structured) {
        set_function_output(message, output);
        return;
    }
    gj::set_str(message, "content", tool_output_text(output));
}

pub(super) type SetOutput = fn(&mut Vec<u8>, &Res<'_>);

/// appendStandaloneResponsesToolOutputAsUser: a tool output with no matching call becomes
/// user content when it has any.
pub(super) fn standalone_output(output: &Res<'_>, set: SetOutput) -> Option<Vec<u8>> {
    let mut message = br#"{"role":"user","content":""}"#.to_vec();
    if output.exists() {
        set(&mut message, output);
    }
    let content = gj::get(&message, "content");
    if !content.exists()
        || (content.kind == Kind::String && trim_space(&content.s).is_empty())
        || (content.is_array() && !content.get("0").exists())
    {
        return None;
    }
    Some(message)
}

// ---------------------------------------------------------------------------------------
// Reasoning helpers

pub(super) const UNAVAILABLE: &[u8] = b"[reasoning unavailable]";

/// collectOpenAIResponsesReasoningContent.
pub(super) fn reasoning_content(item: &Res<'_>) -> Vec<u8> {
    let mut text = vec![];
    let summary = item.get("summary");
    if summary.is_array() {
        summary.each(|_, s| {
            if s.get("type").bytes().as_ref() == b"summary_text" {
                text.extend_from_slice(&s.get("text").bytes());
            }
            true
        });
    }
    if text.is_empty() { UNAVAILABLE.to_vec() } else { text }
}

/// combineOpenAIResponsesReasoning.
pub(super) fn combine_reasoning(existing: &[u8], incoming: &[u8]) -> Vec<u8> {
    let (e, i) = (trim_space(existing), trim_space(incoming));
    if e.is_empty() || e == UNAVAILABLE {
        return incoming.to_vec();
    }
    if i.is_empty() || i == UNAVAILABLE || e == i {
        return existing.to_vec();
    }
    [existing, b"\n\n", incoming].concat()
}

pub(super) fn usable_reasoning(reasoning: &[u8]) -> bool {
    let t = trim_space(reasoning);
    !t.is_empty() && t != UNAVAILABLE
}

pub(super) fn effort_enables_reasoning(value: &Res<'_>) -> bool {
    let effort = go_lower(trim_space(&value.bytes()));
    !matches!(effort.as_slice(), b"" | b"none" | b"0" | b"false")
}

// ---------------------------------------------------------------------------------------
// Request conversion

/// convertResponsesToolChoiceWithIndex.
pub(super) fn tool_choice(choice: &Res<'_>, index: &ToolIndex) -> Vec<u8> {
    if !choice.is_object() {
        return choice.raw.to_vec();
    }
    let kind = choice.get("type").bytes();
    if kind.as_ref() != b"function" && kind.as_ref() != b"custom" {
        return choice.raw.to_vec();
    }
    let name = ["function.name", "custom.name", "name"]
        .iter()
        .map(|p| choice.get(*p).bytes().into_owned())
        .find(|n| !n.is_empty())
        .unwrap_or_default();
    if name.is_empty() {
        return choice.raw.to_vec();
    }
    let namespace = ["namespace", "function.namespace", "custom.namespace"]
        .iter()
        .map(|p| trim_space(&choice.get(*p).bytes()).to_vec())
        .find(|n| !n.is_empty())
        .unwrap_or_default();
    let name = if namespace.is_empty() {
        index.canonical_name(&name)
    } else {
        index.namespace_name(&namespace, &name)
    };
    let mut out = br#"{"type":"function","function":{"name":""}}"#.to_vec();
    gj::set_str(&mut out, "function.name", &name);
    out
}

/// convertResponsesTextFormatToChatResponseFormat.
pub(super) fn response_format(format: &Res<'_>) -> Option<Vec<u8>> {
    let kind = format.get("type").bytes();
    match kind.as_ref() {
        b"text" | b"json_object" => {
            let mut out = br#"{"type":""}"#.to_vec();
            gj::set_str(&mut out, "type", &kind);
            Some(out)
        }
        b"json_schema" => {
            let mut out = br#"{"type":"json_schema","json_schema":{}}"#.to_vec();
            for field in ["name", "description", "strict"] {
                let value = format.get(field);
                if value.exists() {
                    AnyValue::from_res(&value).set(&mut out, &format!("json_schema.{field}"));
                }
            }
            let schema = format.get("schema");
            if schema.exists() {
                gj::set_raw(&mut out, "json_schema.schema", &schema.raw);
            }
            Some(out)
        }
        _ => None,
    }
}

/// Message content part of an input message (text, video, image).
pub(super) fn message_part(item: &Res<'_>) -> Option<Vec<u8>> {
    let kind = item.get("type").bytes();
    let kind: &[u8] = if kind.is_empty() { b"input_text" } else { &kind };
    match kind {
        b"input_text" | b"output_text" => Some(text_content_part(&item.get("text").bytes())),
        b"input_video" | b"video_url" => {
            let mut part = br#"{"type":"video_url","video_url":{}}"#.to_vec();
            let video = item.get("video_url");
            if video.is_object() {
                gj::set_raw(&mut part, "video_url", &video.raw);
            } else if video.exists() {
                gj::set_raw(&mut part, "video_url.url", &video.raw);
            }
            let processing = item.get("processing");
            if processing.exists() {
                gj::set_raw(&mut part, "video_url.processing", &processing.raw);
            }
            Some(part)
        }
        b"input_image" => {
            let mut part = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
            gj::set_str(&mut part, "image_url.url", item.get("image_url").bytes());
            let (detail, ok) = image_detail(&item.get("detail"));
            if ok && !detail.is_empty() {
                gj::set_str(&mut part, "image_url.detail", &detail);
            }
            Some(part)
        }
        b"input_file" => input_file_part(item),
        b"input_audio" => input_audio_part(item),
        _ => None,
    }
}

/// responsesInputFileToChatPart: None without a file id or inline bytes, because Chat
/// Completions has no field for a bare url.
fn input_file_part(item: &Res<'_>) -> Option<Vec<u8>> {
    let id = item.get("file_id").bytes();
    let data = item.get("file_data").bytes();
    if id.is_empty() && data.is_empty() {
        return None;
    }
    let mut part = br#"{"type":"file","file":{}}"#.to_vec();
    if !id.is_empty() {
        gj::set_str(&mut part, "file.file_id", &id);
    }
    if !data.is_empty() {
        gj::set_str(&mut part, "file.file_data", &data);
    }
    let filename = item.get("filename").bytes();
    if !filename.is_empty() {
        gj::set_str(&mut part, "file.filename", &filename);
    }
    Some(part)
}

/// responsesInputAudioToChatPart: None without bytes.
fn input_audio_part(item: &Res<'_>) -> Option<Vec<u8>> {
    let audio = item.get("input_audio");
    let mut data = audio.get("data").bytes().into_owned();
    if data.is_empty() {
        data = item.get("data").bytes().into_owned();
    }
    if data.is_empty() {
        return None;
    }
    let mut format = audio.get("format").bytes().into_owned();
    if format.is_empty() {
        format = item.get("format").bytes().into_owned();
    }
    let mut part = br#"{"type":"input_audio","input_audio":{"data":""}}"#.to_vec();
    gj::set_str(&mut part, "input_audio.data", &data);
    if !format.is_empty() {
        gj::set_str(&mut part, "input_audio.format", &format);
    }
    Some(part)
}
