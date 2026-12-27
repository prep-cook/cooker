//! Image edits use the same ordered parts for routing and canonical publication.
use base64::{Engine, engine::general_purpose::STANDARD};
use ck_provider::{
    boundary,
    codec::{Error, Result, document::Document, encode::Encoder},
    multipart::Part,
};
use ck_stream::Writer;

use super::request::{CONTROLS, Control, PROTOCOL};

const SPECIAL: &[&str] = &["model", "prompt", "n", "image", "image[]", "mask"];
const HEADER_LINE: usize = 4096;

fn text(bytes: &[u8]) -> Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| Error::Utf8)
}

fn known(name: &str) -> bool {
    SPECIAL.contains(&name) || CONTROLS.iter().any(|(key, _)| *key == name)
}

fn input(part: &Part) -> bool {
    matches!(part.name.as_str(), "image" | "image[]")
}

fn find<'a>(parts: &'a [Part], name: &str) -> Option<&'a Part> {
    parts.iter().find(|p| p.name == name)
}

fn mime(part: &Part) -> Result<&str> {
    text(part.header("Content-Type").ok_or(Error::Schema)?)
}

pub(super) fn map_form(owner: &mut Writer, parts: &[Part]) -> Result<Document> {
    if parts.len() > 64 {
        return Err(Error::Limit);
    }
    let prompt = find(parts, "prompt").ok_or(Error::Schema)?;
    if !parts.iter().any(input) {
        return Err(Error::Schema);
    }
    for (i, part) in parts.iter().enumerate() {
        if part.headers.len() > 32 || part.headers.iter().any(|(k, v)| k.len() + 2 + v.len() > HEADER_LINE) {
            return Err(Error::EventTooLarge);
        }
        for key in ["Content-Disposition", "Content-Type"] {
            if part.headers.iter().filter(|(k, _)| k == key).count() > 1 {
                return Err(Error::Schema);
            }
        }
        let name = part.name.as_str();
        if name.is_empty() || name == "images" || (known(name) && !input(part) && find(&parts[..i], name).is_some()) {
            return Err(Error::Schema);
        }
        if input(part) || name == "mask" {
            mime(part)?;
            continue;
        }
        let kind = CONTROLS.iter().find(|(key, _)| *key == name).map(|(_, k)| k);
        let value = text(&part.body)?;
        if name == "n" || matches!(kind, Some(Control::Unsigned)) {
            if value.is_empty() || value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
                return Err(Error::Schema);
            }
        } else if matches!(kind, Some(Control::Object))
            || (matches!(kind, Some(Control::Bool)) && !matches!(value, "true" | "false"))
        {
            return Err(Error::Schema);
        }
    }
    boundary::mapped(owner, |e| write(parts, prompt, e))
}

fn file(part: &Part, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"image_url\":\"data:")?;
    e.escaped(mime(part)?)?;
    e.bytes(b";base64,")?;
    let mut encoded = [0; 4096];
    for chunk in part.body.chunks(3072) {
        let len = STANDARD.encode_slice(chunk, &mut encoded).map_err(|_| Error::Limit)?;
        e.bytes(&encoded[..len])?;
    }
    e.bytes(b"\"")?;
    // File routing uses the basename. The canonical request keeps the wire filename,
    // including escaped quotes, rather than substituting a filename* parameter.
    let disposition = nostd_multipart::content_disposition(part.header("Content-Disposition").ok_or(Error::Schema)?)
        .map_err(|_| Error::Schema)?;
    if let Some(filename) = disposition.filename() {
        let mut buf = [0; HEADER_LINE];
        e.bytes(b",\"filename\":")?;
        e.string(text(filename.decode_into(&mut buf).ok_or(Error::EventTooLarge)?)?)?;
    }
    e.bytes(b"}")
}

fn write(parts: &[Part], prompt: &Part, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    if let Some(part) = find(parts, "model") {
        e.bytes(b"\"model\":")?;
        e.string(text(&part.body)?)?;
        e.bytes(b",")?;
    }
    e.bytes(b"\"text\":")?;
    e.string(text(&prompt.body)?)?;
    if let Some(part) = find(parts, "n") {
        e.bytes(b",\"n\":")?;
        e.bytes(&part.body)?;
    }
    e.bytes(b",\"x_ck\":{\"v\":1,\"operation\":\"image_edit\",\"original_protocol\":")?;
    e.string(PROTOCOL)?;
    e.bytes(b",\"provider_parameters\":{\"images\":{")?;
    let mut first = true;
    for &(name, kind) in CONTROLS {
        let part = find(parts, name);
        if name != "images" && (part.is_none() || (matches!(kind, Control::Refs) && name != "mask")) {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        e.string(name)?;
        e.bytes(b":")?;
        if name == "images" {
            e.bytes(b"[")?;
            for (i, part) in parts.iter().filter(|part| input(part)).enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                file(part, e)?;
            }
            e.bytes(b"]")?;
        } else if let Some(part) = part {
            match kind {
                Control::Refs => file(part, e)?,
                Control::Text => e.string(text(&part.body)?)?,
                Control::Unsigned | Control::Bool => e.bytes(&part.body)?,
                Control::Object => return Err(Error::Schema),
            }
        }
    }
    e.bytes(b"}}")?;
    let mut first = true;
    for part in parts.iter().filter(|part| !known(&part.name)) {
        e.bytes(if first { b",\"original\":[" } else { b"," })?;
        first = false;
        e.bytes(b"{\"protocol\":")?;
        e.string(PROTOCOL)?;
        e.bytes(b",\"pointer\":")?;
        e.string(&format!("/{}", part.name.replace('~', "~0").replace('/', "~1")))?;
        e.bytes(b",\"value\":")?;
        e.string(text(&part.body)?)?;
        e.bytes(b"}")?;
    }
    if !first {
        e.bytes(b"]")?;
    }
    e.bytes(b"}}")
}
