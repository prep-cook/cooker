//! Tool results for models that take no images.

use super::*;

const IMAGE_OMITTED: &str = "[image omitted: unsupported by upstream]";

const RELAY_NOTICE: &str = "Images returned by the preceding tool call(s):";

const RELAY_PLACEHOLDER: &str = "[Tool returned image content; the images follow in the next user message.]";

/// `ShouldNormalizeOpenAIToolResultsForModel`: the model declares input modalities that
/// include text but not image. Every alias match must exclude images.
pub(crate) fn excludes_images(compat: Option<&Compat>, upstream: &str, requested: &str) -> bool {
    fn text_only(modalities: &[String]) -> bool {
        if modalities.is_empty() {
            return false;
        }
        let mut text = false;
        for m in modalities {
            match m.trim().go_lower().as_str() {
                "image" => return false,
                "text" => text = true,
                _ => {}
            }
        }
        text
    }
    fn lookup(compat: &Compat, model: &str) -> Option<bool> {
        let model = model_name(model);
        if model.is_empty() {
            return None;
        }
        if let Some(m) = compat.models.iter().find(|m| model.go_eq_fold(&model_name(&m.name))) {
            return Some(text_only(&m.input_modalities));
        }
        let aliases: Vec<&CompatModel> = compat
            .models
            .iter()
            .filter(|m| model.go_eq_fold(&model_name(&m.alias)))
            .collect();
        (!aliases.is_empty()).then(|| aliases.iter().all(|m| text_only(&m.input_modalities)))
    }
    let Some(compat) = compat else { return false };
    lookup(compat, upstream)
        .or_else(|| lookup(compat, requested))
        .unwrap_or(false)
}

fn is_image_part(item: &Res<'_>) -> bool {
    if !item.is_object() {
        return false;
    }
    matches!(
        item.get("type").str().trim().go_lower().as_str(),
        "image" | "image_url" | "input_image"
    ) || item.get("image_url").exists()
        || item.get("input_image").exists()
}

/// `openAIToolResultPartText`.
fn part_text(item: &Res<'_>) -> Option<Vec<u8>> {
    if item.kind == Kind::String {
        return Some(item.bytes().into_owned());
    }
    if item.is_object() {
        if is_image_part(item) {
            return Some(IMAGE_OMITTED.into());
        }
        let text = item.get("text");
        if text.kind == Kind::String {
            return Some(text.bytes().into_owned());
        }
    }
    (!item.raw().is_empty()).then(|| item.raw().to_vec())
}

/// `flattenOpenAIToolResultContent`.
fn flatten_tool_content(content: &Res<'_>) -> Vec<u8> {
    if content.kind == Kind::String {
        return content.bytes().into_owned();
    }
    if content.is_array() {
        let parts: Vec<Vec<u8>> = content.array().iter().filter_map(part_text).collect();
        return parts.join(&b"\n\n"[..]);
    }
    if content.is_object() {
        if is_image_part(content) {
            return IMAGE_OMITTED.into();
        }
        let text = content.get("text");
        if text.kind == Kind::String {
            return text.bytes().into_owned();
        }
    }
    content.raw().to_vec()
}

/// Appends the omission mark to a tool message that lacks it.
fn mark_omitted(message: &mut Vec<u8>) {
    let previous = gj::get(message, "content").bytes().into_owned();
    if contains(&previous, IMAGE_OMITTED.as_bytes()) {
        return;
    }
    let next = if previous.is_empty() {
        IMAGE_OMITTED.as_bytes().to_vec()
    } else {
        [&previous[..], b"\n\n", IMAGE_OMITTED.as_bytes()].concat()
    };
    gj::set_str(message, "content", next);
}

/// `NormalizeOpenAIToolResultsTextOnly`.
pub(crate) fn normalize_tool_results_text_only(mut payload: Vec<u8>) -> Vec<u8> {
    let messages = gj::get(&payload, "messages");
    if !messages.is_array() {
        return payload;
    }
    let list = messages.array();
    if list.is_empty() {
        return payload;
    }
    let mut out: Vec<Vec<u8>> = Vec::with_capacity(list.len());
    let mut replaced = false;
    // The last message of `out` is a tool message not yet checked for the mark. Once is
    // enough: reading it again for every relay message costs its size each time.
    let mut unchecked = false;
    for msg in &list {
        let mut raw = msg.raw().to_vec();
        match &*msg.get("role").bytes() {
            b"tool" => {
                let content = msg.get("content");
                if content.exists() && content.kind != Kind::String {
                    gj::set_str(&mut raw, "content", flatten_tool_content(&content));
                } else if content.kind == Kind::String
                    && *content.bytes() == *RELAY_PLACEHOLDER.as_bytes()
                    && gj::set_str(&mut raw, "content", IMAGE_OMITTED)
                {
                    replaced = true;
                }
                out.push(raw);
                unchecked = true;
            }
            b"user" => {
                let content = msg.get("content");
                if content.is_array() {
                    let (mut notice, mut images) = (false, false);
                    let mut remaining: Vec<Vec<u8>> = Vec::new();
                    for part in content.array() {
                        if part.is_object() {
                            if *part.get("type").bytes() == *b"text"
                                && *part.get("text").bytes() == *RELAY_NOTICE.as_bytes()
                            {
                                notice = true;
                                continue;
                            }
                            if is_image_part(&part) {
                                images = true;
                                continue;
                            }
                        }
                        remaining.push(part.raw().to_vec());
                    }
                    if notice && images {
                        // Go walks back from the last message but stops at the first one.
                        if !replaced
                            && std::mem::take(&mut unchecked)
                            && let Some(last) = out.last_mut()
                        {
                            mark_omitted(last);
                        }
                        replaced = false;
                        if remaining.is_empty() {
                            continue;
                        }
                        gj::set_raw(&mut raw, "content", gj::join(&remaining));
                    }
                }
                out.push(raw);
                unchecked = false;
            }
            _ => {
                replaced = false;
                unchecked = false;
                out.push(raw);
            }
        }
    }
    gj::set_raw(&mut payload, "messages", gj::join(&out));
    payload
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_relay_messages_mark_a_large_tool_message_once() {
        let text = "x".repeat(4 << 20);
        let relay = format!(
            r#"{{"role":"user","content":[{{"type":"text","text":"{RELAY_NOTICE}"}},{{"type":"image_url","image_url":{{"url":"u"}}}}]}}"#
        );
        let body = format!(
            r#"{{"messages":[{{"role":"tool","content":"{text}"}},{}]}}"#,
            vec![relay; 20_000].join(",")
        );
        let out = normalize_tool_results_text_only(body.into_bytes());
        let want = format!(r#"{{"messages":[{{"role":"tool","content":"{text}\n\n{IMAGE_OMITTED}"}}]}}"#);
        assert!(out == want.as_bytes(), "the mark once, the relay messages gone");
    }
}
