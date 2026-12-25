//! Tool results, tool declarations and images.

use super::*;

/// `matchPendingToolCall`: a result answers the pending call with its ID (or the oldest
/// pending one when it has none); otherwise it becomes an orphaned user turn.
pub(super) fn tool_result(pending: &mut Vec<Vec<u8>>, id: Vec<u8>, content: Vec<u8>, images: Vec<Image>) -> Prompt {
    let index = if !id.is_empty() {
        pending.iter().position(|p| *p == id)
    } else if !pending.is_empty() {
        Some(0)
    } else {
        None
    };
    match index {
        Some(i) => {
            let matched = pending.remove(i);
            Prompt {
                message_id: message_id(),
                source: 4,
                tool_call_id: if id.is_empty() { matched } else { id },
                content,
                images,
                ..Prompt::default()
            }
        }
        None => Prompt {
            message_id: message_id(),
            source: 1,
            original_tool_call_id: id,
            is_orphaned_tool: true,
            content,
            images,
            ..Prompt::default()
        },
    }
}

/// The tool list: Codex app namespaces flattened (minus `automation_update`), Gemini
/// function declarations expanded.
pub(super) fn tools(list: &Res<'_>) -> Vec<Tool> {
    let mut out = Vec::new();
    if !list.is_array() {
        return out;
    }
    let mut push = |t: &Res<'_>| {
        let name = s(&t.get("name"));
        if name.is_empty() || is_codex_app_automation_update(b"", &name) {
            return;
        }
        let description = sanitize_tool_description(&name, &s(&t.get("description")));
        let mut parameters = t.get("parameters").raw().to_vec();
        if parameters.is_empty() {
            parameters = t.get("parametersJsonSchema").raw().to_vec();
        }
        out.push(Tool {
            name,
            description,
            parameters,
        });
    };
    for t in list.array() {
        if *t.get("type").bytes() == *b"namespace" && lower(&t.get("name").bytes()) == "mcp__codex_app" {
            let mut children = t.get("tools");
            if !children.exists() || !children.is_array() {
                children = t.get("children");
            }
            if children.exists() && children.is_array() {
                for c in children.array() {
                    if lower(&c.get("name").bytes()) == "automation_update" {
                        continue;
                    }
                    push(&c);
                }
            }
            continue;
        }
        let declarations = t.get("function_declarations");
        if declarations.exists() && declarations.is_array() {
            declarations.array().iter().for_each(&mut push);
            continue;
        }
        let declarations = t.get("functionDeclarations");
        if declarations.exists() && declarations.is_array() {
            declarations.array().iter().for_each(&mut push);
            continue;
        }
        push(&t);
    }
    out
}

/// `parseDataURL`.
fn parse_data_url(raw: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let raw = trim_space(raw);
    if !raw.starts_with(b"data:") {
        return None;
    }
    let comma = raw.iter().position(|b| *b == b',')?;
    let header = &raw[5..comma];
    let data = raw[comma + 1..].to_vec();
    let first = header.split(|b| *b == b';').next().unwrap_or_default();
    let mut mime = trim_space(first).to_vec();
    if mime.is_empty() {
        mime = b"image/png".to_vec();
    }
    Some((mime, data))
}

/// `mimeExtension`.
fn mime_extension(mime: &[u8]) -> &'static str {
    match lower(mime).as_str() {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    }
}

/// `extractDevinImage`.
pub(super) fn image(part: &Res<'_>) -> Option<Image> {
    if !matches!(
        lower(&part.get("type").bytes()).as_str(),
        "image" | "input_image" | "image_url"
    ) {
        return None;
    }
    let mut data = trim_space(&part.get("data").bytes()).to_vec();
    let mut mime = trim_space(&part.get("mime_type").bytes()).to_vec();
    if data.is_empty() {
        data = trim_space(&part.get("source.data").bytes()).to_vec();
        if mime.is_empty() {
            mime = trim_space(&part.get("source.media_type").bytes()).to_vec();
        }
    }
    if data.is_empty() {
        // uri and file_uri are Interactions spellings of url; only a data URL is usable.
        let url = first_non_empty(&[
            s(&part.get("image_url.url")),
            s(&part.get("image_url")),
            s(&part.get("url")),
            s(&part.get("uri")),
            s(&part.get("file_uri")),
            s(&part.get("fileUri")),
        ]);
        if let Some((m, d)) = parse_data_url(&url) {
            data = d;
            if mime.is_empty() {
                mime = m;
            }
        }
    }
    if data.is_empty() {
        data = trim_space(&part.get("inline_data.data").bytes()).to_vec();
        if mime.is_empty() {
            mime = trim_space(&part.get("inline_data.mime_type").bytes()).to_vec();
        }
    }
    if data.is_empty() {
        return None;
    }
    if mime.is_empty() {
        mime = b"image/png".to_vec();
    }
    Some(Image { base64: data, mime })
}

/// `[Image N: pasted_image_N.ext]` lines for `images`.
fn image_headers(images: &[Image]) -> Vec<u8> {
    images
        .iter()
        .enumerate()
        .map(|(i, img)| {
            format!(
                "[Image {}: pasted_image_{}.{}]",
                i + 1,
                i + 1,
                mime_extension(&img.mime)
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
        .into_bytes()
}

/// Prefixes `text` with the image headers unless it already names an image.
pub(super) fn with_image_headers(text: Vec<u8>, images: &[Image]) -> Vec<u8> {
    if images.is_empty() || contains(&text, b"[Image ") {
        return text;
    }
    let mut out = image_headers(images);
    if !text.is_empty() {
        out.extend_from_slice(b"\n\n");
        out.extend_from_slice(&text);
    }
    out
}
