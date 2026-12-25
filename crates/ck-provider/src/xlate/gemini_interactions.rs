//! Gemini Interactions <-> Gemini generateContent, and the Interactions passthrough
//! (internal/translator/gemini/interactions): ConvertInteractionsRequestToGemini,
//! ConvertGeminiRequestToInteractions, ConvertInteractionsRequestToInteractions and the
//! shared conversions in interactions_gemini_common.go. The response sides live in
//! [`crate::xlate::gemini_interactions_response`].

use std::collections::BTreeMap;

use crate::json::{self as gj, GoValue, Kind, Res};

use crate::xlate::common::{
    UserRun, UserTurnDrops, gemini_part_is_sendable, go_lower, go_runes, go_upper, interactions_attachment_type,
    is_interactions_instruction_step, normalize_openai_file_data, trim_space,
};
use crate::xlate::gemini_chat_request::content_node;
use crate::xlate::gemini_gemini::{reorder_user_parts, set_function_response_result};
use crate::xlate::gemini_interactions_response as response;
use crate::xlate::{Registered, stream};

mod input;
mod to_gemini;

pub(crate) use input::input_contents;
use to_gemini::*;
pub(crate) use to_gemini::{
    content_part_to_gemini, copy_generation_config, copy_response_modalities, copy_system_instruction,
};

/// Interactions client, Interactions upstream: everything passes through.
pub static PASSTHROUGH: Registered = registered!(
    Interactions -> Interactions,
    request: |_, body| Ok(body.to_vec()),
    non_stream: |_, body| Ok(body.to_vec()),
    go_stream: passthrough_stream,
    token_count: None,
);

/// Interactions client, Gemini upstream.
pub static INTERACTIONS_TO_GEMINI: Registered = registered!(
    Interactions -> Gemini,
    request: |ctx, body| interactions_to_gemini(ctx.model, body),
    non_stream: response::gemini_to_interactions_non_stream,
    go_stream: response::gemini_to_interactions_stream,
    token_count: None,
);

/// Gemini client, Interactions upstream.
pub static GEMINI_TO_INTERACTIONS: Registered = registered!(
    Gemini -> Interactions,
    request: |ctx, body| gemini_to_interactions(ctx.model, body, ctx.stream),
    non_stream: response::interactions_to_gemini_non_stream,
    go_stream: response::interactions_to_gemini_stream,
    token_count: None,
);

fn passthrough_stream(_: &crate::xlate::ResponseCtx<'_>) -> Box<dyn stream::GoStream> {
    Box::new(Passthrough)
}

/// ConvertInteractionsResponsePassthrough: every non-empty line as is.
struct Passthrough;

impl stream::GoStream for Passthrough {
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, crate::xlate::Error> {
        Ok(if line.is_empty() { vec![] } else { vec![line.to_vec()] })
    }
}

// ---------------------------------------------------------------------------------------
// Small Go helpers

/// firstNonEmptyString: the first value that is not blank, trimmed.
pub(crate) fn first_trimmed(values: &[&[u8]]) -> Vec<u8> {
    values
        .iter()
        .map(|v| trim_space(v))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
        .to_vec()
}

/// firstExistingPath / firstExistingInteractionResult.
pub(crate) fn first_existing<'a>(root: &Res<'a>, paths: &[&str]) -> Res<'a> {
    paths.iter().map(|p| root.get(*p)).find(Res::exists).unwrap_or_default()
}

fn string(res: &Res<'_>) -> Vec<u8> {
    res.bytes().into_owned()
}

/// gjson.Parse of `fmt.Sprintf(format, %q...)`: Go quotes each value, then reads it back
/// with gjson (escapes gjson does not know end the string, as in Go).
fn requoted(first: (&str, &[u8]), second: (&str, &[u8])) -> Res<'static> {
    let text = format!(
        "{{{}:{},{}:{}}}",
        crate::gostr::quote(first.0),
        crate::gostr::quote(first.1),
        crate::gostr::quote(second.0),
        crate::gostr::quote(second.1),
    );
    gj::parse(text.as_bytes()).into_owned()
}

// ---------------------------------------------------------------------------------------
// Gemini parts (interactions_gemini_common.go)

/// geminiTextPartJSON.
pub(crate) fn text_part(text: &[u8], thought: bool) -> Vec<u8> {
    let mut part = br#"{"text":""}"#.to_vec();
    gj::set_str(&mut part, "text", text);
    if thought {
        gj::set_bool(&mut part, "thought", true);
    }
    part
}

/// geminiInlineDataPartJSON.
fn inline_data_part(inline: &Res<'_>) -> Option<Vec<u8>> {
    let mut mime = string(&inline.get("mimeType"));
    if mime.is_empty() {
        mime = string(&inline.get("mime_type"));
    }
    let data = string(&inline.get("data"));
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    let mut part = br#"{"inlineData":{"mimeType":"","data":""}}"#.to_vec();
    gj::set_str(&mut part, "inlineData.mimeType", &mime);
    gj::set_str(&mut part, "inlineData.data", &data);
    Some(part)
}

/// geminiFileDataPartJSON.
fn file_data_part(file: &Res<'_>) -> Option<Vec<u8>> {
    let mut mime = string(&file.get("mimeType"));
    if mime.is_empty() {
        mime = string(&file.get("mime_type"));
    }
    let mut uri = string(&file.get("fileUri"));
    if uri.is_empty() {
        uri = string(&file.get("file_uri"));
    }
    if mime.is_empty() || uri.is_empty() {
        return None;
    }
    let mut part = br#"{"fileData":{"mimeType":"","fileUri":""}}"#.to_vec();
    gj::set_str(&mut part, "fileData.mimeType", &mime);
    gj::set_str(&mut part, "fileData.fileUri", &uri);
    Some(part)
}

/// geminiInlineDataPartJSON(gjson.Parse(`{"mime_type":%q,"data":%q}`)).
fn quoted_inline_part(mime: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    inline_data_part(&requoted(("mime_type", mime), ("data", data)))
}

/// geminiInlineDataPartFromDataURL.
fn inline_part_from_data_url(url: &[u8]) -> Option<Vec<u8>> {
    let payload = url.strip_prefix(b"data:")?;
    let semi = payload.iter().position(|&c| c == b';')?;
    let data = payload[semi + 1..].strip_prefix(b"base64,")?;
    quoted_inline_part(&payload[..semi], data)
}

/// interactionsInputAudioMimeType.
fn input_audio_mime(format: &[u8]) -> &'static [u8] {
    match go_lower(trim_space(format)).as_slice() {
        b"wav" => b"audio/wav",
        b"flac" => b"audio/flac",
        b"opus" => b"audio/opus",
        b"pcm16" => b"audio/pcm",
        _ => b"audio/mpeg",
    }
}

/// geminiInlineDataToInteractionsContent.
pub(crate) fn inline_to_interactions_content(mime: &[u8], data: &[u8]) -> Vec<u8> {
    let mut item = br#"{"type":"","mime_type":"","data":""}"#.to_vec();
    gj::set_str(&mut item, "type", media_type(mime));
    gj::set_str(&mut item, "mime_type", mime);
    gj::set_str(&mut item, "data", data);
    item
}

/// geminiFileDataToInteractionsContent: a media part that references the file by
/// `uri`, or None when the part names no uri.
fn file_data_to_interactions_content(file: &Res<'_>) -> Option<Vec<u8>> {
    let mut uri = trim_space(&file.get("fileUri").bytes()).to_vec();
    if uri.is_empty() {
        uri = trim_space(&file.get("file_uri").bytes()).to_vec();
    }
    if uri.is_empty() {
        return None;
    }
    let mut mime = string(&file.get("mimeType"));
    if mime.is_empty() {
        mime = string(&file.get("mime_type"));
    }
    let mut item = br#"{"type":"","uri":""}"#.to_vec();
    gj::set_str(&mut item, "type", media_type(&mime));
    gj::set_str(&mut item, "uri", &uri);
    if !mime.is_empty() {
        gj::set_str(&mut item, "mime_type", &mime);
    }
    Some(item)
}

/// geminiInteractionsMediaType.
fn media_type(mime: &[u8]) -> &'static str {
    let lower = go_lower(mime);
    if lower.starts_with(b"image/") {
        "image"
    } else if lower.starts_with(b"audio/") {
        "audio"
    } else if lower.starts_with(b"video/") {
        "video"
    } else {
        "document"
    }
}

// ---------------------------------------------------------------------------------------
// Gemini request -> Interactions request

/// ConvertGeminiRequestToInteractions.
pub(crate) fn gemini_to_interactions(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, crate::xlate::Error> {
    let mut drops = UserTurnDrops::default();
    let root = gj::parse(raw);
    let mut out = br#"{"model":"","input":[]}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    let sys = first_existing(&root, &["systemInstruction", "system_instruction"]);
    let text = system_instruction_text(&sys);
    if !text.is_empty() {
        gj::set_str(&mut out, "system_instruction", text);
    }
    let cfg = root.get("generationConfig");
    if cfg.exists() {
        gj::set_raw(&mut out, "generation_config", rename_keys(&cfg.raw, to_snake));
        normalize_thinking_config(&mut out);
    }
    copy_gemini_tools(&mut out, &root);
    let mut items = vec![];
    root.get("contents").each(|_, content| {
        let role = content.get("role").bytes().into_owned();
        let step_type = if role == b"model" { "model_output" } else { "user_input" };
        // Counts what this turn sends; empty text is not sendable.
        let mut sendable = 0;
        content.get("parts").each(|_, part| {
            if part.get("functionCall").exists() || part.get("functionResponse").exists() {
                let steps = response::part_to_steps(&part);
                sendable += steps.len();
                items.extend(steps);
                return true;
            }
            let text = part.get("text");
            if text.exists() && text.bytes().is_empty() {
                items.extend(response::part_to_steps(&part));
                return true;
            }
            let Some(item) = part_to_content(&part) else {
                if role != b"model" && part_file_data(&part).exists() {
                    drops.drop_part("fileData");
                }
                return true;
            };
            let kind = if part.get("thought").bool() && role == b"model" {
                "thought"
            } else {
                step_type
            };
            let mut step = br#"{"type":"","content":[]}"#.to_vec();
            gj::set_str(&mut step, "type", kind);
            gj::set_items(&mut step, "content", &[item]);
            items.push(step);
            sendable += 1;
            true
        });
        if role != b"model" {
            drops.end_turn(sendable);
        }
        true
    });
    gj::set_items(&mut out, "input", &items);
    gj::set_bool(&mut out, "stream", stream);
    drops.result().map(|()| out)
}

/// geminiSystemInstructionText.
fn system_instruction_text(sys: &Res<'_>) -> Vec<u8> {
    if !sys.exists() {
        return vec![];
    }
    if sys.kind == Kind::String {
        return string(sys);
    }
    let text = sys.get("text");
    if text.exists() && text.kind == Kind::String {
        return string(&text);
    }
    let parts = sys.get("parts");
    if !parts.is_array() {
        return vec![];
    }
    let mut out = vec![];
    parts.each(|_, part| {
        let text = part.get("text").bytes();
        if !text.is_empty() {
            if !out.is_empty() {
                out.push(b'\n');
            }
            out.extend_from_slice(&text);
        }
        true
    });
    out
}

/// normalizeGeminiThinkingConfigForInteractions.
fn normalize_thinking_config(out: &mut Vec<u8>) {
    let level = first_existing(
        &gj::parse(out),
        &[
            "generation_config.thinking_config.thinking_level",
            "generation_config.thinkingConfig.thinkingLevel",
            "generation_config.thinkingConfig.thinking_level",
        ],
    )
    .into_owned();
    if level.exists() {
        gj::set_str(
            out,
            "generation_config.thinking_level",
            go_lower(trim_space(&level.bytes())),
        );
    }
    let budget = first_existing(
        &gj::parse(out),
        &[
            "generation_config.thinking_config.thinking_budget",
            "generation_config.thinkingConfig.thinkingBudget",
            "generation_config.thinkingConfig.thinking_budget",
        ],
    )
    .into_owned();
    if budget.exists() {
        gj::set_raw(out, "generation_config.thinking_budget", &budget.raw);
    }
    if !gj::get(out, "generation_config.thinking_summaries").exists() {
        let include = first_existing(
            &gj::parse(out),
            &[
                "generation_config.thinking_config.include_thoughts",
                "generation_config.thinking_config.includeThoughts",
                "generation_config.thinkingConfig.include_thoughts",
                "generation_config.thinkingConfig.includeThoughts",
            ],
        )
        .into_owned();
        if include.exists() {
            let summary = if include.bool() { "auto" } else { "none" };
            gj::set_str(out, "generation_config.thinking_summaries", summary);
        }
    }
}

/// A built-in Gemini tool as an Interactions tool entry.
fn builtin_entry(value: &Res<'_>, kind: &str, key: &str) -> Marshal {
    let mut entry = Marshal::map([("type", Marshal::Str(kind.as_bytes().to_vec()))]);
    if value.is_object() && !value.map().is_empty() {
        entry.insert(key, Marshal::Raw(value.raw.to_vec()));
    }
    entry
}

/// A function declaration as an Interactions function tool.
fn function_entry(decl: &Res<'_>, name: &Res<'_>) -> Marshal {
    let mut entry = Marshal::map([
        ("type", Marshal::Str(b"function".to_vec())),
        ("name", Marshal::Str(name.bytes().into_owned())),
    ]);
    let description = decl.get("description");
    if description.exists() {
        entry.insert("description", Marshal::Str(description.bytes().into_owned()));
    }
    let params = first_existing(decl, &["parameters", "parametersJsonSchema"]);
    if params.exists() {
        entry.insert("parameters", Marshal::Raw(params.raw.to_vec()));
    }
    entry
}

/// copyGeminiToolsToInteractions.
fn copy_gemini_tools(out: &mut Vec<u8>, root: &Res<'_>) {
    let tools = root.get("tools");
    if !tools.exists() {
        return;
    }
    if !tools.is_array() {
        gj::set_raw(out, "tools", &tools.raw);
        return;
    }
    let mut entries = vec![];
    tools.each(|_, tool| {
        for (camel, snake, kind) in [
            ("urlContext", "url_context", "url_context"),
            ("codeExecution", "code_execution", "code_execution"),
            ("googleSearch", "google_search", "google_search"),
        ] {
            let value = first_existing(&tool, &[camel, snake]);
            if value.exists() {
                entries.push(builtin_entry(&value, kind, kind));
            }
        }
        let name = tool.get("name");
        if name.exists() {
            entries.push(function_entry(&tool, &name));
            return true;
        }
        first_existing(&tool, &["functionDeclarations", "function_declarations"]).each(|_, decl| {
            let name = decl.get("name");
            if name.exists() {
                entries.push(function_entry(&decl, &name));
            }
            true
        });
        true
    });
    set_marshaled_tools(out, &tools, entries);
}

/// geminiPartToInteractionsContent.
fn part_to_content(part: &Res<'_>) -> Option<Vec<u8>> {
    let text = part.get("text");
    if text.exists() {
        let mut item = br#"{"type":"text","text":""}"#.to_vec();
        gj::set_str(&mut item, "text", text.bytes());
        return Some(item);
    }
    let inline = part.get("inlineData");
    if inline.exists() {
        let mut mime = string(&inline.get("mimeType"));
        if mime.is_empty() {
            mime = string(&inline.get("mime_type"));
        }
        return Some(inline_to_interactions_content(&mime, &inline.get("data").bytes()));
    }
    let inline = part.get("inline_data");
    if inline.exists() {
        return Some(inline_to_interactions_content(
            &inline.get("mime_type").bytes(),
            &inline.get("data").bytes(),
        ));
    }
    let file = part_file_data(part);
    if file.exists() {
        return file_data_to_interactions_content(&file);
    }
    None
}

/// geminiPartFileData: the fileData object in either spelling.
fn part_file_data<'a>(part: &Res<'a>) -> Res<'a> {
    first_existing(part, &["fileData", "file_data"])
}

#[cfg(test)]
mod tests {
    use super::*;

    // Expected values from Go 1.26 (toCamelCase, toSnakeCase).
    #[test]
    fn key_case_conversion_matches_go() {
        assert_eq!(to_camel(b"thinking_level"), b"thinkingLevel");
        assert_eq!(to_camel(b"a__b_"), b"aB");
        assert_eq!(to_camel(b"_x"), b"X");
        assert_eq!(to_camel("a_\u{e9}t".as_bytes()), b"a\xef\xbf\xbd\xa9t");
        assert_eq!(to_camel(b"x_\xff"), "x\u{fffd}".as_bytes());
        assert_eq!(to_snake(b"thinkingConfig"), b"thinking_config");
        assert_eq!(to_snake(b"ABc"), b"a_bc");
        assert_eq!(to_snake(b"a\xffB"), "a\u{fffd}_b".as_bytes());
        assert_eq!(to_snake("\u{c9}A".as_bytes()), "\u{e9}_a".as_bytes());
    }

    #[test]
    fn data_url_split_matches_go() {
        assert!(inline_part_from_data_url(b"data:image/png,abc").is_none());
        assert!(inline_part_from_data_url(b"data:image/png;charset=x;base64,AA").is_none());
        assert_eq!(
            inline_part_from_data_url(b"data:image/png;base64,AA").unwrap(),
            br#"{"inlineData":{"mimeType":"image/png","data":"AA"}}"#
        );
    }
}
