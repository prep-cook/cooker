//! Restoring signatures and images onto parsed prompts.

use std::collections::HashMap;

use super::*;

/// The most bytes of tool images a request may attach again. A call ID's images go with every
/// result that has the ID, so a repeated ID multiplies them; this is a whole large request of
/// images on top of what the client sent, far past what reused IDs add.
const MAX_REPEATED_IMAGE_BYTES: usize = 32 << 20;

/// `parseSignatureBytes`: the signature bytes Devin expects and their type
/// (`sealed`, `anthropic`, `openai`, `gemini`).
pub(crate) fn parse_signature(raw: &[u8]) -> (Vec<u8>, &'static str) {
    let sig = trim_space(raw);
    if sig.is_empty() {
        return (Vec::new(), "");
    }
    if sig.starts_with(b"sealed.v1.") {
        return (sig.to_vec(), "sealed");
    }
    for (prefix, kind) in [
        (&b"claude#"[..], "anthropic"),
        (b"gpt#", "openai"),
        (b"gemini#", "gemini"),
    ] {
        if let Some(rest) = sig.strip_prefix(prefix) {
            return (rest.to_vec(), kind);
        }
    }
    match detect_provider(sig) {
        Provider::Claude => return (sig.to_vec(), "anthropic"),
        Provider::Gpt => return (sig.to_vec(), "openai"),
        Provider::Gemini => return (sig.to_vec(), "gemini"),
        _ => {}
    }
    if sig.starts_with(b"AY") {
        return (sig.to_vec(), "gemini");
    }
    if let Some(decoded) = std_base64(sig).filter(|d| !d.is_empty()) {
        if decoded.starts_with(b"sealed.v1.") {
            return (decoded, "sealed");
        }
        match detect_provider(&decoded) {
            Provider::Claude => return (decoded, "anthropic"),
            Provider::Gpt => return (decoded, "openai"),
            Provider::Gemini => return (sig.to_vec(), "gemini"),
            _ => {}
        }
        if decoded.starts_with(b"CAQS") || decoded.starts_with(b"CAIS") {
            return (decoded, "anthropic");
        }
        if decoded.starts_with(b"gAAAA") {
            return (decoded, "openai");
        }
        if decoded[0] == 0x01 {
            return (sig.to_vec(), "gemini");
        }
    }
    (sig.to_vec(), signature_type(sig))
}

/// `detectSignatureType`.
pub(super) fn signature_type(sig: &[u8]) -> &'static str {
    let sig = trim_space(sig);
    if sig.starts_with(b"sealed.v1.") {
        return "sealed";
    }
    if sig.starts_with(b"claude#") {
        return "anthropic";
    }
    if sig.starts_with(b"gpt#") {
        return "openai";
    }
    if sig.starts_with(b"gemini#") {
        return "gemini";
    }
    match detect_provider(sig) {
        Provider::Claude => return "anthropic",
        Provider::Gpt => return "openai",
        Provider::Gemini => return "gemini",
        _ => {}
    }
    if sig.starts_with(b"CAQS") || sig.starts_with(b"CAIS") {
        "anthropic"
    } else if sig.starts_with(b"gAAAA") {
        "openai"
    } else if sig.starts_with(b"AY") {
        "gemini"
    } else {
        "sealed"
    }
}

/// `supplementSignaturesFromOriginal`: assistant turns, in order, take the thinking
/// signature and text of the original Claude request's assistant messages.
pub(super) fn supplement_signatures(original: &[u8], prompts: &mut [Prompt]) {
    let messages = gj::get(original, "messages");
    if !messages.is_array() {
        return;
    }
    let mut assistants: Vec<(Vec<u8>, &'static str, Vec<u8>)> = Vec::new();
    for m in messages.array() {
        if !m.get("role").str().eq_ignore_ascii_case("assistant") {
            continue;
        }
        let (mut signature, mut kind, mut thinking) = (Vec::new(), "", Vec::new());
        let content = m.get("content");
        if content.is_array() {
            for part in content.array() {
                if *part.get("type").bytes() != *b"thinking" {
                    continue;
                }
                let sig = s(&part.get("signature"));
                if !sig.is_empty() {
                    let (bytes, k) = parse_signature(&sig);
                    if !bytes.is_empty() {
                        signature = bytes;
                        kind = k;
                    }
                }
                let text = s(&part.get("thinking"));
                if !text.is_empty() {
                    thinking = text;
                }
            }
        }
        assistants.push((signature, kind, thinking));
    }
    let mut index = 0;
    for p in prompts.iter_mut().filter(|p| p.source == 2) {
        let Some((signature, kind, thinking)) = assistants.get(index) else {
            continue;
        };
        if p.signature.is_empty() && !signature.is_empty() {
            p.signature.clone_from(signature);
            p.signature_type = kind.as_bytes().to_vec();
        }
        if p.thinking.is_empty() && !thinking.is_empty() {
            p.thinking.clone_from(thinking);
        }
        index += 1;
    }
}

/// The images of the original request: each user turn's, in order, and each tool call ID's.
#[derive(Default)]
struct OriginalImages {
    users: Vec<Vec<Image>>,
    tools: HashMap<Vec<u8>, ToolImages>,
    /// The bytes of tool images attached a second time or more.
    repeated: usize,
}

#[derive(Default)]
struct ToolImages {
    images: Vec<Image>,
    attached: bool,
}

impl OriginalImages {
    fn of(messages: &Res<'_>) -> Self {
        let mut found = Self::default();
        let images_of = |container: &Res<'_>, content: &Res<'_>| -> Vec<Image> {
            if content.is_array() {
                content.array().iter().filter_map(image).collect()
            } else {
                image(container).into_iter().collect()
            }
        };
        for m in messages.array() {
            match lower(&m.get("role").bytes()).as_str() {
                "user" => {
                    let mut imgs = Vec::new();
                    let content = m.get("content");
                    if content.is_array() {
                        for part in content.array() {
                            if lower(&part.get("type").bytes()) == "tool_result" {
                                let id = first_non_empty(&[s(&part.get("tool_use_id")), s(&part.get("id"))]);
                                found.add_tool(id, images_of(&part, &part.get("content")));
                            } else if let Some(img) = image(&part) {
                                imgs.push(img);
                            }
                        }
                    }
                    found.users.push(imgs);
                }
                "tool" => {
                    let id = first_non_empty(&[s(&m.get("tool_call_id")), s(&m.get("id"))]);
                    found.add_tool(id, images_of(&m, &m.get("content")));
                }
                _ => {}
            }
        }
        found
    }

    fn add_tool(&mut self, id: Vec<u8>, images: Vec<Image>) {
        if !images.is_empty() && !id.is_empty() {
            self.tools.entry(id).or_default().images.extend(images);
        }
    }

    /// A copy of the images of the call `id`, for one more prompt.
    fn tool(&mut self, id: &[u8]) -> Result<Option<Vec<Image>>, crate::xlate::Error> {
        let Some(found) = self.tools.get_mut(id) else {
            return Ok(None);
        };
        if std::mem::replace(&mut found.attached, true) {
            // 64 covers the header line each image adds to the prompt's text.
            let bytes = found.images.iter().map(|i| i.base64.len() + i.mime.len() + 64);
            self.repeated += bytes.sum::<usize>();
            if self.repeated > MAX_REPEATED_IMAGE_BYTES {
                return Err(crate::xlate::Error(
                    "tool results with a repeated tool call ID would attach over 32 MiB of images again".into(),
                ));
            }
        }
        Ok(Some(found.images.clone()))
    }
}

/// `supplementImagesFromOriginal`: user turns take their original images by position,
/// tool results by tool call ID.
pub(super) fn supplement_images(original: &[u8], prompts: &mut [Prompt]) -> Result<(), crate::xlate::Error> {
    let messages = gj::get(original, "messages");
    if !messages.is_array() {
        return Ok(());
    }
    let mut originals = OriginalImages::of(&messages);
    let mut user_index = 0;
    for p in prompts.iter_mut() {
        let turn = p.source == 1 && !p.is_orphaned_tool;
        if p.images.is_empty() {
            let images = match p.source {
                1 if p.is_orphaned_tool => originals.tool(&p.original_tool_call_id)?,
                1 => originals.users.get(user_index).filter(|i| !i.is_empty()).cloned(),
                4 => originals.tool(&p.tool_call_id)?,
                _ => None,
            };
            if let Some(images) = images {
                p.images = images;
                p.content = with_image_headers(std::mem::take(&mut p.content), &p.images);
            }
        }
        if turn {
            user_index += 1;
        }
    }
    Ok(())
}
