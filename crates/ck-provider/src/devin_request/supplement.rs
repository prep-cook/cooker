//! Restoring signatures and images onto parsed prompts.

use super::*;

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

/// `supplementImagesFromOriginal`: user turns take their original images by position,
/// tool results by tool call ID.
pub(super) fn supplement_images(original: &[u8], prompts: &mut [Prompt]) {
    let messages = gj::get(original, "messages");
    if !messages.is_array() {
        return;
    }
    let mut user_images: Vec<Vec<Image>> = Vec::new();
    let mut tool_images: Vec<(Vec<u8>, Vec<Image>)> = Vec::new();
    let mut add_tool = |id: Vec<u8>, imgs: Vec<Image>| {
        if imgs.is_empty() || id.is_empty() {
            return;
        }
        match tool_images.iter_mut().find(|(k, _)| *k == id) {
            Some((_, list)) => list.extend(imgs),
            None => tool_images.push((id, imgs)),
        }
    };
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
                            let tool_imgs = images_of(&part, &part.get("content"));
                            add_tool(id, tool_imgs);
                        } else if let Some(img) = image(&part) {
                            imgs.push(img);
                        }
                    }
                }
                user_images.push(imgs);
            }
            "tool" => {
                let id = first_non_empty(&[s(&m.get("tool_call_id")), s(&m.get("id"))]);
                let tool_imgs = images_of(&m, &m.get("content"));
                add_tool(id, tool_imgs);
            }
            _ => {}
        }
    }
    let lookup = |id: &[u8]| {
        tool_images
            .iter()
            .find(|(k, _)| k.as_slice() == id)
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let mut user_index = 0;
    for p in prompts.iter_mut() {
        match p.source {
            1 if p.is_orphaned_tool => {
                if p.images.is_empty()
                    && !p.original_tool_call_id.is_empty()
                    && let Some(imgs) = lookup(&p.original_tool_call_id)
                {
                    p.images = imgs;
                    p.content = with_image_headers(std::mem::take(&mut p.content), &p.images);
                }
            }
            1 => {
                if p.images.is_empty()
                    && let Some(imgs) = user_images.get(user_index).filter(|i| !i.is_empty())
                {
                    p.images = imgs.clone();
                    p.content = with_image_headers(std::mem::take(&mut p.content), &p.images);
                }
                user_index += 1;
            }
            4 => {
                if p.images.is_empty()
                    && !p.tool_call_id.is_empty()
                    && let Some(imgs) = lookup(&p.tool_call_id)
                {
                    p.images = imgs;
                    p.content = with_image_headers(std::mem::take(&mut p.content), &p.images);
                }
            }
            _ => {}
        }
    }
}
