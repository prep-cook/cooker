//! An Interactions content part as a Gemini part, and the JSON rebuilding that the
//! Interactions request of a Gemini client needs.

use super::*;

/// interactionsContentPartToGeminiPart.
pub(crate) fn content_part_to_gemini(part: &Res<'_>, thought: bool) -> Option<Vec<u8>> {
    let text = part.get("text");
    if text.exists() {
        return Some(text_part(&text.bytes(), thought));
    }
    for path in ["inline_data", "inlineData"] {
        let inline = part.get(path);
        if inline.exists() {
            return inline_data_part(&inline);
        }
    }
    match go_lower(trim_space(&part.get("type").bytes())).as_slice() {
        b"image" | b"audio" | b"video" | b"document" => {
            let mime = part.get("mime_type");
            if mime.exists() || part.get("mimeType").exists() {
                let mut mime_type = string(&mime);
                if mime_type.is_empty() {
                    mime_type = string(&part.get("mimeType"));
                }
                let data = string(&part.get("data"));
                if !data.is_empty() {
                    return quoted_inline_part(&mime_type, &data);
                }
            }
            // uri is the Interactions spelling of file_uri.
            let file_uri = first_trimmed(&[
                &part.get("file_uri").bytes(),
                &part.get("fileUri").bytes(),
                &part.get("uri").bytes(),
            ]);
            if !file_uri.is_empty() {
                let mut mime_type = string(&part.get("mime_type"));
                if mime_type.is_empty() {
                    mime_type = string(&part.get("mimeType"));
                }
                return file_data_part(&requoted(("mimeType", &mime_type), ("fileUri", &file_uri)));
            }
            let url = part.get("url");
            if url.exists() {
                return inline_part_from_data_url(&url.bytes());
            }
            None
        }
        b"image_url" => inline_part_from_data_url(&part.get("image_url.url").bytes()),
        b"input_audio" => quoted_inline_part(
            input_audio_mime(&part.get("input_audio.format").bytes()),
            &part.get("input_audio.data").bytes(),
        ),
        b"file" => {
            let filename = string(&part.get("file.filename"));
            let file_data = string(&part.get("file.file_data"));
            let (mime, data) = normalize_openai_file_data(&filename, b"", &file_data)?;
            quoted_inline_part(&mime, &data)
        }
        _ => None,
    }
}

/// toSnakeCase: `_` before every ASCII capital after the first rune, then strings.ToLower
/// (ranging over the key turns invalid bytes into U+FFFD).
pub(super) fn to_snake(key: &[u8]) -> Vec<u8> {
    let mut snake = String::with_capacity(key.len() + 4);
    for (i, c) in go_runes(key).enumerate() {
        if i > 0 && c.is_ascii_uppercase() {
            snake.push('_');
        }
        snake.push(c);
    }
    go_lower(snake.as_bytes())
}

/// convertCamelCaseKeysToSnakeCase: every object key renamed, rebuilt with sjson sets on
/// unescaped paths (arrays through `.-1` appends).
pub(super) fn rename_keys(raw: &[u8], rename: fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let root = gj::parse(raw);
    if !root.exists() {
        return raw.to_vec();
    }
    let mut out = b"{}".to_vec();
    copy_renamed(&mut out, b"", &root, rename);
    out
}

fn copy_renamed(out: &mut Vec<u8>, path: &[u8], node: &Res<'_>, rename: fn(&[u8]) -> Vec<u8>) {
    if node.is_object() {
        node.each(|key, value| {
            let mut child = path.to_vec();
            if !child.is_empty() {
                child.push(b'.');
            }
            child.extend_from_slice(&rename(&key.bytes()));
            copy_renamed(out, &child, &value, rename);
            true
        });
    } else if node.is_array() {
        let child = [path, b".-1"].concat();
        node.each(|_, value| {
            copy_renamed(out, &child, &value, rename);
            true
        });
    } else {
        gj::set_raw(out, path, &node.raw);
    }
}

/// A value `json.Marshal` writes the way the translators build them: `json.RawMessage`,
/// Go strings, `map[string]any` (sorted keys) and slices.
pub(super) enum Marshal {
    Raw(Vec<u8>),
    Str(Vec<u8>),
    Map(BTreeMap<Vec<u8>, Marshal>),
    List(Vec<Marshal>),
}

impl Marshal {
    pub(super) fn map<const N: usize>(entries: [(&str, Marshal); N]) -> Self {
        Self::Map(entries.into_iter().map(|(k, v)| (k.as_bytes().to_vec(), v)).collect())
    }

    /// `None` where Marshal fails (a RawMessage that is not valid JSON).
    fn marshal(&self, out: &mut Vec<u8>) -> Option<()> {
        match self {
            Self::Raw(raw) => {
                if !gj::std_valid(raw) {
                    return None;
                }
                out.extend_from_slice(&gj::compact(raw, true));
            }
            Self::Str(s) => gj::marshal_str(out, s, true),
            Self::List(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    item.marshal(out)?;
                }
                out.push(b']');
            }
            Self::Map(map) => {
                out.push(b'{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    gj::marshal_str(out, key, true);
                    out.push(b':');
                    value.marshal(out)?;
                }
                out.push(b'}');
            }
        }
        Some(())
    }

    pub(super) fn insert(&mut self, key: &str, value: Marshal) {
        if let Self::Map(map) = self {
            map.insert(key.as_bytes().to_vec(), value);
        }
    }
}

/// `json.Marshal(entries)`, or the original tools when there are none or Marshal fails.
pub(super) fn set_marshaled_tools(out: &mut Vec<u8>, tools: &Res<'_>, entries: Vec<Marshal>) {
    let mut raw = vec![];
    if entries.is_empty() || Marshal::List(entries).marshal(&mut raw).is_none() {
        gj::set_raw(out, "tools", &tools.raw);
    } else {
        gj::set_raw(out, "tools", raw);
    }
}
