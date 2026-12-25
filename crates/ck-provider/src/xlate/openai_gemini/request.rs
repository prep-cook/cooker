//! The Gemini request as a Chat Completions request.

use super::*;

fn audio_format(mime: &[u8]) -> &'static str {
    match go_lower(trim_space(mime)).as_slice() {
        b"audio/wav" | b"audio/wave" | b"audio/x-wav" => "wav",
        b"audio/flac" => "flac",
        b"audio/opus" | b"audio/ogg" => "opus",
        b"audio/pcm" | b"audio/l16" => "pcm16",
        _ => "mp3",
    }
}

fn file_name(mime: &[u8]) -> &'static str {
    let lower = go_lower(trim_space(mime));
    match lower.as_slice() {
        b"application/pdf" => "document.pdf",
        b"text/plain" => "document.txt",
        b"text/csv" => "document.csv",
        b"application/json" => "document.json",
        b"application/xml" | b"text/xml" => "document.xml",
        _ if lower.starts_with(b"video/") => "video",
        _ => "document",
    }
}

fn url_part(kind: &str, url: &[u8]) -> Vec<u8> {
    let mut part = format!(r#"{{"type":"{kind}","{kind}":{{"url":""}}}}"#).into_bytes();
    gj::set_str(&mut part, &format!("{kind}.url"), url);
    part
}

/// openAIContentPartFromGeminiInlineData.
fn inline_data_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let inline = first_of(part, ["inlineData", "inline_data"]);
    if !inline.exists() {
        return None;
    }
    let mut mime = inline.get("mimeType").bytes().into_owned();
    if mime.is_empty() {
        mime = inline.get("mime_type").bytes().into_owned();
    }
    if mime.is_empty() {
        mime = b"application/octet-stream".to_vec();
    }
    let data = inline.get("data").bytes().into_owned();
    if data.is_empty() {
        return None;
    }
    let data_url = [b"data:", &mime[..], b";base64,", &data[..]].concat();
    let lower = go_lower(&mime);
    Some(if lower.starts_with(b"image/") {
        url_part("image_url", &data_url)
    } else if lower.starts_with(b"audio/") {
        let mut out = br#"{"type":"input_audio","input_audio":{"data":"","format":""}}"#.to_vec();
        gj::set_str(&mut out, "input_audio.data", &data);
        gj::set_str(&mut out, "input_audio.format", audio_format(&mime));
        out
    } else if lower.starts_with(b"video/") {
        url_part("video_url", &data_url)
    } else {
        let mut out = br#"{"type":"file","file":{"filename":"","file_data":""}}"#.to_vec();
        gj::set_str(&mut out, "file.filename", file_name(&mime));
        gj::set_str(&mut out, "file.file_data", &data);
        out
    })
}

/// openAIContentPartFromGeminiFileData.
fn file_data_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let file = first_of(part, ["fileData", "file_data"]);
    if !file.exists() {
        return None;
    }
    let mut uri = file.get("fileUri").bytes().into_owned();
    if uri.is_empty() {
        uri = file.get("file_uri").bytes().into_owned();
    }
    if uri.is_empty() {
        return None;
    }
    let mut mime = file.get("mimeType").bytes().into_owned();
    if mime.is_empty() {
        mime = file.get("mime_type").bytes().into_owned();
    }
    let lower = go_lower(&mime);
    if lower.starts_with(b"image/") {
        return Some(url_part("image_url", &uri));
    }
    if lower.starts_with(b"video/") {
        return Some(url_part("video_url", &uri));
    }
    if lower.starts_with(b"application/") || lower.starts_with(b"text/") {
        let mut out = br#"{"type":"file","file":{"filename":"","file_url":""}}"#.to_vec();
        gj::set_str(&mut out, "file.filename", file_name(&mime));
        gj::set_str(&mut out, "file.file_url", &uri);
        return Some(out);
    }
    let mut info = [&b"File: "[..], &uri].concat();
    if !mime.is_empty() {
        info.extend_from_slice(b" (Type: ");
        info.extend_from_slice(&mime);
        info.push(b')');
    }
    let mut out = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut out, "text", &info);
    Some(out)
}

/// deterministicToolCallID: `call_` + 12 bytes of sha256 over the call's position and
/// payload.
fn deterministic_id(kind: &str, msg: i64, part: i64, name: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut hasher = Sha256::new();
    hasher.update(format!("{kind}|{msg}|{part}|").as_bytes());
    hasher.update(name);
    hasher.update(b"|");
    hasher.update(payload);
    format!("call_{}", crate::xlate::common::hex(&hasher.finalize()[..12])).into_bytes()
}

/// explicitGeminiToolID.
fn explicit_id(node: &Res<'_>) -> Vec<u8> {
    ["id", "call_id", "callId"]
        .iter()
        .map(|k| trim_space(&node.get(*k).bytes()).to_vec())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// ConvertGeminiRequestToOpenAI.
pub(super) fn convert(model: &str, raw: &[u8], stream: bool) -> Vec<u8> {
    let mut out = br#"{"model":"","messages":[]}"#.to_vec();
    let root = gj::parse(raw);
    gj::set_str(&mut out, "model", model);

    let config = root.get("generationConfig");
    if config.exists() {
        set_generation_config(&mut out, &config);
    }
    gj::set_bool(&mut out, "stream", stream);
    let tier = root.get("service_tier");
    if tier.kind == Kind::String {
        gj::set_str(&mut out, "service_tier", &tier.s);
    }

    let mut messages: Vec<Vec<u8>> = vec![];
    let mut ids_by_name: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
    let system = first_of(&root, ["systemInstruction", "system_instruction"]);
    if system.exists() {
        messages.extend(system_message(&system));
    }

    let contents = root.get("contents");
    if contents.is_array() {
        for (msg_index, content) in contents.array().iter().enumerate() {
            push_content(&mut messages, content, msg_index as i64, &mut ids_by_name);
        }
    }
    gj::set_items(&mut out, "messages", &messages);

    let tools = root.get("tools");
    if tools.is_array() {
        set_tools(&mut out, &tools);
    }
    set_tool_choice(&mut out, &root);
    out
}

fn set_generation_config(out: &mut Vec<u8>, config: &Res<'_>) {
    let temperature = config.get("temperature");
    if temperature.exists() {
        gj::set_f64(out, "temperature", temperature.float());
    }
    let max_tokens = config.get("maxOutputTokens");
    if max_tokens.exists() {
        gj::set_int(out, "max_tokens", max_tokens.int());
    }
    let top_p = config.get("topP");
    if top_p.exists() {
        gj::set_f64(out, "top_p", top_p.float());
    }
    let top_k = config.get("topK");
    if top_k.exists() {
        gj::set_int(out, "top_k", top_k.int());
    }
    let stops = config.get("stopSequences");
    if stops.is_array() {
        let stops: Vec<Vec<u8>> = stops.array().iter().map(|s| s.bytes().into_owned()).collect();
        if !stops.is_empty() {
            gj::set_strs(out, "stop", &stops);
        }
    }
    let candidates = config.get("candidateCount");
    if candidates.exists() {
        gj::set_int(out, "n", candidates.int());
    }
    let modalities = config.get("responseModalities");
    if modalities.is_array() {
        set_modalities(out, &modalities);
    }
    let thinking = config.get("thinkingConfig");
    if thinking.is_object() {
        set_reasoning_effort(out, &thinking);
    }
}

fn set_modalities(out: &mut Vec<u8>, modalities: &Res<'_>) {
    let list: Vec<&str> = modalities
        .array()
        .iter()
        .filter_map(|m| match go_lower(trim_space(&m.bytes())).as_slice() {
            b"text" => Some("text"),
            b"image" => Some("image"),
            b"audio" => Some("audio"),
            _ => None,
        })
        .collect();
    if !list.is_empty() {
        gj::set_strs(out, "modalities", &list);
    }
}

fn set_reasoning_effort(out: &mut Vec<u8>, thinking: &Res<'_>) {
    let level = first_of(thinking, ["thinkingLevel", "thinking_level"]);
    if level.exists() {
        let effort = go_lower(trim_space(&level.bytes()));
        if !effort.is_empty() {
            gj::set_str(out, "reasoning_effort", &effort);
        }
    } else {
        let budget = first_of(thinking, ["thinkingBudget", "thinking_budget"]);
        if budget.exists()
            && let Some(level) = crate::thinking::convert_budget_to_level(budget.int())
        {
            gj::set_str(out, "reasoning_effort", level);
        }
    }
}

fn system_message(system: &Res<'_>) -> Option<Vec<u8>> {
    let mut items = vec![];
    let parts = system.get("parts");
    if parts.is_array() {
        parts.each(|_, part| {
            if is_gemini_thought_part(&part) {
                return true;
            }
            let text = part.get("text");
            if text.exists() {
                let mut item = br#"{"type":"text","text":""}"#.to_vec();
                gj::set_str(&mut item, "text", text.bytes());
                items.push(item);
            }
            items.extend(inline_data_part(&part));
            items.extend(file_data_part(&part));
            true
        });
    }
    if items.is_empty() {
        return None;
    }
    let mut message = br#"{"role":"system","content":[]}"#.to_vec();
    gj::set_raw(&mut message, "content", gj::join(&items));
    Some(message)
}

/// One `contents` entry: its tool responses first, then its own message.
fn push_content(
    messages: &mut Vec<Vec<u8>>,
    content: &Res<'_>,
    msg_index: i64,
    ids_by_name: &mut HashMap<Vec<u8>, Vec<Vec<u8>>>,
) {
    let mut role = content.get("role").bytes().into_owned();
    if role == b"model" {
        role = b"assistant".to_vec();
    }
    let mut message = br#"{"role":"","content":""}"#.to_vec();
    gj::set_str(&mut message, "role", &role);
    let mut text_only = true;
    let mut text = vec![];
    let mut items: Vec<Vec<u8>> = vec![];
    let mut calls: Vec<Vec<u8>> = vec![];
    let mut dropped_thought = false;
    let parts = content.get("parts");
    if parts.is_array() {
        for (part_index, part) in parts.array().iter().enumerate() {
            let part_index = part_index as i64;
            if is_gemini_thought_part(part) {
                dropped_thought = true;
                continue;
            }
            let part_text = part.get("text");
            if part_text.exists() {
                let value = part_text.bytes();
                text.extend_from_slice(&value);
                let mut item = br#"{"type":"text","text":""}"#.to_vec();
                gj::set_str(&mut item, "text", &value);
                items.push(item);
            }
            for media in [inline_data_part(part), file_data_part(part)].into_iter().flatten() {
                text_only = false;
                items.push(media);
            }
            let call = part.get("functionCall");
            if call.exists() {
                calls.push(function_call(&call, msg_index, part_index, ids_by_name));
            }
            let response = part.get("functionResponse");
            if response.exists() {
                messages.push(function_response(&response, msg_index, part_index, ids_by_name));
            }
        }
    }
    if !items.is_empty() {
        if text_only {
            gj::set_str(&mut message, "content", &text);
        } else {
            gj::set_raw(&mut message, "content", gj::join(&items));
        }
    }
    if !calls.is_empty() {
        gj::set_raw(&mut message, "tool_calls", gj::join(&calls));
    }
    if dropped_thought && items.is_empty() && calls.is_empty() {
        return;
    }
    messages.push(message);
}

/// A `functionCall` part as a tool call; its id is queued for the response of the same name.
fn function_call(
    call: &Res<'_>,
    msg_index: i64,
    part_index: i64,
    ids_by_name: &mut HashMap<Vec<u8>, Vec<Vec<u8>>>,
) -> Vec<u8> {
    let name = call.get("name").bytes().into_owned();
    let args = call.get("args");
    let args_raw = if args.exists() { args.raw.to_vec() } else { vec![] };
    let mut id = explicit_id(call);
    if id.is_empty() {
        id = deterministic_id("call", msg_index, part_index, &name, &args_raw);
    }
    ids_by_name.entry(name.clone()).or_default().push(id.clone());
    let mut tool_call = br#"{"id":"","type":"function","function":{"name":"","arguments":""}}"#.to_vec();
    gj::set_str(&mut tool_call, "id", &id);
    gj::set_str(&mut tool_call, "function.name", &name);
    let arguments: &[u8] = if args_raw.is_empty() { b"{}" } else { &args_raw };
    gj::set_str(&mut tool_call, "function.arguments", arguments);
    tool_call
}

/// A `functionResponse` part as a tool message.
fn function_response(
    response: &Res<'_>,
    msg_index: i64,
    part_index: i64,
    ids_by_name: &mut HashMap<Vec<u8>, Vec<Vec<u8>>>,
) -> Vec<u8> {
    let name = response.get("name").bytes().into_owned();
    let mut tool = br#"{"role":"tool","tool_call_id":"","content":""}"#.to_vec();
    let mut response_raw = vec![];
    let body = response.get("response");
    if body.exists() {
        let content_field = body.get("content");
        response_raw = if content_field.exists() {
            content_field.raw.to_vec()
        } else {
            body.raw.to_vec()
        };
        gj::set_str(&mut tool, "content", &response_raw);
    }
    let explicit = explicit_id(response);
    let queue = ids_by_name.entry(name.clone()).or_default();
    if !explicit.is_empty() {
        gj::set_str(&mut tool, "tool_call_id", &explicit);
        if let Some(position) = queue.iter().position(|id| *id == explicit) {
            queue.remove(position);
        }
    } else if !queue.is_empty() {
        let id = queue.remove(0);
        gj::set_str(&mut tool, "tool_call_id", &id);
    } else {
        let id = deterministic_id("response", msg_index, part_index, &name, &response_raw);
        gj::set_str(&mut tool, "tool_call_id", &id);
    }
    tool
}

fn set_tools(out: &mut Vec<u8>, tools: &Res<'_>) {
    let mut items = vec![];
    tools.each(|_, tool| {
        let declarations = tool.get("functionDeclarations");
        if declarations.is_array() {
            declarations.each(|_, declaration| {
                let mut item = br#"{"type":"function","function":{"name":"","description":""}}"#.to_vec();
                gj::set_str(&mut item, "function.name", declaration.get("name").bytes());
                gj::set_str(
                    &mut item,
                    "function.description",
                    declaration.get("description").bytes(),
                );
                let parameters = first_of(&declaration, ["parameters", "parametersJsonSchema"]);
                if parameters.exists() {
                    gj::set_raw(&mut item, "function.parameters", &parameters.raw);
                }
                items.push(item);
                true
            });
        }
        true
    });
    if !items.is_empty() {
        gj::set_raw(out, "tools", gj::join(&items));
    }
}

fn set_tool_choice(out: &mut Vec<u8>, root: &Res<'_>) {
    let calling = root.get("toolConfig.functionCallingConfig");
    if root.get("toolConfig").exists() && calling.exists() {
        match calling.get("mode").bytes().as_ref() {
            b"NONE" => {
                gj::set_str(out, "tool_choice", "none");
            }
            b"AUTO" => {
                gj::set_str(out, "tool_choice", "auto");
            }
            b"ANY" => {
                let allowed = calling.get("allowedFunctionNames");
                let names = allowed.array();
                if allowed.is_array() && names.len() == 1 {
                    let mut choice = br#"{"type":"function","function":{"name":""}}"#.to_vec();
                    gj::set_str(&mut choice, "function.name", names[0].bytes());
                    gj::set_raw(out, "tool_choice", choice);
                } else {
                    gj::set_str(out, "tool_choice", "required");
                }
            }
            _ => {}
        }
    }
}
