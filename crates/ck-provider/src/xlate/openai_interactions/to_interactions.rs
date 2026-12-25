//! The Chat Completions request as an Interactions request.

use super::*;

// ---------------------------------------------------------------------------------------
// OpenAI Chat request -> Interactions request

/// ConvertOpenAIRequestToInteractions.
pub(crate) fn openai_to_interactions(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, crate::xlate::Error> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","input":[]}"#.to_vec();
    let model = first_nonblank(&[model.as_bytes(), &root.get("model").bytes()]);
    gj::set_str(&mut out, "model", &model);
    let stream_value = root.get("stream");
    if stream_value.exists() {
        gj::set_bool(&mut out, "stream", stream_value.bool());
    } else if stream {
        gj::set_bool(&mut out, "stream", true);
    }
    let previous = first_nonblank(&[
        &root.get("previous_response_id").bytes(),
        &root.get("previous_interaction_id").bytes(),
    ]);
    if !previous.is_empty() {
        gj::set_str(&mut out, "previous_interaction_id", &previous);
    }
    let environment = first_nonblank(&[&root.get("environment_id").bytes(), &root.get("environment.id").bytes()]);
    if !environment.is_empty() {
        gj::set_str(&mut out, "environment_id", &environment);
    }
    copy_raw(&mut out, "agent_config", &root.get("agent_config"));
    let antigravity = is_antigravity(&model);
    let refused = append_messages(&mut out, &root.get("messages"), antigravity);
    copy_generation_config(&mut out, &root, antigravity);
    let tools = root.get("tools");
    if tools.is_array() {
        let mut items = vec![];
        tools.each(|_, tool| {
            items.extend(tool_to_interactions(&tool, antigravity));
            true
        });
        if !items.is_empty() {
            gj::set_raw(&mut out, "tools", gj::join(&items));
        }
    }
    refused.map(|()| out)
}

/// appendOpenAIMessagesToInteractions, with the refusal of a user turn left empty by
/// a file or audio part Interactions cannot receive.
fn append_messages(out: &mut Vec<u8>, messages: &Res<'_>, antigravity: bool) -> Result<(), crate::xlate::Error> {
    if !messages.is_array() {
        return Ok(());
    }
    let mut drops = UserTurnDrops::default();
    let mut items = vec![];
    let mut system = vec![];
    let mut names: std::collections::HashMap<Vec<u8>, Vec<u8>> = std::collections::HashMap::new();
    messages.each(|_, message| {
        let role = go_lower(trim_space(&message.get("role").bytes()));
        match role.as_slice() {
            b"system" | b"developer" => {
                let text = chat_content_text(&message.get("content"));
                if !text.is_empty() {
                    if !system.is_empty() {
                        system.push(b'\n');
                    }
                    system.extend_from_slice(&text);
                }
            }
            b"assistant" => {
                let reasoning = message.get("reasoning_content");
                if reasoning.exists() {
                    for text in reasoning_texts(&reasoning) {
                        items.push(text_step("thought", &text));
                    }
                }
                items.extend(content_step("model_output", &message.get("content"), None));
                let calls = message.get("tool_calls");
                if calls.is_array() {
                    calls.each(|_, call| {
                        let id = string(&call.get("id"));
                        let name = string(&call.get("function.name"));
                        if !id.is_empty() && !name.is_empty() {
                            names.insert(id, name);
                        }
                        items.extend(tool_call_step(&call, antigravity));
                        true
                    });
                }
            }
            b"tool" | b"function" => items.push(tool_result(&message, antigravity, &names)),
            _ => items.extend(content_step("user_input", &message.get("content"), Some(&mut drops))),
        }
        true
    });
    if !system.is_empty() {
        gj::set_str(out, "system_instruction", &system);
    }
    gj::set_items(out, "input", &items);
    drops.result()
}

/// interactionsTextStep.
pub(crate) fn text_step(kind: &str, text: &[u8]) -> Vec<u8> {
    let mut step = br#"{"type":"","content":[{"type":"text","text":""}]}"#.to_vec();
    gj::set_str(&mut step, "type", kind);
    gj::set_str(&mut step, "content.0.text", text);
    step
}

/// openAIReasoningTexts.
pub(crate) fn reasoning_texts(reasoning: &Res<'_>) -> Vec<Vec<u8>> {
    if reasoning.kind == Kind::String {
        let text = string(reasoning);
        return if text.is_empty() { vec![] } else { vec![text] };
    }
    let mut texts = vec![];
    if reasoning.is_array() {
        reasoning.each(|_, item| {
            let text = first_nonblank(&[&item.get("text").bytes(), &item.get("content").bytes()]);
            if !text.is_empty() {
                texts.push(text);
            }
            true
        });
    }
    texts
}

/// setRawJSONValue.
fn set_raw_json_value(out: &mut Vec<u8>, path: &str, value: &Res<'_>, fallback: &[u8]) {
    if !value.exists() {
        gj::set_raw(out, path, fallback);
        return;
    }
    let text = value.bytes();
    let raw = trim_space(&text);
    if value.kind == Kind::String && gj::valid(raw) {
        gj::set_raw(out, path, raw);
    } else if value.kind == Kind::String {
        gj::set_str(out, path, &text);
    } else {
        gj::set_raw(out, path, &value.raw);
    }
}

/// openAIToolCallToInteractionsStep.
pub(crate) fn tool_call_step(call: &Res<'_>, antigravity: bool) -> Option<Vec<u8>> {
    let kind = call.get("type").bytes();
    if !kind.is_empty() && kind.as_ref() != b"function" {
        return None;
    }
    let function = call.get("function");
    if !function.exists() {
        return None;
    }
    let mut step = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
    let id = string(&call.get("id"));
    if !id.is_empty() {
        gj::set_str(&mut step, "id", &id);
    }
    let mut name = string(&function.get("name"));
    if antigravity {
        name = antigravity_name_to_upstream(&name);
    }
    gj::set_str(&mut step, "name", &name);
    set_raw_json_value(&mut step, "arguments", &function.get("arguments"), b"{}");
    Some(step)
}

/// openAIChatContentStep. `drops` (user content only) closes the user turn: an
/// attachment that cannot be sent is recorded, and any sendable part keeps the turn;
/// an empty text part is forwarded but is not sendable.
fn content_step(kind: &str, content: &Res<'_>, mut drops: Option<&mut UserTurnDrops>) -> Option<Vec<u8>> {
    let mut items = vec![];
    let mut sendable = 0;
    if content.kind == Kind::String {
        let text = string(content);
        if !text.is_empty() {
            let mut part = br#"{"type":"text","text":""}"#.to_vec();
            gj::set_str(&mut part, "text", &text);
            items.push(part);
            sendable += 1;
        }
    } else {
        let mut add = |part: &Res<'_>| match chat_part_to_interactions(part) {
            Some(converted) => {
                if gj::get(&converted, "type").bytes().as_ref() != b"text"
                    || !gj::get(&converted, "text").bytes().is_empty()
                {
                    sendable += 1;
                }
                items.push(converted);
            }
            None => {
                let kind = chat_part_type(part);
                if let Some(drops) = drops.as_deref_mut()
                    && matches!(
                        kind.as_slice(),
                        b"file" | b"input_file" | b"document" | b"input_audio" | b"audio"
                    )
                {
                    drops.drop_part(&String::from_utf8_lossy(&kind));
                }
            }
        };
        if content.is_array() {
            content.each(|_, part| {
                add(&part);
                true
            });
        } else if content.is_object() {
            add(content);
        }
    }
    if let Some(drops) = drops {
        drops.end_turn(sendable);
    }
    if items.is_empty() {
        return None;
    }
    let mut step = br#"{"type":"","content":[]}"#.to_vec();
    gj::set_str(&mut step, "type", kind);
    gj::set_raw(&mut step, "content", gj::join(&items));
    Some(step)
}

/// openAIInputAudioMIMEType.
fn input_audio_mime(format: &[u8]) -> &'static str {
    match go_lower(trim_space(format)).as_slice() {
        b"wav" => "audio/wav",
        b"flac" => "audio/flac",
        b"opus" => "audio/opus",
        b"pcm16" => "audio/pcm",
        _ => "audio/mpeg",
    }
}

/// openAIChatPartType.
fn chat_part_type(part: &Res<'_>) -> Vec<u8> {
    let kind = go_lower(trim_space(&part.get("type").bytes()));
    if kind.is_empty() && part.get("text").exists() {
        return b"text".to_vec();
    }
    kind
}

/// openAIChatContentPartToInteractions.
fn chat_part_to_interactions(part: &Res<'_>) -> Option<Vec<u8>> {
    match chat_part_type(part).as_slice() {
        b"text" | b"input_text" | b"output_text" => {
            let mut out = br#"{"type":"text","text":""}"#.to_vec();
            gj::set_str(&mut out, "text", part.get("text").bytes());
            Some(out)
        }
        b"image_url" | b"input_image" | b"image" => Some(chat_image_part(part)),
        b"input_audio" | b"audio" => {
            let audio = part.get("input_audio");
            let data = first_nonblank(&[&audio.get("data").bytes(), &part.get("data").bytes()]);
            if data.is_empty() {
                return None;
            }
            let mut out = br#"{"type":"audio","data":""}"#.to_vec();
            gj::set_str(&mut out, "data", &data);
            let format = first_nonblank(&[&audio.get("format").bytes(), &part.get("format").bytes()]);
            if !format.is_empty() {
                gj::set_str(&mut out, "mime_type", input_audio_mime(&format));
            }
            Some(out)
        }
        b"file" | b"input_file" | b"document" => {
            let file = part.get("file");
            let filename = first_nonblank(&[&file.get("filename").bytes(), &part.get("filename").bytes()]);
            let fallback = first_nonblank(&[
                &file.get("mime_type").bytes(),
                &file.get("mimeType").bytes(),
                &part.get("mime_type").bytes(),
                &part.get("mimeType").bytes(),
            ]);
            let data = first_nonblank(&[
                &file.get("file_data").bytes(),
                &part.get("file_data").bytes(),
                &part.get("data").bytes(),
            ]);
            let url = first_nonblank(&[
                &file.get("file_url").bytes(),
                &part.get("file_url").bytes(),
                &part.get("url").bytes(),
            ]);
            let mut out = br#"{"type":"document"}"#.to_vec();
            if !filename.is_empty() {
                gj::set_str(&mut out, "filename", &filename);
            }
            let mut has_content = false;
            if let Some((mime, data)) = normalize_openai_file_data(&filename, &fallback, &data) {
                gj::set_str(&mut out, "mime_type", &mime);
                gj::set_str(&mut out, "data", &data);
                has_content = true;
            }
            if !url.is_empty() {
                gj::set_str(&mut out, "file_url", &url);
                has_content = true;
            }
            has_content.then_some(out)
        }
        _ => None,
    }
}

/// openAIChatParseDataURL: (MIME type, data) of a base64 `data:` URL.
pub(super) fn parse_data_url(value: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = value.strip_prefix(b"data:")?;
    let comma = rest.iter().position(|&c| c == b',')?;
    let (meta, data) = (&rest[..comma], &rest[comma + 1..]);
    let (mime, encoding) = match meta.iter().position(|&c| c == b';') {
        Some(i) => (&meta[..i], &meta[i + 1..]),
        None => (meta, &b""[..]),
    };
    use crate::gostr::GoStr;
    let base64 = String::from_utf8_lossy(encoding).go_eq_fold("base64");
    (base64 && !trim_space(mime).is_empty() && !data.is_empty()).then_some((mime, data))
}

/// openAIChatImagePartToInteractions.
fn chat_image_part(part: &Res<'_>) -> Vec<u8> {
    let mut out = br#"{"type":"image"}"#.to_vec();
    let url = first_nonblank(&[
        &part.get("image_url.url").bytes(),
        &part.get("image_url").bytes(),
        &part.get("url").bytes(),
    ]);
    if let Some((mime, data)) = parse_data_url(&url) {
        gj::set_str(&mut out, "mime_type", mime);
        gj::set_str(&mut out, "data", data);
        return out;
    }
    let data = string(&part.get("data"));
    if !data.is_empty() {
        gj::set_str(&mut out, "data", &data);
        let mime = string(&part.get("mime_type"));
        if !mime.is_empty() {
            gj::set_str(&mut out, "mime_type", &mime);
        }
        return out;
    }
    if !url.is_empty() {
        gj::set_str(&mut out, "image_url", &url);
    }
    out
}

/// openAIToolResultToInteractions.
fn tool_result(message: &Res<'_>, antigravity: bool, names: &std::collections::HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut out = br#"{"type":"function_result","result":""}"#.to_vec();
    let call_id = first_nonblank(&[&message.get("tool_call_id").bytes(), &message.get("id").bytes()]);
    if !call_id.is_empty() {
        gj::set_str(&mut out, "call_id", &call_id);
    }
    let mut name = string(&message.get("name"));
    if name.is_empty() && !call_id.is_empty() {
        name = names.get(&call_id).cloned().unwrap_or_default();
    }
    if !name.is_empty() {
        if antigravity {
            name = antigravity_name_to_upstream(&name);
        }
        gj::set_str(&mut out, "name", &name);
    }
    let content = message.get("content");
    if content.kind == Kind::String {
        gj::set_str(&mut out, "result", content.bytes());
    } else if content.exists() {
        gj::set_raw(&mut out, "result", &content.raw);
    }
    out
}

/// copyOpenAIChatGenerationConfigToInteractions.
fn copy_generation_config(out: &mut Vec<u8>, root: &Res<'_>, antigravity: bool) {
    if antigravity {
        let max = first_existing(root, &["max_completion_tokens", "max_tokens", "max_output_tokens"]);
        if max.exists() && !root.get("agent_config.max_total_tokens").exists() {
            gj::set_int(out, "agent_config.max_total_tokens", max.int());
        }
    } else {
        for (path, sources) in [
            (
                "generation_config.max_output_tokens",
                &["max_completion_tokens", "max_tokens"][..],
            ),
            ("generation_config.temperature", &["temperature"]),
            ("generation_config.top_p", &["top_p"]),
            ("generation_config.presence_penalty", &["presence_penalty"]),
            ("generation_config.frequency_penalty", &["frequency_penalty"]),
            ("generation_config.candidate_count", &["n"]),
            ("generation_config.stop_sequences", &["stop"]),
        ] {
            copy_raw(out, path, &first_existing(root, sources));
        }
    }
    let choice = root.get("tool_choice");
    if choice.exists() {
        let mut raw = choice.raw.to_vec();
        if antigravity && choice.is_object() {
            let function_name = string(&choice.get("function.name"));
            let name = string(&choice.get("name"));
            if !function_name.is_empty() {
                gj::set_str(&mut raw, "function.name", antigravity_name_to_upstream(&function_name));
            } else if !name.is_empty() {
                gj::set_str(&mut raw, "name", antigravity_name_to_upstream(&name));
            }
        }
        gj::set_raw(out, "generation_config.tool_choice", raw);
    }
    let effort = root.get("reasoning_effort");
    if effort.kind == Kind::String {
        gj::set_str(
            out,
            "generation_config.thinking_level",
            go_lower(trim_space(&effort.bytes())),
        );
    }
    copy_raw(out, "response_format", &root.get("response_format"));
    copy_raw(out, "response_modalities", &root.get("modalities"));
    let tier = root.get("service_tier");
    if tier.kind == Kind::String {
        gj::set_str(out, "service_tier", tier.bytes());
    }
}

/// openAIChatToolToInteractions.
fn tool_to_interactions(tool: &Res<'_>, antigravity: bool) -> Option<Vec<u8>> {
    let kind = go_lower(trim_space(&tool.get("type").bytes()));
    if !kind.is_empty() && kind != b"function" {
        return None;
    }
    let mut name = first_nonblank(&[&tool.get("function.name").bytes(), &tool.get("name").bytes()]);
    if name.is_empty() {
        return None;
    }
    if antigravity {
        name = antigravity_name_to_upstream(&name);
    }
    let mut out = br#"{"type":"function","name":""}"#.to_vec();
    gj::set_str(&mut out, "name", &name);
    let description = first_existing(tool, &["function.description", "description"]);
    if description.exists() {
        gj::set_str(&mut out, "description", description.bytes());
    }
    copy_raw(
        &mut out,
        "parameters",
        &first_existing(tool, &["function.parameters", "parameters"]),
    );
    Some(out)
}
