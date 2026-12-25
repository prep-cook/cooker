//! Responses content and reasoning as Claude messages.

use super::*;

/// Builds one Claude message, collapsing a lone plain text block to a string.
fn claude_message(role: &[u8], parts: &[Vec<u8>]) -> Vec<u8> {
    let mut msg = br#"{"role":"","content":[]}"#.to_vec();
    gj::set_str(&mut msg, "role", role);
    set_content(&mut msg, parts);
    msg
}

pub(super) fn set_content(msg: &mut Vec<u8>, parts: &[Vec<u8>]) {
    if parts.len() == 1 {
        let part = gj::parse(&parts[0]);
        if &*part.get("type").bytes() == b"text"
            && !part.get("cache_control").exists()
            && !part.get("citations").exists()
        {
            let text = part.get("text").bytes().into_owned();
            gj::set_str(msg, "content", text);
            return;
        }
    }
    gj::set_raw(msg, "content", gj::join(parts));
}

/// The pending-turn buffer: same-role parts merge, assistant tool_use blocks trail.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) messages: Vec<Vec<u8>>,
    pub(super) role: Vec<u8>,
    pub(super) parts: Vec<Vec<u8>>,
    tool_uses: Vec<Vec<u8>>,
}

impl Pending {
    fn flush(&mut self) {
        if self.role.is_empty() {
            return;
        }
        let mut parts = std::mem::take(&mut self.parts);
        let tool_uses = std::mem::take(&mut self.tool_uses);
        if self.role == b"assistant" && !tool_uses.is_empty() {
            if let Some(separator) = thinking_separator(&parts) {
                parts.push(separator);
            }
            parts.extend(tool_uses);
        }
        if !parts.is_empty() {
            let msg = claude_message(&self.role, &parts);
            self.messages.push(msg);
        }
        self.role.clear();
    }

    fn switch_to(&mut self, role: &[u8]) {
        if !self.role.is_empty() && self.role != role {
            self.flush();
        }
        self.role = role.to_vec();
    }

    pub(super) fn parts(&mut self, role: &[u8], parts: Vec<Vec<u8>>) {
        if role.is_empty() || parts.is_empty() {
            return;
        }
        self.switch_to(role);
        self.parts.extend(parts);
    }

    pub(super) fn tool_use(&mut self, part: Vec<u8>) {
        self.switch_to(b"assistant");
        self.tool_uses.push(part);
    }

    pub(super) fn reasoning(&mut self, part: Vec<u8>) {
        self.switch_to(b"assistant");
        self.parts.append(&mut self.tool_uses);
        if gj::get(&part, "type").str() == "thinking"
            && let Some(last) = self.parts.last_mut()
            && gj::get(last, "type").str() == "thinking"
        {
            *last = part;
            return;
        }
        self.parts.push(part);
    }

    pub(super) fn finish(mut self) -> Vec<Vec<u8>> {
        self.flush();
        self.messages
    }
}

/// A web search result ending the parts keeps the latest thinking block before tool use.
fn thinking_separator(parts: &[Vec<u8>]) -> Option<Vec<u8>> {
    if gj::get(parts.last()?, "type").str() != "web_search_tool_result" {
        return None;
    }
    parts
        .iter()
        .rev()
        .find(|p| gj::get(p, "type").str() == "thinking")
        .cloned()
}

fn data_url(url: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let trimmed = url.strip_prefix(b"data:").unwrap_or(url);
    match trimmed.windows(8).position(|w| w == b";base64,") {
        Some(i) => {
            let media = if i == 0 {
                b"application/octet-stream".to_vec()
            } else {
                trimmed[..i].to_vec()
            };
            (media, trimmed[i + 8..].to_vec())
        }
        None => (b"application/octet-stream".to_vec(), vec![]),
    }
}

fn image_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let mut url = part.get("image_url").bytes().into_owned();
    if url.is_empty() {
        url = part.get("url").bytes().into_owned();
    }
    if url.is_empty() {
        return None;
    }
    if url.starts_with(b"data:") {
        let (media, data) = data_url(&url);
        if data.is_empty() {
            return None;
        }
        let mut out = br#"{"type":"image","source":{"type":"base64","media_type":"","data":""}}"#.to_vec();
        gj::set_str(&mut out, "source.media_type", media);
        gj::set_str(&mut out, "source.data", data);
        return Some(out);
    }
    let mut out = br#"{"type":"image","source":{"type":"url","url":""}}"#.to_vec();
    gj::set_str(&mut out, "source.url", url);
    Some(out)
}

fn file_part(part: &Res<'_>) -> Option<Vec<u8>> {
    let file = part.get("file_data").bytes().into_owned();
    if file.is_empty() {
        return None;
    }
    let (mut media, mut data) = (b"application/octet-stream".to_vec(), file.clone());
    if file.starts_with(b"data:") {
        let trimmed = &file[5..];
        if let Some(i) = trimmed.windows(8).position(|w| w == b";base64,") {
            if i > 0 {
                media = trimmed[..i].to_vec();
            }
            data = trimmed[i + 8..].to_vec();
        }
    }
    let mut out = br#"{"type":"document","source":{"type":"base64","media_type":"","data":""}}"#.to_vec();
    gj::set_str(&mut out, "source.media_type", media);
    gj::set_str(&mut out, "source.data", data);
    Some(out)
}

/// One `message` item: its role, Claude content parts and the type of the first part
/// Claude cannot receive (a file without data, audio).
pub(super) fn message_parts(item: &Res<'_>) -> (Vec<u8>, Vec<Vec<u8>>, Option<&'static str>) {
    let mut role: Vec<u8> = vec![];
    let mut parts = vec![];
    let mut dropped = None;
    let content = item.get("content");
    if content.is_array() {
        content.each(|_, part| {
            let kind = part.get("type").bytes().into_owned();
            match kind.as_slice() {
                b"input_text" | b"output_text" => {
                    let text = part.get("text");
                    if text.exists() {
                        let p = attach_citations(text_part(&text.bytes()), &part.get("annotations"));
                        parts.push(common::attach_cache_control(p, &part));
                    }
                    role = if kind == b"input_text" {
                        b"user".to_vec()
                    } else {
                        b"assistant".to_vec()
                    };
                }
                b"refusal" => {
                    let refusal = part.get("refusal").bytes();
                    if !refusal.is_empty() {
                        parts.push(common::attach_cache_control(text_part(&refusal), &part));
                    }
                    role = b"assistant".to_vec();
                }
                b"input_image" | b"input_file" => {
                    let built = if kind == b"input_image" {
                        image_part(&part)
                    } else {
                        file_part(&part)
                    };
                    if let Some(p) = built {
                        parts.push(common::attach_cache_control(p, &part));
                        if role.is_empty() {
                            role = b"user".to_vec();
                        }
                    } else if kind == b"input_file" {
                        dropped.get_or_insert("input_file");
                    }
                }
                // Claude has no audio block.
                b"input_audio" => {
                    dropped.get_or_insert("input_audio");
                }
                _ => {}
            }
            true
        });
    } else if content.kind == Kind::String && !content.s.is_empty() {
        parts.push(text_part(&content.s));
    }
    if role.is_empty() {
        role = match &*item.get("role").bytes() {
            b"assistant" => b"assistant".to_vec(),
            _ => b"user".to_vec(),
        };
    }
    if let Some(last) = parts.last_mut()
        && !gj::get(last, "cache_control").exists()
    {
        *last = common::attach_cache_control(std::mem::take(last), item);
    }
    (role, parts, dropped)
}

pub(super) fn reasoning_to_thinking(item: &Res<'_>, preserve: bool) -> Option<Vec<u8>> {
    let encrypted = item.get("encrypted_content").bytes().into_owned();
    let trimmed = trim_space(&encrypted);
    if let Some(rest) = trimmed.strip_prefix(REDACTED_THINKING_PREFIX) {
        let data = trim_space(rest);
        if data.is_empty() {
            return None;
        }
        let mut part = br#"{"type":"redacted_thinking","data":""}"#.to_vec();
        gj::set_str(&mut part, "data", data);
        return Some(part);
    }
    let signature = match compatible_claude_signature(&encrypted) {
        Some(s) => s,
        None if preserve => encrypted,
        None => return None,
    };
    let mut text = reasoning_parts_text(&item.get("summary"));
    if text.is_empty() {
        text = reasoning_parts_text(&item.get("content"));
    }
    let mut part = br#"{"type":"thinking","thinking":"","signature":""}"#.to_vec();
    gj::set_str(&mut part, "thinking", text);
    gj::set_str(&mut part, "signature", signature);
    Some(part)
}

fn reasoning_parts_text(parts: &Res<'_>) -> Vec<u8> {
    let mut out = vec![];
    if parts.is_array() {
        parts.each(|_, part| {
            let text = part.get("text");
            if text.exists() {
                out.extend_from_slice(&text.bytes());
            } else if part.kind == Kind::String {
                out.extend_from_slice(&part.s);
            }
            true
        });
    }
    out
}

fn content_part(part: &Res<'_>) -> Option<Vec<u8>> {
    match &*part.get("type").bytes() {
        b"input_text" | b"output_text" => {
            let text = part.get("text");
            text.exists().then(|| text_part(&text.bytes()))
        }
        b"input_image" => image_part(part),
        b"input_file" => file_part(part),
        _ => None,
    }
}

pub(super) fn visible(part: &[u8]) -> bool {
    gj::get(part, "type").str() != "text" || !trim_space(&gj::get(part, "text").bytes()).is_empty()
}

pub(super) const EMPTY_RESULT: &[u8] = br#"{"type":"text","text":"Tool result was empty."}"#;

pub(super) fn standalone_tool_output(output: &Res<'_>) -> Vec<Vec<u8>> {
    if output.is_array() {
        let mut parts = vec![];
        output.each(|_, part| {
            if let Some(p) = content_part(&part).filter(|p| visible(p)) {
                parts.push(p);
            }
            true
        });
        if !parts.is_empty() {
            return parts;
        }
    }
    let text = output.bytes();
    if output.is_array() || trim_space(&text).is_empty() {
        return vec![EMPTY_RESULT.to_vec()];
    }
    vec![text_part(&text)]
}

pub(super) fn tool_result_content(mut result: Vec<u8>, output: &Res<'_>) -> Vec<u8> {
    if !output.is_array() {
        gj::set_str(&mut result, "content", output.bytes());
        return result;
    }
    let mut parts: Vec<Vec<u8>> = vec![];
    let mut media = false;
    output.each(|_, part| {
        if let Some(p) = content_part(&part) {
            media |= matches!(gj::get(&p, "type").str().as_ref(), "image" | "document");
            parts.push(p);
        }
        true
    });
    if parts.is_empty() {
        gj::set_str(&mut result, "content", &output.raw);
        return result;
    }
    if parts.len() == 1 && !media && gj::get(&parts[0], "type").str() == "text" {
        let text = gj::get(&parts[0], "text").bytes().into_owned();
        gj::set_str(&mut result, "content", text);
        return result;
    }
    gj::delete(&mut result, "content");
    gj::set_raw(&mut result, "content", gj::join(&parts));
    result
}
