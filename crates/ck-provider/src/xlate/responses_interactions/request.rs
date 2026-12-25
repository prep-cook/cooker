//! The Responses request as an Interactions request.

use super::*;

/// setJSONValue: a string holding valid JSON is set raw (untrimmed).
pub(crate) fn set_json_value(out: &mut Vec<u8>, path: &str, value: &Res<'_>, fallback: &[u8]) {
    if !value.exists() {
        gj::set_raw(out, path, fallback);
    } else if value.kind == Kind::String {
        let text = value.bytes();
        if gj::valid(&text) {
            gj::set_raw(out, path, &text);
        } else {
            gj::set_str(out, path, &text);
        }
    } else {
        gj::set_raw(out, path, &value.raw);
    }
}

/// The tool name of a Responses item, qualified by its namespace.
fn qualified_name(item: &Res<'_>) -> Vec<u8> {
    let name = string(&item.get("name"));
    let namespace = string(&item.get("namespace"));
    if !namespace.is_empty() && !name.is_empty() {
        qualify_namespace_name(&namespace, &name)
    } else {
        name
    }
}

pub(super) fn call_id(item: &Res<'_>) -> Vec<u8> {
    first_nonblank(&[&item.get("call_id").bytes(), &item.get("id").bytes()])
}

// ---------------------------------------------------------------------------------------
// Responses request -> Interactions request

/// ConvertOpenAIResponsesRequestToInteractions.
pub(crate) fn responses_to_interactions(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, crate::xlate::Error> {
    let mut drops = UserTurnDrops::default();
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","input":[]}"#.to_vec();
    let model = request_model(model, &root);
    gj::set_str(&mut out, "model", &model);
    let stream_value = root.get("stream");
    if stream_value.exists() {
        gj::set_bool(&mut out, "stream", stream_value.bool());
    } else if stream {
        gj::set_bool(&mut out, "stream", true);
    }
    let instructions = root.get("instructions");
    if instructions.exists() {
        gj::set_str(&mut out, "system_instruction", instructions_text(&instructions));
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
    let agent_config = root.get("agent_config");
    if agent_config.exists() {
        gj::set_raw(&mut out, "agent_config", &agent_config.raw);
    }
    let antigravity = is_antigravity(&model);
    let devin = is_devin(&model) || !antigravity;
    let input = root.get("input");
    if input.exists() {
        set_input(&mut out, &input, antigravity, &mut drops);
    }
    append_tools(&mut out, &root, antigravity, devin);
    copy_tool_choice(&mut out, &root.get("tool_choice"), antigravity, devin);
    let effort = root.get("reasoning.effort");
    if effort.kind == Kind::String {
        gj::set_str(
            &mut out,
            "generation_config.thinking_level",
            go_lower(trim_space(&effort.bytes())),
        );
    }
    let summary = root.get("reasoning.summary");
    if summary.kind == Kind::String {
        gj::set_str(&mut out, "generation_config.thinking_summaries", summary.bytes());
    }
    let format = first_existing(&root, &["response_format", "text.format"]);
    if format.exists() {
        gj::set_raw(&mut out, "response_format", &format.raw);
    }
    set_generation_limits(&mut out, &root, antigravity);
    drops.result().map(|()| out)
}

/// The token limit and sampling knobs; Antigravity takes only the limit, in `agent_config`.
fn set_generation_limits(out: &mut Vec<u8>, root: &Res<'_>, antigravity: bool) {
    let max = first_existing(root, &["max_output_tokens", "max_tokens", "max_completion_tokens"]);
    if antigravity {
        if max.exists() && !root.get("agent_config.max_total_tokens").exists() {
            gj::set_int(out, "agent_config.max_total_tokens", max.int());
        }
        for knob in [
            "temperature",
            "top_p",
            "top_k",
            "stop_sequences",
            "max_output_tokens",
            "presence_penalty",
            "frequency_penalty",
            "candidate_count",
        ] {
            gj::delete(out, &format!("generation_config.{knob}"));
        }
    } else {
        if max.exists() {
            gj::set_int(out, "generation_config.max_output_tokens", max.int());
        }
        for key in ["temperature", "top_p", "presence_penalty", "frequency_penalty"] {
            let value = root.get(key);
            if value.exists() {
                gj::set_f64(out, &format!("generation_config.{key}"), value.float());
            }
        }
        let stop = root.get("stop");
        if stop.exists() {
            gj::set_raw(out, "generation_config.stop_sequences", &stop.raw);
        }
    }
}

/// The `tool_choice` of a Responses request as the Interactions generation config's.
fn copy_tool_choice(out: &mut Vec<u8>, choice: &Res<'_>, antigravity: bool, devin: bool) {
    if !choice.exists() {
        return;
    }
    if !choice.is_object() {
        gj::set_raw(out, "generation_config.tool_choice", &choice.raw);
        return;
    }
    let mut name = first_nonblank(&[
        &choice.get("function.name").bytes(),
        &choice.get("name").bytes(),
        &choice.get("custom.name").bytes(),
    ]);
    let namespace = first_nonblank(&[
        &choice.get("namespace").bytes(),
        &choice.get("function.namespace").bytes(),
        &choice.get("custom.namespace").bytes(),
    ]);
    if !namespace.is_empty() && !name.is_empty() {
        name = qualify_namespace_name(&namespace, &name);
    }
    if devin && (is_devin_automation_update(&namespace, &name) || is_devin_automation_update(b"", &name)) {
        return;
    }
    if antigravity && !name.is_empty() {
        name = antigravity_name_to_upstream(&name);
    }
    let mut raw = choice.raw.to_vec();
    if !name.is_empty() {
        for path in ["function.name", "name", "custom.name"] {
            if choice.get(path).exists() {
                gj::set_str(&mut raw, path, &name);
                break;
            }
        }
    }
    gj::set_raw(out, "generation_config.tool_choice", raw);
}

/// responsesInstructionsText.
fn instructions_text(instructions: &Res<'_>) -> Vec<u8> {
    if instructions.kind == Kind::String {
        return string(instructions);
    }
    let text = instructions.get("text");
    if text.exists() {
        return string(&text);
    }
    let parts = instructions.get("content");
    if parts.is_array() {
        let mut out = vec![];
        parts.each(|_, part| {
            out.extend_from_slice(&part.get("text").bytes());
            true
        });
        return out;
    }
    string(instructions)
}

/// setResponsesInputOnInteractions.
fn set_input(out: &mut Vec<u8>, input: &Res<'_>, antigravity: bool, drops: &mut UserTurnDrops) {
    let mut names: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut items = vec![];
    if input.kind == Kind::String {
        items.push(text_step("user_input", &input.bytes()));
    } else if input.is_array() {
        input.each(|_, item| {
            items.extend(input_item(&item, &mut names, antigravity, drops));
            true
        });
    } else if input.is_object() {
        items.extend(input_item(input, &mut names, antigravity, drops));
    }
    if !items.is_empty() {
        gj::set_raw(out, "input", gj::join(&items));
    }
}

/// responsesUserTurnDrops: `drops` when the item is the user's own turn. A system or
/// developer message is also sent as a user_input step but is never refused and never
/// hides an emptied turn.
fn user_turn_drops<'d>(role: &[u8], drops: &'d mut UserTurnDrops) -> Option<&'d mut UserTurnDrops> {
    matches!(role, b"" | b"user").then_some(drops)
}

/// responsesInputItemToInteractions.
fn input_item(
    item: &Res<'_>,
    names: &mut HashMap<Vec<u8>, Vec<u8>>,
    antigravity: bool,
    drops: &mut UserTurnDrops,
) -> Option<Vec<u8>> {
    let kind = string(&item.get("type"));
    match kind.as_slice() {
        b"message" => {
            let role = item.get("role").bytes();
            let model = matches!(role.as_ref(), b"assistant" | b"model");
            let step_type = if model { "model_output" } else { "user_input" };
            let mut step = br#"{"type":"","content":[]}"#.to_vec();
            gj::set_str(&mut step, "type", step_type);
            let drops = if model { None } else { user_turn_drops(&role, drops) };
            append_content(&mut step, &item.get("content"), drops);
            Some(step)
        }
        b"function_call" | b"custom_tool_call" => {
            let id = call_id(item);
            let name = qualified_name(item);
            if !id.is_empty() && !name.is_empty() {
                names.insert(id, name);
            }
            Some(function_call_step(item, antigravity, kind == b"custom_tool_call"))
        }
        b"function_call_output" | b"custom_tool_call_output" => Some(function_output_step(item, names, antigravity)),
        b"input_text" | b"output_text" | b"text" => {
            let step_type = if kind == b"output_text" {
                "model_output"
            } else {
                "user_input"
            };
            Some(text_step(step_type, &item.get("text").bytes()))
        }
        b"input_image" | b"output_image" | b"input_file" | b"input_audio" | b"input_video" => {
            let output = kind == b"output_image";
            let step_type = if output { "model_output" } else { "user_input" };
            let mut step = br#"{"type":"","content":[]}"#.to_vec();
            gj::set_str(&mut step, "type", step_type);
            append_content(&mut step, item, (!output).then_some(drops));
            Some(step)
        }
        _ => {
            let content = item.get("content");
            if !content.exists() {
                return None;
            }
            let mut step = br#"{"type":"user_input","content":[]}"#.to_vec();
            append_content(&mut step, &content, user_turn_drops(&item.get("role").bytes(), drops));
            Some(step)
        }
    }
}

/// appendResponsesContentToInteractions. `drops` (the user's own turn only) closes the
/// turn: an attachment that cannot be sent is recorded, and any sendable part keeps
/// the turn; an empty text part is forwarded but is not sendable.
fn append_content(step: &mut Vec<u8>, content: &Res<'_>, mut drops: Option<&mut UserTurnDrops>) {
    let mut items = vec![];
    let mut sendable = 0;
    let mut add = |part: &Res<'_>| match content_part(part) {
        Some(converted) => {
            if gj::get(&converted, "type").bytes().as_ref() != b"text"
                || !gj::get(&converted, "text").bytes().is_empty()
            {
                sendable += 1;
            }
            items.push(converted);
        }
        None => {
            // A file id, a part without bytes and a video have no Interactions counterpart.
            let kind = part.get("type").bytes();
            if let Some(drops) = drops.as_deref_mut()
                && matches!(kind.as_ref(), b"input_file" | b"input_audio" | b"input_video")
            {
                drops.drop_part(&String::from_utf8_lossy(&kind));
            }
        }
    };
    if content.kind == Kind::String {
        let mut part = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut part, "text", content.bytes());
        items.push(part);
        if !content.bytes().is_empty() {
            sendable += 1;
        }
    } else if content.is_array() {
        content.each(|_, part| {
            add(&part);
            true
        });
    } else if content.is_object() {
        add(content);
    }
    if let Some(drops) = drops {
        drops.end_turn(sendable);
    }
    gj::set_items(step, "content", &items);
}

/// responsesContentPartToInteractions.
pub(crate) fn content_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let text_part = |text: &[u8]| {
        let mut out = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut out, "text", text);
        out
    };
    match part.get("type").bytes().as_ref() {
        b"input_text" | b"output_text" | b"text" => return Some(text_part(&part.get("text").bytes())),
        b"input_image" | b"output_image" => return Some(image_part(part)),
        b"input_file" => return file_part(part),
        b"input_audio" => return audio_part(part),
        _ => {}
    }
    let text = part.get("text");
    text.exists().then(|| text_part(&text.bytes()))
}

/// responsesFilePartToInteractions: an input_file as an Interactions document, or None
/// for a bare file_id, which only the OpenAI side can resolve.
fn file_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let filename = string(&part.get("filename"));
    let fallback = first_nonblank(&[&part.get("mime_type").bytes(), &part.get("mimeType").bytes()]);
    let mut out = br#"{"type":"document"}"#.to_vec();
    if !filename.is_empty() {
        gj::set_str(&mut out, "filename", &filename);
    }
    let mut has_content = false;
    if let Some((mime, data)) = normalize_openai_file_data(&filename, &fallback, &part.get("file_data").bytes()) {
        gj::set_str(&mut out, "mime_type", &mime);
        gj::set_str(&mut out, "data", &data);
        has_content = true;
    }
    let url = part.get("file_url").bytes();
    if !url.is_empty() {
        gj::set_str(&mut out, "file_url", &url);
        has_content = true;
    }
    has_content.then_some(out)
}

/// responsesAudioPartToInteractions: an input_audio with inline bytes.
fn audio_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let audio = part.get("input_audio");
    let data = first_nonblank(&[&audio.get("data").bytes(), &part.get("data").bytes()]);
    if data.is_empty() {
        return None;
    }
    let mut out = br#"{"type":"audio","data":""}"#.to_vec();
    gj::set_str(&mut out, "data", &data);
    let format = first_nonblank(&[&audio.get("format").bytes(), &part.get("format").bytes()]);
    if !format.is_empty() {
        let mime = match go_lower(trim_space(&format)).as_slice() {
            b"wav" => "audio/wav",
            b"flac" => "audio/flac",
            b"opus" => "audio/opus",
            b"pcm16" => "audio/pcm",
            _ => "audio/mpeg",
        };
        gj::set_str(&mut out, "mime_type", mime);
    }
    Some(out)
}

/// parseDataURL (Responses package): any `data:` URL with a comma; the MIME type
/// defaults to application/octet-stream.
fn parse_data_url(value: &[u8]) -> Option<(&[u8], &[u8])> {
    let rest = value.strip_prefix(b"data:")?;
    let comma = rest.iter().position(|&c| c == b',')?;
    let header = &rest[..comma];
    let mime = &header[..header.iter().position(|&c| c == b';').unwrap_or(header.len())];
    let mime: &[u8] = if mime.is_empty() {
        b"application/octet-stream"
    } else {
        mime
    };
    Some((mime, &rest[comma + 1..]))
}

/// responsesImagePartToInteractions.
fn image_part(part: &Res<'_>) -> Vec<u8> {
    let mut out = br#"{"type":"image"}"#.to_vec();
    let url = first_nonblank(&[&part.get("image_url").bytes(), &part.get("url").bytes()]);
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

/// responsesFunctionCallToInteractions / responsesCustomToolCallToInteractions.
pub(crate) fn function_call_step(item: &Res<'_>, antigravity: bool, custom: bool) -> Vec<u8> {
    let mut out = br#"{"type":"function_call","name":"","arguments":{}}"#.to_vec();
    let mut name = qualified_name(item);
    if antigravity {
        name = antigravity_name_to_upstream(&name);
    }
    gj::set_str(&mut out, "name", &name);
    let id = call_id(item);
    if !id.is_empty() {
        gj::set_str(&mut out, "call_id", &id);
    }
    let input = item.get("input");
    if custom && input.exists() {
        gj::set_str(&mut out, "arguments.input", input.bytes());
    } else {
        set_json_value(&mut out, "arguments", &item.get("arguments"), b"{}");
    }
    out
}

/// responsesFunctionOutputToInteractions.
fn function_output_step(item: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>, antigravity: bool) -> Vec<u8> {
    let mut out = br#"{"type":"function_result","name":"","result":{}}"#.to_vec();
    let id = call_id(item);
    let mut name = qualified_name(item);
    if name.is_empty() && !id.is_empty() {
        name = names.get(&id).cloned().unwrap_or_default();
    }
    if !name.is_empty() {
        if antigravity {
            name = antigravity_name_to_upstream(&name);
        }
        gj::set_str(&mut out, "name", &name);
    }
    if !id.is_empty() {
        gj::set_str(&mut out, "call_id", &id);
    }
    set_json_value(&mut out, "result", &first_existing(item, &["output", "result"]), b"{}");
    out
}

const CUSTOM_PARAMETERS: &[u8] = br#"{"type":"object","properties":{"input":{"type":"string"}},"required":["input"]}"#;

/// appendResponsesToolsToInteractions: the winning declaration per tool name.
fn append_tools(out: &mut Vec<u8>, root: &Res<'_>, antigravity: bool, devin: bool) {
    if !root.exists() {
        return;
    }
    let wrapped;
    let target = if root.is_array() {
        wrapped = [&b"{\"tools\":"[..], &root.raw, b"}"].concat();
        gj::parse(&wrapped)
    } else {
        root.clone()
    };
    let descriptors = tools::descriptors(&target);
    if descriptors.is_empty() {
        return;
    }
    let winners = tools::winners(&descriptors);
    let mut seen: HashSet<&[u8]> = HashSet::new();
    let mut items = vec![];
    for descriptor in &descriptors {
        if winners.get(&descriptor.name) != Some(&descriptor.order) || !seen.insert(&descriptor.name) {
            continue;
        }
        if devin
            && (is_devin_automation_update(&descriptor.namespace, &descriptor.local_name)
                || is_devin_automation_update(b"", &descriptor.name))
        {
            continue;
        }
        let mut name = descriptor.name.clone();
        if antigravity {
            name = antigravity_name_to_upstream(&name);
        }
        let mut item = br#"{"type":"function","name":""}"#.to_vec();
        gj::set_str(&mut item, "name", &name);
        let patch = apply_patch::is_custom_tool(&descriptor.tool);
        let mut desc = if patch {
            apply_patch::description(&descriptor.tool)
        } else {
            tools::tool_description(&descriptor.tool)
        };
        if !desc.is_empty() {
            if devin {
                desc = sanitize_devin_description(&descriptor.name, desc);
                if !descriptor.local_name.is_empty() && descriptor.local_name != descriptor.name {
                    desc = sanitize_devin_description(&descriptor.local_name, desc);
                }
            }
            gj::set_str(&mut item, "description", &desc);
        }
        if patch {
            gj::set_raw(&mut item, "parameters", apply_patch::PARAMETERS);
        } else if descriptor.custom {
            gj::set_raw(&mut item, "parameters", CUSTOM_PARAMETERS);
        } else if let Some(params) = tools::tool_parameters(&descriptor.tool) {
            gj::set_raw(&mut item, "parameters", &params.raw);
        }
        items.push(item);
    }
    if !items.is_empty() {
        gj::set_raw(out, "tools", gj::join(&items));
    }
}
