//! Interactions content parts as Codex input parts.

use super::*;

/// shortenCodexToolNameIfNeeded.
pub(super) fn shorten_name(name: &[u8]) -> Vec<u8> {
    if name.len() <= NAME_LIMIT {
        return name.to_vec();
    }
    if name.starts_with(b"mcp__")
        && let Some(idx) = name.windows(2).rposition(|w| w == b"__")
        && idx > 0
    {
        let mut candidate = [&b"mcp__"[..], &name[idx + 2..]].concat();
        candidate.truncate(NAME_LIMIT);
        return candidate;
    }
    name[..NAME_LIMIT].to_vec()
}

/// firstString: the first path that exists, even when empty.
fn first_string(value: &Res<'_>, paths: &[&str]) -> Vec<u8> {
    paths
        .iter()
        .map(|p| value.get(*p))
        .find(Res::exists)
        .map(|v| v.bytes().into_owned())
        .unwrap_or_default()
}

pub(super) fn first_existing<'a>(value: &Res<'a>, paths: &[&str]) -> Res<'a> {
    paths
        .iter()
        .map(|p| value.get(*p))
        .find(Res::exists)
        .unwrap_or_default()
}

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

/// interactionsCodexDefaultRole.
pub(super) fn default_role(role: &[u8], fallback: &'static str) -> &'static str {
    match go_lower(trim_space(role)).as_slice() {
        b"model" | b"assistant" => "assistant",
        b"developer" | b"system" => "developer",
        b"user" => "user",
        _ if fallback == "assistant" || fallback == "developer" => fallback,
        _ => "user",
    }
}

pub(super) fn text_part(role: &str, text: &[u8]) -> Vec<u8> {
    let mut part = br#"{"type":"","text":""}"#.to_vec();
    gj::set_str(
        &mut part,
        "type",
        if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        },
    );
    gj::set_str(&mut part, "text", text);
    part
}

pub(super) fn message(role: &str, part: &[u8]) -> Vec<u8> {
    let mut message = br#"{"type":"message","role":"","content":[]}"#.to_vec();
    gj::set_str(&mut message, "role", role);
    gj::set_raw(&mut message, "content", gj::join(&[part]));
    message
}

fn input_image(url: &[u8]) -> Vec<u8> {
    let mut item = br#"{"type":"input_image","image_url":""}"#.to_vec();
    gj::set_str(&mut item, "image_url", url);
    item
}

fn input_file(field: &str, value: &[u8], filename: &[u8]) -> Vec<u8> {
    let mut item = format!(r#"{{"type":"input_file","{field}":"","filename":""}}"#).into_bytes();
    gj::set_str(&mut item, field, value);
    gj::set_str(&mut item, "filename", filename);
    item
}

/// interactionsCodexImagePart.
fn image_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let url = part.get("url");
    if url.exists() {
        return Some(input_image(&url.bytes()));
    }
    let uri = first_string(part, &["file_uri", "fileUri"]);
    if !uri.is_empty() {
        return Some(input_image(&uri));
    }
    let mime = first_string(part, &["mime_type", "mimeType"]);
    let data = part.get("data").bytes().into_owned();
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    Some(input_image(&[b"data:", &mime[..], b";base64,", &data[..]].concat()))
}

/// interactionsCodexAudioPart.
fn audio_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let mime = first_string(part, &["mime_type", "mimeType"]);
    let data = part.get("data").bytes().into_owned();
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    let mut item = br#"{"type":"input_audio","input_audio":{"data":"","format":""}}"#.to_vec();
    gj::set_str(&mut item, "input_audio.data", &data);
    gj::set_str(&mut item, "input_audio.format", audio_format(&mime));
    Some(item)
}

/// interactionsCodexFilePart.
fn file_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let file_data = part.get("file.file_data").bytes();
    if !file_data.is_empty() {
        return Some(input_file("file_data", &file_data, &part.get("file.filename").bytes()));
    }
    let mime = first_string(part, &["mime_type", "mimeType"]);
    let uri = first_string(part, &["file_uri", "fileUri", "url"]);
    if !uri.is_empty() {
        return Some(input_file("file_url", &uri, file_name(&mime).as_bytes()));
    }
    let data = part.get("data").bytes().into_owned();
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    Some(input_file("file_data", &data, file_name(&mime).as_bytes()))
}

/// interactionsCodexInlinePart: re-parsed from `{"mime_type":%q,"data":%q}`, as Go does.
fn inline_part(inline: &Res<'_>) -> Option<Vec<u8>> {
    let mime = first_string(inline, &["mime_type", "mimeType"]);
    let data = inline.get("data").bytes().into_owned();
    if mime.is_empty() || data.is_empty() {
        return None;
    }
    let quoted = format!(
        r#"{{"mime_type":{},"data":{}}}"#,
        crate::gostr::quote(&mime),
        crate::gostr::quote(&data)
    );
    let part = gj::parse(quoted.as_bytes());
    let lower = go_lower(&mime);
    if lower.starts_with(b"image/") {
        image_part(&part)
    } else if lower.starts_with(b"audio/") {
        audio_part(&part)
    } else {
        file_part(&part)
    }
}

/// interactionsCodexFileDataPart.
fn file_data_part(file: &Res<'_>) -> Option<Vec<u8>> {
    let mime = first_string(file, &["mime_type", "mimeType"]);
    let uri = first_string(file, &["file_uri", "fileUri"]);
    if uri.is_empty() {
        return None;
    }
    if go_lower(&mime).starts_with(b"image/") {
        return Some(input_image(&uri));
    }
    Some(input_file("file_url", &uri, file_name(&mime).as_bytes()))
}

/// interactionsCodexMessagePart.
pub(super) fn message_part(part: &Res<'_>, role: &str) -> Option<Vec<u8>> {
    let text = part.get("text");
    if text.exists() {
        return Some(text_part(role, &text.bytes()));
    }
    match go_lower(trim_space(&part.get("type").bytes())).as_slice() {
        b"text" | b"" => None,
        b"image" => image_part(part),
        b"image_url" => Some(input_image(&part.get("image_url.url").bytes())),
        b"audio" => audio_part(part),
        b"input_audio" => {
            let mut item = br#"{"type":"input_audio","input_audio":{}}"#.to_vec();
            let audio = part.get("input_audio");
            if audio.exists() {
                gj::set_raw(&mut item, "input_audio", &audio.raw);
            }
            Some(item)
        }
        b"video" | b"document" | b"file" => file_part(part),
        _ => {
            let inline = first_existing(part, &["inline_data", "inlineData"]);
            if inline.exists() {
                return inline_part(&inline);
            }
            let file = first_existing(part, &["file_data", "fileData"]);
            if file.exists() {
                return file_data_part(&file);
            }
            None
        }
    }
}

/// interactionsCodexContentText.
pub(super) fn content_text(content: &Res<'_>) -> Vec<u8> {
    if content.kind == Kind::String {
        return content.s.to_vec();
    }
    if content.is_object() {
        return content.get("text").bytes().into_owned();
    }
    let mut out: Vec<u8> = vec![];
    if content.is_array() {
        content.each(|_, part| {
            let text = part.get("text").bytes();
            if !text.is_empty() {
                if !out.is_empty() {
                    out.push(b'\n');
                }
                out.extend_from_slice(&text);
            }
            true
        });
    }
    out
}

/// interactionsCodexCallID.
pub(super) fn call_id(step: &Res<'_>) -> Vec<u8> {
    let id = trim_space(&step.get("call_id").bytes()).to_vec();
    if !id.is_empty() {
        return id;
    }
    trim_space(&step.get("id").bytes()).to_vec()
}

/// interactionsCodexJSONString / interactionsCodexOutputString for existing values.
pub(super) fn json_string(value: &Res<'_>) -> Vec<u8> {
    if value.kind == Kind::String {
        value.s.to_vec()
    } else {
        value.raw.to_vec()
    }
}
