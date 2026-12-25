//! OpenAI Chat Completions <-> Gemini Interactions requests
//! (internal/translator/openai/interactions/chat-completions: openai_interactions_request.go
//! and interactions_openai_request.go). The response sides live in
//! [`crate::xlate::openai_interactions_response`].

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{UserTurnDrops, go_lower, normalize_openai_file_data, trim_space};
use crate::xlate::openai_interactions_response as response;
use crate::xlate::{Registered, gemini_interactions::first_existing};

mod to_interactions;
#[cfg(test)]
use to_interactions::parse_data_url;
pub(crate) use to_interactions::{openai_to_interactions, reasoning_texts, text_step, tool_call_step};

/// OpenAI client, Interactions upstream.
pub static OPENAI_TO_INTERACTIONS: Registered = registered!(
    OpenAI -> Interactions,
    request: |ctx, body| openai_to_interactions(ctx.model, body, ctx.stream),
    non_stream: response::interactions_to_openai_non_stream,
    go_stream: response::interactions_to_openai_stream,
    token_count: None,
);

/// Interactions client, OpenAI upstream.
pub static INTERACTIONS_TO_OPENAI: Registered = registered!(
    Interactions -> OpenAI,
    request: |ctx, body| Ok(interactions_to_openai(ctx.model, body, ctx.stream)),
    non_stream: response::openai_to_interactions_non_stream,
    go_stream: response::openai_to_interactions_stream,
    token_count: None,
);

/// firstNonEmpty: the first value that is not blank, as is.
pub(crate) fn first_nonblank(values: &[&[u8]]) -> Vec<u8> {
    values
        .iter()
        .find(|v| !trim_space(v).is_empty())
        .map(|v| v.to_vec())
        .unwrap_or_default()
}

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// isAntigravityModel.
pub(crate) fn is_antigravity(model: &[u8]) -> bool {
    go_lower(model).windows(11).any(|w| w == b"antigravity")
}

const EXTERNAL_TOOL_PREFIX: &[u8] = b"external_";

/// antigravityIntrinsicBase: the name, with every leading `external_` removed, is one
/// of the agent's sandbox tools.
fn antigravity_collides(mut name: &[u8]) -> bool {
    while let Some(base) = name.strip_prefix(EXTERNAL_TOOL_PREFIX) {
        name = base;
    }
    matches!(name, b"read_file" | b"write_file" | b"execute_code")
}

/// common.AntigravityToolNameToUpstream: a client tool whose prefix chain ends in a
/// sandbox tool name gets one more `external_`, so the mapping stays injective and real
/// `external_` names remain distinguishable.
pub(crate) fn antigravity_name_to_upstream(name: &[u8]) -> Vec<u8> {
    if antigravity_collides(name) {
        [EXTERNAL_TOOL_PREFIX, name].concat()
    } else {
        name.to_vec()
    }
}

/// common.AntigravityUpstreamToolNameToClient: strips the one `external_` the upstream
/// mapping added.
pub(crate) fn antigravity_name_to_client(name: &[u8]) -> Vec<u8> {
    match name.strip_prefix(EXTERNAL_TOOL_PREFIX) {
        Some(base) if antigravity_collides(base) => base.to_vec(),
        _ => name.to_vec(),
    }
}

/// jsonStringValue: a string's value, any other value's raw JSON, or the fallback.
pub(crate) fn json_string_value(value: &Res<'_>, fallback: &[u8]) -> Vec<u8> {
    if !value.exists() {
        fallback.to_vec()
    } else if value.kind == Kind::String {
        string(value)
    } else {
        value.raw.to_vec()
    }
}

/// copyNumber: the raw value when it exists.
fn copy_raw(out: &mut Vec<u8>, path: &str, value: &Res<'_>) {
    if value.exists() {
        gj::set_raw(out, path, &value.raw);
    }
}

/// openAIChatContentText.
fn chat_content_text(content: &Res<'_>) -> Vec<u8> {
    if content.kind == Kind::String {
        return string(content);
    }
    if content.is_object() {
        return string(&content.get("text"));
    }
    let mut out = vec![];
    if content.is_array() {
        content.each(|_, part| {
            out.extend_from_slice(&part.get("text").bytes());
            true
        });
    }
    out
}

// ---------------------------------------------------------------------------------------
// Interactions request -> OpenAI Chat request

/// ConvertInteractionsRequestToOpenAI.
pub(crate) fn interactions_to_openai(model: &str, raw: &[u8], stream: bool) -> Vec<u8> {
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","messages":[]}"#.to_vec();
    let model = first_nonblank(&[model.as_bytes(), &root.get("model").bytes()]);
    gj::set_str(&mut out, "model", &model);
    if stream || root.get("stream").bool() {
        gj::set_bool(&mut out, "stream", true);
    }
    let mut messages = vec![];
    let system = interactions_text(&root.get("system_instruction"));
    if !system.is_empty() {
        let mut message = br#"{"role":"system","content":""}"#.to_vec();
        gj::set_str(&mut message, "content", &system);
        messages.push(message);
    }
    let antigravity = is_antigravity(&model);
    let input = root.get("input");
    if input.kind == Kind::String {
        let mut message = br#"{"role":"user","content":""}"#.to_vec();
        gj::set_str(&mut message, "content", input.bytes());
        messages.push(message);
    } else if input.is_array() {
        input.each(|_, step| {
            messages.extend(step_to_message(&step, antigravity));
            true
        });
    } else if input.is_object() {
        messages.extend(step_to_message(&input, antigravity));
    }
    gj::set_items(&mut out, "messages", &messages);
    copy_tools_to_openai(&mut out, &root, antigravity);
    copy_generation_config_to_openai(&mut out, &root);
    copy_top_level(&mut out, &root);
    out
}

/// appendInteractionsStepToOpenAI.
fn step_to_message(step: &Res<'_>, antigravity: bool) -> Option<Vec<u8>> {
    match step.get("type").bytes().as_ref() {
        b"user_input" => Some(content_message(step, "user")),
        b"model_output" => Some(content_message(step, "assistant")),
        b"thought" => {
            let mut message = br#"{"role":"assistant","content":"","reasoning_content":""}"#.to_vec();
            gj::set_str(
                &mut message,
                "reasoning_content",
                interactions_text(&step.get("content")),
            );
            Some(message)
        }
        b"function_call" => {
            let mut message = br#"{"role":"assistant","content":"","tool_calls":[]}"#.to_vec();
            let mut call = br#"{"id":"","type":"function","function":{"name":"","arguments":"{}"}}"#.to_vec();
            let id = first_nonblank(&[&step.get("call_id").bytes(), &step.get("id").bytes(), b"call_0"]);
            gj::set_str(&mut call, "id", &id);
            let mut name = string(&step.get("name"));
            if antigravity {
                name = antigravity_name_to_client(&name);
            }
            gj::set_str(&mut call, "function.name", &name);
            gj::set_str(
                &mut call,
                "function.arguments",
                json_string_value(&step.get("arguments"), b"{}"),
            );
            gj::set_items(&mut message, "tool_calls", &[call]);
            Some(message)
        }
        b"function_result" => {
            let mut message = br#"{"role":"tool","tool_call_id":"","content":""}"#.to_vec();
            let id = first_nonblank(&[&step.get("call_id").bytes(), &step.get("id").bytes()]);
            gj::set_str(&mut message, "tool_call_id", &id);
            let result = first_existing(step, &["result", "output"]);
            gj::set_str(&mut message, "content", json_string_value(&result, b""));
            Some(message)
        }
        _ if step.kind == Kind::String => {
            let mut message = br#"{"role":"","content":""}"#.to_vec();
            gj::set_str(&mut message, "role", "user");
            gj::set_str(&mut message, "content", step.bytes());
            Some(message)
        }
        _ => None,
    }
}

/// appendInteractionsMessageToOpenAI with appendInteractionsContentToOpenAIMessage.
fn content_message(step: &Res<'_>, role: &str) -> Vec<u8> {
    let mut message = br#"{"role":"","content":""}"#.to_vec();
    gj::set_str(&mut message, "role", role);
    let content = step.get("content");
    if content.kind == Kind::String {
        gj::set_str(&mut message, "content", content.bytes());
        return message;
    }
    let mut items = vec![];
    let mut text_only = true;
    let mut text = vec![];
    let mut add = |part: &Res<'_>| {
        if let Some(converted) = content_part_to_openai(part) {
            if gj::get(&converted, "type").bytes().as_ref() == b"text" {
                text.extend_from_slice(&gj::get(&converted, "text").bytes());
            } else {
                text_only = false;
            }
            items.push(converted);
        }
    };
    if content.is_array() {
        content.each(|_, part| {
            add(&part);
            true
        });
    } else if content.is_object() {
        add(&content);
    }
    if !items.is_empty() {
        if text_only {
            gj::set_str(&mut message, "content", &text);
        } else {
            gj::set_raw(&mut message, "content", gj::join(&items));
        }
    }
    message
}

/// interactionsContentPartToOpenAI.
fn content_part_to_openai(part: &Res<'_>) -> Option<Vec<u8>> {
    let mut kind = string(&part.get("type"));
    if kind.is_empty() && part.get("text").exists() {
        kind = b"text".to_vec();
    }
    let mut out;
    match kind.as_slice() {
        b"text" => {
            out = br#"{"type":"text","text":""}"#.to_vec();
            gj::set_str(&mut out, "text", part.get("text").bytes());
        }
        b"image" => {
            out = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
            gj::set_str(
                &mut out,
                "image_url.url",
                media_data_url(part, b"application/octet-stream"),
            );
        }
        b"audio" => {
            out = br#"{"type":"input_audio","input_audio":{"data":"","format":""}}"#.to_vec();
            gj::set_str(&mut out, "input_audio.data", part.get("data").bytes());
            gj::set_str(
                &mut out,
                "input_audio.format",
                audio_format(&part.get("mime_type").bytes()),
            );
        }
        b"video" => {
            out = br#"{"type":"video_url","video_url":{"url":""}}"#.to_vec();
            gj::set_str(&mut out, "video_url.url", media_data_url(part, b"video/mp4"));
        }
        b"document" | b"file" => {
            out = br#"{"type":"file","file":{"filename":"","file_data":""}}"#.to_vec();
            let filename = first_nonblank(&[
                &part.get("filename").bytes(),
                &file_name_from_mime(&part.get("mime_type").bytes()),
            ]);
            gj::set_str(&mut out, "file.filename", &filename);
            gj::set_str(&mut out, "file.file_data", part.get("data").bytes());
            let url = first_nonblank(&[&part.get("file_url").bytes(), &part.get("url").bytes()]);
            if !url.is_empty() {
                gj::delete(&mut out, "file.file_data");
                gj::set_str(&mut out, "file.file_url", &url);
            }
        }
        _ => return None,
    }
    Some(out)
}

/// interactionsMediaDataURL.
fn media_data_url(part: &Res<'_>, fallback_mime: &[u8]) -> Vec<u8> {
    let url = first_nonblank(&[
        &part.get("image_url").bytes(),
        &part.get("file_data").bytes(),
        &part.get("url").bytes(),
    ]);
    if !url.is_empty() {
        return url;
    }
    let data = string(&part.get("data"));
    if data.is_empty() {
        return vec![];
    }
    let mime = first_nonblank(&[&part.get("mime_type").bytes(), fallback_mime]);
    [&b"data:"[..], &mime, b";base64,", &data].concat()
}

/// openAIInputAudioFormatFromMIME.
fn audio_format(mime: &[u8]) -> &'static str {
    match go_lower(trim_space(mime)).as_slice() {
        b"audio/wav" | b"audio/wave" | b"audio/x-wav" => "wav",
        b"audio/flac" => "flac",
        b"audio/opus" | b"audio/ogg" => "opus",
        b"audio/pcm" | b"audio/l16" => "pcm16",
        _ => "mp3",
    }
}

/// openAIFileNameFromMIME.
fn file_name_from_mime(mime: &[u8]) -> Vec<u8> {
    match go_lower(trim_space(mime)).as_slice() {
        b"application/pdf" => b"document.pdf".to_vec(),
        b"text/plain" => b"document.txt".to_vec(),
        b"text/csv" => b"document.csv".to_vec(),
        b"application/json" => b"document.json".to_vec(),
        _ => match mime.iter().position(|&c| c == b'/') {
            Some(slash) if slash + 1 < mime.len() => {
                let suffix: Vec<u8> = mime[slash + 1..]
                    .iter()
                    .map(|&c| if c == b'+' { b'.' } else { c })
                    .collect();
                [&b"document."[..], &suffix].concat()
            }
            _ => b"document.bin".to_vec(),
        },
    }
}

/// openAIToolFromInteractionsTool.
fn tool_to_openai(tool: &Res<'_>, antigravity: bool) -> Option<Vec<u8>> {
    let mut name = first_nonblank(&[&tool.get("name").bytes(), &tool.get("function.name").bytes()]);
    if name.is_empty() {
        return None;
    }
    if antigravity {
        name = antigravity_name_to_client(&name);
    }
    let mut out = br#"{"type":"function","function":{"name":""}}"#.to_vec();
    gj::set_str(&mut out, "function.name", &name);
    let description = first_existing(tool, &["description", "function.description"]);
    if description.exists() {
        gj::set_str(&mut out, "function.description", description.bytes());
    }
    copy_raw(
        &mut out,
        "function.parameters",
        &first_existing(tool, &["parameters", "function.parameters", "parametersJsonSchema"]),
    );
    Some(out)
}

/// copyInteractionsToolsToOpenAI.
fn copy_tools_to_openai(out: &mut Vec<u8>, root: &Res<'_>, antigravity: bool) {
    let tools = root.get("tools");
    if !tools.is_array() {
        return;
    }
    let mut items = vec![];
    tools.each(|_, tool| {
        items.extend(tool_to_openai(&tool, antigravity));
        let decls = first_existing(&tool, &["function_declarations", "functionDeclarations"]);
        if decls.is_array() {
            decls.each(|_, decl| {
                items.extend(tool_to_openai(&decl, antigravity));
                true
            });
        }
        true
    });
    if !items.is_empty() {
        gj::set_raw(out, "tools", gj::join(&items));
    }
}

/// copyInteractionsGenerationConfigToOpenAI.
fn copy_generation_config_to_openai(out: &mut Vec<u8>, root: &Res<'_>) {
    let gen_cfg = first_existing(root, &["generation_config", "generationConfig"]);
    let pick = |gen_paths: &[&str], root_paths: &[&str]| {
        let value = first_existing(&gen_cfg, gen_paths);
        if value.exists() {
            value
        } else {
            first_existing(root, root_paths)
        }
    };
    copy_raw(out, "temperature", &pick(&["temperature"], &["temperature"]));
    copy_raw(
        out,
        "max_tokens",
        &pick(
            &["max_output_tokens", "maxOutputTokens"],
            &["max_tokens", "max_completion_tokens"],
        ),
    );
    copy_raw(out, "top_p", &pick(&["top_p", "topP"], &["top_p"]));
    copy_raw(out, "top_k", &pick(&["top_k", "topK"], &[]));
    copy_raw(out, "n", &pick(&["candidate_count", "candidateCount"], &["n"]));
    copy_raw(out, "stop", &pick(&["stop_sequences", "stopSequences"], &["stop"]));
    copy_raw(out, "tool_choice", &pick(&["tool_choice"], &["tool_choice"]));
    let effort = [
        gen_cfg.get("reasoning_effort"),
        gen_cfg.get("thinking_level"),
        gen_cfg.get("thinkingLevel"),
        gen_cfg.get("thinking_config.thinking_level"),
        gen_cfg.get("thinkingConfig.thinkingLevel"),
        root.get("reasoning_effort"),
    ]
    .into_iter()
    .find(|v| v.kind == Kind::String);
    if let Some(effort) = effort {
        let effort = go_lower(trim_space(&effort.bytes()));
        if !effort.is_empty() {
            gj::set_str(out, "reasoning_effort", &effort);
        }
    }
    copy_raw(out, "modalities", &root.get("response_modalities"));
}

/// copyInteractionsOpenAITopLevel.
fn copy_top_level(out: &mut Vec<u8>, root: &Res<'_>) {
    copy_raw(out, "response_format", &root.get("response_format"));
    let tier = root.get("service_tier");
    if tier.kind == Kind::String {
        gj::set_str(out, "service_tier", tier.bytes());
    }
    let previous = first_nonblank(&[
        &root.get("previous_interaction_id").bytes(),
        &root.get("previous_response_id").bytes(),
    ]);
    if !previous.is_empty() {
        gj::set_str(out, "previous_response_id", &previous);
    }
    let environment = first_nonblank(&[&root.get("environment_id").bytes(), &root.get("environment.id").bytes()]);
    if !environment.is_empty() {
        gj::set_str(out, "environment_id", &environment);
    }
    copy_raw(out, "agent_config", &root.get("agent_config"));
    for key in ["parallel_tool_calls", "seed", "user"] {
        copy_raw(out, key, &root.get(key));
    }
}

/// interactionsText: a string, a `text` field, or the joined texts of `content`/`parts`.
fn interactions_text(value: &Res<'_>) -> Vec<u8> {
    if !value.exists() {
        return vec![];
    }
    if value.kind == Kind::String {
        return string(value);
    }
    let text = value.get("text");
    if text.exists() {
        return string(&text);
    }
    for path in ["content", "parts"] {
        let parts = value.get(path);
        if !parts.is_array() {
            continue;
        }
        let mut out = vec![];
        parts.each(|_, part| {
            out.extend(first_nonblank(&[
                &part.get("text").bytes(),
                &part.get("content.text").bytes(),
            ]));
            true
        });
        return out;
    }
    vec![]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_names_round_trip_only_colliding_tools() {
        assert_eq!(antigravity_name_to_upstream(b"read_file"), b"external_read_file");
        assert_eq!(antigravity_name_to_upstream(b"Read_File"), b"Read_File");
        assert_eq!(antigravity_name_to_client(b"external_execute_code"), b"execute_code");
        assert_eq!(antigravity_name_to_client(b"external_other"), b"external_other");
        assert!(is_antigravity("Gemini-AntiGravity-x".as_bytes()));
        assert!(!is_antigravity(b"anti-gravity"));
    }

    #[test]
    fn data_urls_parse_like_go() {
        assert_eq!(
            parse_data_url(b"data: image/png;BASE64,AA"),
            Some((&b" image/png"[..], &b"AA"[..]))
        );
        assert_eq!(
            parse_data_url("data:a/b;ba\u{17f}e64,x".as_bytes()),
            Some((&b"a/b"[..], &b"x"[..]))
        );
        assert_eq!(parse_data_url(b"data:a/b;charset=x;base64,x"), None);
        assert_eq!(parse_data_url(b"data: ;base64,x"), None);
        assert_eq!(parse_data_url(b"data:a/b;base64,"), None);
    }

    #[test]
    fn file_names_follow_the_mime_suffix() {
        assert_eq!(file_name_from_mime(b" Application/PDF "), b"document.pdf");
        assert_eq!(file_name_from_mime(b"image/svg+xml"), b"document.svg.xml");
        assert_eq!(file_name_from_mime(b"Text/X+Y "), b"document.X.Y ");
        assert_eq!(file_name_from_mime(b"text/"), b"document.bin");
        assert_eq!(file_name_from_mime(b""), b"document.bin");
    }
}
