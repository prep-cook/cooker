//! OpenAI Chat Completions request -> Gemini generateContent request
//! (internal/translator/gemini/openai/chat-completions/gemini_openai_request.go).

use crate::json::{self as gj, Kind, Res};
pub(crate) use crate::xlate::antigravity_support::gemini_chat_request::*;
use crate::xlate::{
    Registered,
    common::{self, UserTurnDrops, gemini_part_is_sendable, go_lower, sanitize_function_name, trim_space},
    gemini_chat_response as response,
    gemini_gemini::attach_default_safety_settings,
};
use std::collections::HashMap;

mod tools;
use tools::apply_tools;

pub static PAIR: Registered = registered!(
    OpenAI -> Gemini,
    request: |ctx, body| convert(ctx.model, body),
    non_stream: response::non_stream,
    go_stream: response::go_stream,
    token_count: None,
);

const SKIP_SIGNATURE: &[u8] = b"skip_thought_signature_validator";

pub(crate) fn inline_data_part(mime: &[u8], data: &[u8]) -> Vec<u8> {
    let mut part = br#"{"inlineData":{"mime_type":"","data":""}}"#.to_vec();
    gj::set_str(&mut part, "inlineData.mime_type", mime);
    gj::set_str(&mut part, "inlineData.data", data);
    part
}

/// A `data:<mime>;base64,<data>` URL as an inline-data part. Go slices without checking
/// the scheme: after the first five bytes, the text before `;` is the MIME type and the
/// text after the next seven bytes (`base64,`) is the data.
fn data_url_part(url: &[u8]) -> Option<Vec<u8>> {
    if url.len() <= 5 {
        return None;
    }
    let rest = &url[5..];
    let semi = rest.iter().position(|&c| c == b';')?;
    let tail = &rest[semi + 1..];
    (tail.len() > 7).then(|| inline_data_part(&rest[..semi], &tail[7..]))
}

fn demoted_text(text: Vec<u8>, demoted: bool) -> Vec<u8> {
    if !demoted || trim_space(&text).is_empty() {
        return text;
    }
    common::system_reminder_text(&text)
}

/// openAIToolCallGeminiThoughtSignature.
fn tool_call_signature(call: &Res<'_>) -> Vec<u8> {
    use crate::signature::{BlockKind, gemini_replay_signature_or_bypass};
    for path in [
        "extra_content.google.thought_signature",
        "function.extra_content.google.thought_signature",
        "thoughtSignature",
        "thought_signature",
    ] {
        let sig = call.get(path);
        if sig.exists() {
            return gemini_replay_signature_or_bypass(sig.bytes(), BlockKind::GeminiFunctionCall).into_bytes();
        }
    }
    SKIP_SIGNATURE.to_vec()
}

fn is_number(r: &Res<'_>) -> bool {
    r.kind == Kind::Number
}

/// ConvertOpenAIRequestToGemini.
pub(crate) fn convert(model: &str, raw: &[u8]) -> Result<Vec<u8>, crate::xlate::Error> {
    let mut drops = UserTurnDrops::default();
    let mut out = br#"{"contents":[]}"#.to_vec();
    gj::set_str(&mut out, "model", model);

    apply_generation_config(&mut out, raw);
    apply_output_modalities(&mut out, raw);

    let messages = gj::get(raw, "messages");
    if messages.is_array() {
        let (system, contents) = convert_messages(&messages.array(), &mut drops);
        if !system.is_empty() {
            gj::set_raw(&mut out, "systemInstruction", content_node("user", &system));
        }
        let mut contents = contents;
        if contents
            .last()
            .is_some_and(|c| gj::get(c, "role").bytes().as_ref() == b"model")
        {
            contents.pop();
        }
        gj::set_items(&mut out, "contents", &contents);
    }

    apply_tools(&mut out, raw);
    let out = attach_default_safety_settings(out, "safetySettings");
    drops.result().map(|()| out)
}

/// The request's own `generationConfig` with the effort, sampling, limit and response
/// format fields over it.
fn apply_generation_config(out: &mut Vec<u8>, raw: &[u8]) {
    let config = gj::get(raw, "generationConfig");
    if config.exists() {
        gj::set_raw(out, "generationConfig", &config.raw);
    }
    let effort = gj::get(raw, "reasoning_effort");
    if effort.exists() {
        let effort = go_lower(trim_space(&effort.bytes()));
        if effort == b"auto" {
            gj::set_int(out, "generationConfig.thinkingConfig.thinkingBudget", -1);
        } else if !effort.is_empty() {
            gj::set_str(out, "generationConfig.thinkingConfig.thinkingLevel", effort);
        }
    }
    for (from, to) in [
        ("temperature", "generationConfig.temperature"),
        ("top_p", "generationConfig.topP"),
        ("top_k", "generationConfig.topK"),
    ] {
        let v = gj::get(raw, from);
        if is_number(&v) {
            gj::set_f64(out, to, v.num);
        }
    }
    let max_tokens = gj::get(raw, "max_tokens");
    let max_completion = gj::get(raw, "max_completion_tokens");
    if is_number(&max_tokens) {
        gj::set_f64(out, "generationConfig.maxOutputTokens", max_tokens.num);
    } else if is_number(&max_completion) {
        gj::set_f64(out, "generationConfig.maxOutputTokens", max_completion.num);
    }
    let n = gj::get(raw, "n");
    if is_number(&n) && n.int() > 1 {
        gj::set_int(out, "generationConfig.candidateCount", n.int());
    }
    apply_response_format(out, raw);
}

fn apply_output_modalities(out: &mut Vec<u8>, raw: &[u8]) {
    let modalities = gj::get(raw, "modalities");
    if modalities.is_array() {
        let mods: Vec<&str> = modalities
            .array()
            .iter()
            .filter_map(|m| match go_lower(&m.bytes()).as_slice() {
                b"text" => Some("TEXT"),
                b"image" => Some("IMAGE"),
                _ => None,
            })
            .collect();
        if !mods.is_empty() {
            gj::set_strs(out, "generationConfig.responseModalities", &mods);
        }
    }
    let image_config = gj::get(raw, "image_config");
    if image_config.is_object() {
        for (from, to) in [
            ("aspect_ratio", "generationConfig.imageConfig.aspectRatio"),
            ("image_size", "generationConfig.imageConfig.imageSize"),
        ] {
            let v = image_config.get(from);
            if v.kind == Kind::String {
                gj::set_str(out, to, &v.s);
            }
        }
    }
}

fn apply_response_format(out: &mut Vec<u8>, raw: &[u8]) {
    let format = gj::get(raw, "response_format");
    if !format.exists() {
        return;
    }
    match go_lower(trim_space(&format.get("type").bytes())).as_slice() {
        b"json_object" => {
            gj::set_str(out, "generationConfig.responseMimeType", "application/json");
        }
        b"json_schema" => {
            gj::set_str(out, "generationConfig.responseMimeType", "application/json");
            gj::delete(out, "generationConfig.responseSchema");
            let schema = format.get("json_schema.schema");
            if schema.exists() {
                gj::set_raw(out, "generationConfig.responseJsonSchema", &schema.raw);
            }
        }
        _ => {}
    }
}

/// The parts of a user (or demoted system) message; an attachment Gemini cannot
/// receive is recorded in `drops`.
fn user_parts(content: &Res<'_>, demoted: bool, drops: &mut UserTurnDrops) -> Vec<Vec<u8>> {
    let mut parts = vec![];
    if content.kind == Kind::String {
        parts.push(text_part(&demoted_text(content.s.to_vec(), demoted)));
    } else if content.is_object() && content.get("type").bytes().as_ref() == b"text" {
        parts.push(text_part(&demoted_text(
            content.get("text").bytes().into_owned(),
            demoted,
        )));
    } else if content.is_array() {
        for item in content.array() {
            match item.get("type").bytes().as_ref() {
                b"text" => {
                    let text = item.get("text").bytes().into_owned();
                    if !text.is_empty() {
                        parts.push(text_part(&demoted_text(text, demoted)));
                    }
                }
                // Only a base64 data URL can be inlined; a remote URL has no equivalent here.
                kind @ (b"image_url" | b"video_url") => {
                    let kind = if kind == b"image_url" { "image_url" } else { "video_url" };
                    let url = item.get(&format!("{kind}.url")).bytes();
                    match common::normalize_openai_file_data(b"", b"", &url) {
                        Some((mime, data)) => parts.push(inline_data_part(&mime, &data)),
                        None => drops.drop_part(kind),
                    }
                }
                b"file" => {
                    let filename = item.get("file.filename").bytes();
                    let data = item.get("file.file_data").bytes();
                    match common::normalize_openai_file_data(&filename, b"", &data) {
                        Some((mime, data)) => parts.push(inline_data_part(&mime, &data)),
                        None => drops.drop_part("file"),
                    }
                }
                b"input_audio" => {
                    let data = item.get("input_audio.data").bytes();
                    if data.is_empty() {
                        drops.drop_part("input_audio");
                    } else {
                        let mime = audio_mime(&item.get("input_audio.format").bytes());
                        parts.push(inline_data_part(&mime, &data));
                    }
                }
                _ => {}
            }
        }
    }
    parts
}

/// The system instruction parts and the contents for `messages`.
fn convert_messages(arr: &[Res<'_>], drops: &mut UserTurnDrops) -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut system = vec![];
    let mut contents = vec![];
    let mut in_conversation = false;
    for (i, m) in arr.iter().enumerate() {
        let role = m.get("role").bytes().into_owned();
        let content = m.get("content");
        let system_like = role == b"system" || role == b"developer";
        if system_like && arr.len() > 1 && !in_conversation {
            if content.kind == Kind::String {
                system.push(text_part(&content.s));
            } else if content.is_object() && content.get("type").bytes().as_ref() == b"text" {
                system.push(text_part(&content.get("text").bytes()));
            } else if content.is_array() {
                for item in content.array() {
                    system.push(text_part(&item.get("text").bytes()));
                }
            }
        } else if role == b"user" || system_like {
            in_conversation = true;
            let parts = user_parts(&content, system_like, drops);
            // Whitespace-only text is forwarded but never keeps an emptied turn alive.
            drops.end_turn(parts.iter().filter(|p| gemini_part_is_sendable(p)).count());
            if !parts.is_empty() {
                contents.push(content_node("user", &parts));
            }
        } else if role == b"assistant" {
            in_conversation = true;
            assistant(arr, i, m, &content, &mut contents);
        }
    }
    (system, contents)
}

fn assistant(arr: &[Res<'_>], i: usize, m: &Res<'_>, content: &Res<'_>, contents: &mut Vec<Vec<u8>>) {
    let mut parts = vec![];
    let reasoning = m.get("reasoning_content");
    if reasoning.kind == Kind::String && !reasoning.s.is_empty() {
        let mut part = text_part(&reasoning.s);
        gj::set_bool(&mut part, "thought", true);
        parts.push(part);
    }
    if content.kind == Kind::String && !content.s.is_empty() {
        parts.push(text_part(&content.s));
    } else if content.is_array() {
        for item in content.array() {
            match item.get("type").bytes().as_ref() {
                b"text" => {
                    let text = item.get("text").bytes();
                    if !text.is_empty() {
                        parts.push(text_part(&text));
                    }
                }
                b"image_url" => parts.extend(data_url_part(&item.get("image_url.url").bytes())),
                _ => {}
            }
        }
    }
    let calls = m.get("tool_calls");
    if !calls.is_array() {
        if !parts.is_empty() {
            contents.push(content_node("model", &parts));
        }
        return;
    }
    let mut called: Vec<(Vec<u8>, Vec<u8>)> = vec![];
    for call in calls.array() {
        if call.get("type").bytes().as_ref() != b"function" {
            continue;
        }
        let name = sanitize_function_name(&call.get("function.name").bytes());
        if name.is_empty() {
            continue;
        }
        let mut part = br#"{"functionCall":{"name":""}}"#.to_vec();
        gj::set_str(&mut part, "functionCall.name", &name);
        gj::set_raw(&mut part, "functionCall.args", call.get("function.arguments").bytes());
        gj::set_str(&mut part, "thoughtSignature", tool_call_signature(&call));
        parts.push(part);
        called.push((call.get("id").bytes().into_owned(), name));
    }
    if !parts.is_empty() {
        contents.push(content_node("model", &parts));
    }
    let mut responses: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for next in &arr[i + 1..] {
        let role = next.get("role").bytes();
        if role.as_ref() == b"assistant" {
            break;
        }
        if role.as_ref() == b"tool" {
            let id = next.get("tool_call_id").bytes().into_owned();
            if !id.is_empty() {
                responses.insert(id, next.get("content").raw.to_vec());
            }
        }
    }
    let mut response_parts = vec![];
    for (id, name) in &called {
        let mut part = br#"{"functionResponse":{"name":"","response":{"result":""}}}"#.to_vec();
        gj::set_str(&mut part, "functionResponse.name", name);
        let response = responses
            .get(id)
            .filter(|r| !r.is_empty())
            .map_or(&b"{}"[..], Vec::as_slice);
        // sjson stores a []byte value as a JSON string.
        gj::set_str(&mut part, "functionResponse.response.result", response);
        response_parts.push(part);
    }
    if !response_parts.is_empty() {
        contents.push(content_node("user", &response_parts));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_modalities_keep_the_request_generation_config() {
        let raw = br#"{"messages":[{"role":"user","content":"draw"}],"generationConfig":{"temperature":0.5},"modalities":["image"]}"#;
        let out = convert("gemini-3-flash-image", raw).unwrap();
        assert_eq!(gj::get(&out, "generationConfig.temperature").num, 0.5);
        let modalities = gj::get(&out, "generationConfig.responseModalities");
        assert_eq!(modalities.raw(), br#"["IMAGE"]"#);
    }
}
