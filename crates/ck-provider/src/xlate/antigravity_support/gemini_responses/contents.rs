//! Content blocks, tool outputs and the shaping of Gemini contents.

use super::*;

/// openAIResponsesPartFromBlock: a `file_data` part for remote URLs, else an
/// `inline_data` part.
pub(super) fn part_from_block(block: &Res<'_>) -> Option<Vec<u8>> {
    let kind = go_lower(trim_space(&field(block, "type")));
    let url = first_non_empty(
        block,
        &[
            "video_url.url",
            "video_url",
            "audio_url.url",
            "audio_url",
            "image_url.url",
            "image_url",
            "file_url.url",
            "file_url",
            "file.file_url",
            "url",
        ],
    );
    if is_remote_url(&url) {
        let mut filename = first_non_empty(block, &["filename", "file.filename"]);
        if filename.is_empty() {
            filename = url_path_base(&url);
        }
        let format = first_non_generic(
            block,
            &[
                "format",
                "mime_type",
                "input_video.format",
                "input_video.mime_type",
                "video.format",
                "video.mime_type",
                "input_audio.format",
                "input_audio.mime_type",
                "audio.format",
                "audio.mime_type",
                "input_image.format",
                "input_image.mime_type",
                "image.format",
                "image.mime_type",
                "file.format",
                "file.mime_type",
            ],
        );
        let from_ext = |mime_of: fn(&[u8]) -> Vec<u8>, default: &[u8]| {
            let mut mime = vec![];
            if !format.is_empty() && !is_generic_mime(&format) {
                mime = mime_of(&format);
            } else if !filename.is_empty() {
                let ext = ext_lower(&filename);
                if !ext.is_empty() {
                    mime = mime_of(&ext);
                }
            }
            if is_generic_mime(&mime) {
                mime = default.to_vec();
            }
            mime
        };
        let mime = match kind.as_slice() {
            b"input_video" | b"video_url" | b"video" => from_ext(video_mime, b"video/mp4"),
            b"input_audio" | b"audio" => from_ext(audio_mime, b"audio/wav"),
            b"input_image" | b"image_url" | b"image" => image_mime(&format, &filename),
            _ => {
                let mut mime = if format.is_empty() {
                    vec![]
                } else {
                    format_to_mime(&format)
                };
                if is_generic_mime(&mime) && !filename.is_empty() {
                    let ext = ext_lower(&filename);
                    if !ext.is_empty() {
                        mime = format_to_mime(&ext);
                    }
                }
                if is_generic_mime(&mime) {
                    mime = b"application/octet-stream".to_vec();
                }
                mime
            }
        };
        return Some(file_data_part(&mime, &url));
    }
    media_from_block(block).map(|(mime, data)| inline_data_part(&mime, &data))
}

/// parseOpenAIResponsesArrayOutput: (result, is_raw, image parts) of an array tool output.
fn parse_array_output(output: &Res<'_>) -> (Vec<u8>, bool, Vec<Vec<u8>>) {
    let mut images = vec![];
    // (text, is_text, raw)
    let mut entries: Vec<(Vec<u8>, bool, Vec<u8>)> = vec![];
    let (mut has_content_block, mut has_non_text) = (false, false);
    output.each(|_, block| {
        if let Some((mime, data)) = media_from_block(&block) {
            has_content_block = true;
            images.push(inline_data_part(&mime, &data));
            return true;
        }
        let kind = block.get("type").bytes();
        if matches!(kind.as_ref(), b"input_text" | b"output_text" | b"text") {
            has_content_block = true;
            entries.push((field(&block, "text").into_owned(), true, block.raw.to_vec()));
        } else if block.kind == Kind::String {
            entries.push((block.s.to_vec(), true, block.raw.to_vec()));
        } else {
            has_non_text = true;
            entries.push((block.raw.to_vec(), false, block.raw.to_vec()));
        }
        true
    });
    if !has_content_block {
        return (output.raw.to_vec(), true, vec![]);
    }
    match entries.len() {
        0 => (vec![], false, images),
        1 => {
            let (text, is_text, raw) = entries.pop().unwrap();
            if is_text {
                (text, false, images)
            } else {
                (raw, true, images)
            }
        }
        _ if !has_non_text => (
            entries.iter().map(|e| e.0.clone()).collect::<Vec<_>>().join(&b'\n'),
            false,
            images,
        ),
        _ => (
            gj::join(&entries.iter().map(|e| e.2.clone()).collect::<Vec<_>>()),
            true,
            images,
        ),
    }
}

/// buildOpenAIResponsesSynthesizedFunctionResponsePart: an interrupted call's response.
pub(super) fn synthesized_function_response(call_id: &[u8], names: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let name = names
        .get(call_id)
        .filter(|n| !n.is_empty())
        .cloned()
        .unwrap_or_else(|| b"unknown".to_vec());
    let mut part = br#"{"functionResponse":{"name":"","response":{"result":"call interrupted, no output"}}}"#.to_vec();
    gj::set_str(&mut part, "functionResponse.name", sanitize_function_name(&name));
    if !call_id.is_empty() {
        gj::set_str(&mut part, "functionResponse.id", call_id);
    }
    part
}

pub(super) fn has_matching_output(items: &[Res<'_>], call_id: &[u8]) -> bool {
    !call_id.is_empty() && items.iter().any(|i| is_tool_output(i) && extract_call_id(i) == call_id)
}

pub(super) fn has_subsequent_turn(items: &[Res<'_>]) -> bool {
    items.iter().any(|item| {
        let kind = item_type(item);
        kind == b"message" || (kind.is_empty() && !field(item, "role").is_empty()) || is_tool_call(item)
    })
}

/// buildOpenAIResponsesStandaloneToolOutputTextParts: an orphan tool output as user text.
pub(super) fn standalone_output_text_parts(item: &Res<'_>) -> Vec<Vec<u8>> {
    let output = item.get("output");
    if !output.exists() {
        return vec![];
    }
    if output.is_array() {
        let mut parts = vec![];
        output.each(|_, part| {
            let text = field(&part, "text");
            if !trim_space(&text).is_empty() {
                parts.push(text_part(&text));
            }
            true
        });
        return parts;
    }
    let text = output.bytes();
    if trim_space(&text).is_empty() {
        vec![]
    } else {
        vec![text_part(&text)]
    }
}

/// buildOpenAIResponsesFunctionResponseParts.
pub(super) fn function_response_part(item: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let call_id = extract_call_id(item);
    let name = match names.get(&call_id) {
        Some(name) => name.clone(),
        None => {
            let name = trimmed(item, "name");
            if name.is_empty() { b"unknown".to_vec() } else { name }
        }
    };
    let mut part = br#"{"functionResponse":{"name":"","response":{}}}"#.to_vec();
    gj::set_str(&mut part, "functionResponse.name", sanitize_function_name(&name));
    gj::set_str(&mut part, "functionResponse.id", &call_id);
    let output = item.get("output");
    if output.kind == Kind::String {
        if output.s.is_empty() || output.s.as_ref() == b"null" {
            return part;
        }
        gj::set_str(&mut part, "functionResponse.response.result", &output.s);
        return part;
    }
    let mut images = vec![];
    if output.is_array() {
        let (result, raw, imgs) = parse_array_output(&output);
        images = imgs;
        if raw {
            set_function_response_raw(&mut part, "functionResponse.response.result", &result);
        } else {
            gj::set_str(&mut part, "functionResponse.response.result", &result);
        }
    } else if output.is_object() {
        if let Some((mime, data)) = media_from_block(&output) {
            images.push(inline_data_part(&mime, &data));
            gj::set_str(&mut part, "functionResponse.response.result", "");
        } else {
            set_function_response_result(&mut part, "functionResponse.response.result", &output);
        }
    } else if !output.raw.is_empty() && output.raw.as_ref() != b"null" {
        gj::set_str(&mut part, "functionResponse.response.result", output.bytes());
    }
    for image in images {
        let inline = gj::get(&image, "inline_data");
        let file = gj::get(&image, "file_data");
        if inline.exists() {
            let mut data = br#"{"inlineData":{"mimeType":"","data":""}}"#.to_vec();
            gj::set_str(&mut data, "inlineData.mimeType", field(&inline, "mime_type"));
            gj::set_str(&mut data, "inlineData.data", field(&inline, "data"));
            gj::set_raw(&mut part, "functionResponse.parts.-1", data);
        } else if file.exists() {
            let mut data = br#"{"fileData":{"mimeType":"","fileUri":""}}"#.to_vec();
            gj::set_str(&mut data, "fileData.mimeType", field(&file, "mime_type"));
            gj::set_str(&mut data, "fileData.fileUri", field(&file, "file_uri"));
            gj::set_raw(&mut part, "functionResponse.parts.-1", data);
        }
    }
    part
}

/// orderOpenAIResponsesFunctionCallOutputs: outputs in pending-call order, then the rest.
pub(super) fn order_outputs<'a>(outputs: &[Res<'a>], pending: &[Vec<u8>]) -> Vec<Res<'a>> {
    let mut ordered = Vec::with_capacity(outputs.len());
    let mut used = vec![false; outputs.len()];
    for id in pending {
        if let Some(m) = (0..outputs.len()).find(|&i| !used[i] && extract_call_id(&outputs[i]) == *id) {
            used[m] = true;
            ordered.push(outputs[m].clone());
        }
    }
    ordered.extend(outputs.iter().zip(&used).filter(|(_, u)| !**u).map(|(o, _)| o.clone()));
    ordered
}

pub(super) fn model_content(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut content = br#"{"role":"model","parts":[]}"#.to_vec();
    gj::set_raw(&mut content, "parts", gj::join(parts));
    content
}

/// buildOpenAIResponsesEmptyReasoningFunctionCallModelContent.
pub(super) fn empty_reasoning_function_call_content(
    item: &Res<'_>,
    signature: &[u8],
    forward: &HashMap<Vec<u8>, Vec<u8>>,
) -> Vec<u8> {
    let mut thought = br#"{"text":"","thought":true,"thoughtSignature":""}"#.to_vec();
    gj::set_str(&mut thought, "thoughtSignature", signature);
    model_content(&[thought, function_call_part(item, signature, forward)])
}

/// buildOpenAIResponsesReasoningFunctionCallModelContent.
pub(super) fn reasoning_function_call_content(
    thought_text: &[u8],
    item: &Res<'_>,
    signature: &[u8],
    forward: &HashMap<Vec<u8>, Vec<u8>>,
) -> Vec<u8> {
    let mut parts = vec![];
    if !thought_text.is_empty() {
        let mut thought = br#"{"text":"","thought":true}"#.to_vec();
        gj::set_str(&mut thought, "text", thought_text);
        parts.push(thought);
    }
    parts.push(function_call_part(item, signature, forward));
    model_content(&parts)
}

/// buildOpenAIResponsesReasoningModelContent (`None`: nothing to send).
pub(super) fn reasoning_model_content(
    thought_text: &[u8],
    visible_text: &[u8],
    signature: &[u8],
    native: bool,
) -> Option<Vec<u8>> {
    let mut content = br#"{"role":"model","parts":[]}"#.to_vec();
    let real_signature = !signature.is_empty() && signature != BYPASS_SIGNATURE;
    let mut parts = vec![];
    if native {
        if thought_text.is_empty() && visible_text.is_empty() {
            if !real_signature {
                return None;
            }
            let mut carrier = br#"{"text":"","thoughtSignature":""}"#.to_vec();
            gj::set_str(&mut carrier, "thoughtSignature", signature);
            parts.push(carrier);
        } else {
            if !thought_text.is_empty() {
                let mut thought = br#"{"text":"","thought":true}"#.to_vec();
                gj::set_str(&mut thought, "text", thought_text);
                if visible_text.is_empty() && real_signature {
                    gj::set_str(&mut thought, "thoughtSignature", signature);
                }
                parts.push(thought);
            }
            if !visible_text.is_empty() {
                let mut visible = text_part(visible_text);
                if real_signature {
                    gj::set_str(&mut visible, "thoughtSignature", signature);
                }
                parts.push(visible);
            }
        }
    } else {
        let mut thought = br#"{"text":"","thought":true}"#.to_vec();
        gj::set_str(&mut thought, "text", thought_text);
        if real_signature {
            gj::set_str(&mut thought, "thoughtSignature", signature);
        }
        parts.push(thought);
    }
    gj::set_items(&mut content, "parts", &parts);
    Some(content)
}

/// openAIResponsesGeminiThoughtSignature.
pub(super) fn gemini_thought_signature(raw: &[u8]) -> Vec<u8> {
    sig::compatible_signature_for_provider_block(Provider::Gemini, raw, BlockKind::GeminiModelPart)
        .map(String::into_bytes)
        .unwrap_or_default()
}

/// coalesceAdjacentOpenAIResponsesModelContents: consecutive model turns share one.
pub(super) fn coalesce_model_contents(contents: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let is_model = |c: &[u8]| eq_fold(trim_space(&gj::get(c, "role").bytes()), "model");
    let mut coalesced: Vec<Vec<u8>> = Vec::with_capacity(contents.len());
    for content in contents {
        let parts = gj::get(&content, "parts");
        match coalesced.last_mut() {
            Some(last) if is_model(&content) && is_model(last) && parts.is_array() => {
                let extra: Vec<Vec<u8>> = parts.array().iter().map(|p| p.raw.to_vec()).collect();
                if !extra.is_empty() {
                    let mut existing: Vec<Vec<u8>> = vec![];
                    gj::get(last, "parts").each(|_, p| {
                        existing.push(p.raw.to_vec());
                        true
                    });
                    existing.extend(extra);
                    gj::set_items(last, "parts", &existing);
                }
            }
            _ => coalesced.push(content),
        }
    }
    coalesced
}

/// common.MergeAdjacentGeminiUserContents: drops contents without parts and merges
/// consecutive user turns that hold no function responses.
pub(crate) fn merge_adjacent_user_contents(contents: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    if contents.len() <= 1 {
        return contents;
    }
    let mut merged: Vec<Vec<u8>> = vec![];
    for content in contents {
        if content.is_empty() {
            continue;
        }
        let parts = gj::get(&content, "parts");
        if !parts.is_array() || parts.raw.as_ref() == b"[]" || !parts.get("0").exists() {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && gj::get(last, "role").bytes().as_ref() == b"user"
            && gj::get(&content, "role").bytes().as_ref() == b"user"
            && !crate::xlate::antigravity_support::gemini_gemini::has_function_response(last)
            && !crate::xlate::antigravity_support::gemini_gemini::has_function_response(&content)
        {
            let mut combined: Vec<Vec<u8>> = gj::get(last, "parts").array().iter().map(|p| p.raw.to_vec()).collect();
            combined.extend(parts.array().iter().map(|p| p.raw.to_vec()));
            if let Ok(updated) = gj::try_set_raw(last, "parts", gj::join(&combined)) {
                *last = updated;
                continue;
            }
        }
        merged.push(content);
    }
    merged
}

/// stripTrailingOpenAIResponsesModelPrefill: a final plain-text model turn is a prefill.
pub(super) fn strip_trailing_model_prefill(payload: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&payload, "contents");
    if !contents.is_array() {
        return payload;
    }
    let items = contents.array();
    let Some(last) = items.last() else {
        return payload;
    };
    let parts = last.get("parts");
    if last.get("role").bytes().as_ref() != b"model" || !parts.is_array() {
        return payload;
    }
    if parts.array().iter().any(|p| {
        p.get("thought").bool() || p.get("functionCall").exists() || !trimmed(p, "thoughtSignature").is_empty()
    }) {
        return payload;
    }
    let kept: Vec<Vec<u8>> = items[..items.len() - 1].iter().map(|c| c.raw.to_vec()).collect();
    let mut out = payload.clone();
    if kept.is_empty() {
        return match gj::try_set_raw(&payload, "contents", b"[]") {
            Ok(updated) => updated,
            Err(_) => payload,
        };
    }
    gj::set_items(&mut out, "contents", &kept);
    out
}

/// applyOpenAIResponsesTextFormatToGemini.
pub(super) fn apply_text_format(out: &mut Vec<u8>, root: &Res<'_>) {
    let format = root.get("text.format");
    if !format.exists() {
        return;
    }
    match go_lower(trim_space(&format.get("type").bytes())).as_slice() {
        b"json_object" => {
            gj::set_str(out, "generationConfig.responseMimeType", "application/json");
        }
        b"json_schema" => {
            gj::set_str(out, "generationConfig.responseMimeType", "application/json");
            let mut schema = format.get("schema");
            if !schema.exists() {
                schema = format.get("json_schema.schema");
            }
            if schema.exists() {
                gj::set_raw(out, "generationConfig.responseJsonSchema", &schema.raw);
            }
        }
        _ => {}
    }
}

/// strings.EqualFold.
pub(super) fn eq_fold(value: &[u8], token: &str) -> bool {
    use crate::gostr::GoStr;
    String::from_utf8_lossy(value).go_eq_fold(token)
}

/// isResponsesAttachmentPartType: a part that carries a file, image, audio or video.
pub(super) fn is_attachment_part_type(kind: &[u8]) -> bool {
    matches!(
        go_lower(trim_space(kind)).as_slice(),
        b"input_image"
            | b"image_url"
            | b"image"
            | b"input_audio"
            | b"audio"
            | b"input_video"
            | b"video_url"
            | b"video"
            | b"input_file"
            | b"file"
    )
}

pub(super) fn effective_role(role: &[u8]) -> Vec<u8> {
    if role.is_empty() {
        return b"user".to_vec();
    }
    match go_lower(role).as_slice() {
        b"assistant" | b"model" => b"model".to_vec(),
        other => other.to_vec(),
    }
}
