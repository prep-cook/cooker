//! The message transcript of each request format.

use super::*;

#[cfg(test)]
#[path = "transcript_tests.rs"]
mod tests;

pub(super) type Object = BTreeMap<String, GoValue>;

pub(super) struct Part {
    pub(super) kind: String,
    pub(super) mime: String,
    pub(super) value: String,
}

/// Go `normalizedString`: a string value, trimmed and lowercased; empty otherwise.
fn lower(v: Option<&GoValue>) -> String {
    match v {
        Some(GoValue::String(s)) => s.trim().go_lower(),
        _ => String::new(),
    }
}

fn first_field<'v>(object: &'v Object, keys: &[&str]) -> Option<&'v GoValue> {
    keys.iter().find_map(|k| object.get(*k))
}

pub(super) fn string_field(object: &Object, keys: &[&str]) -> String {
    match first_field(object, keys) {
        Some(GoValue::String(s)) => s.trim().to_owned(),
        _ => String::new(),
    }
}

fn content_value(value: &GoValue) -> &GoValue {
    match value {
        GoValue::Object(object) => ["content", "parts", "text"]
            .iter()
            .find_map(|k| object.get(*k))
            .unwrap_or(value),
        other => other,
    }
}

pub(super) fn parts(value: &GoValue) -> Vec<Part> {
    let mut out = Vec::new();
    append_parts(&mut out, value);
    out
}

pub(super) fn text_part(out: &mut Vec<Part>, text: &str) {
    if !text.is_empty() {
        out.push(Part {
            kind: "text".into(),
            mime: String::new(),
            value: text.to_owned(),
        });
    }
}

pub(super) fn json_part(out: &mut Vec<Part>, value: &GoValue) {
    out.push(Part {
        kind: "json".into(),
        mime: String::new(),
        value: String::from_utf8_lossy(&value.marshal()).into_owned(),
    });
}

fn append_parts(out: &mut Vec<Part>, value: &GoValue) {
    match value {
        GoValue::Null => {}
        GoValue::String(text) => text_part(out, text),
        GoValue::Array(items) => items.iter().for_each(|item| append_parts(out, item)),
        GoValue::Object(object) => {
            if let Some(GoValue::String(text)) = object.get("text") {
                return text_part(out, text);
            }
            if let Some(nested) = object.get("content").or_else(|| object.get("parts")) {
                return append_parts(out, nested);
            }
            if let Some(image) = object.get("image_url") {
                return media(out, "image", image, "");
            }
            if let Some(inline) = first_field(object, &["inlineData", "inline_data"]) {
                return media(out, "inline_data", inline, "");
            }
            if let Some(file) = first_field(object, &["fileData", "file_data"]) {
                return media(out, "file", file, "");
            }
            if let Some(source) = object.get("source") {
                return media(
                    out,
                    &lower(object.get("type")),
                    source,
                    &lower(object.get("media_type")),
                );
            }
            json_part(out, &without_cache_control(value));
        }
        scalar => json_part(out, scalar),
    }
}

pub(super) fn media(out: &mut Vec<Part>, kind: &str, value: &GoValue, fallback_mime: &str) {
    let kind = match kind.trim() {
        "" => "media",
        kind => kind,
    };
    match value {
        GoValue::String(text) => {
            if !text.is_empty() {
                out.push(Part {
                    kind: kind.into(),
                    mime: fallback_mime.into(),
                    value: text.clone(),
                });
            }
        }
        GoValue::Object(object) => {
            let mut mime = string_field(object, &["mimeType", "mime_type", "media_type"]);
            if mime.is_empty() {
                mime = fallback_mime.into();
            }
            let value = string_field(object, &["url", "uri", "fileUri", "file_uri", "data"]);
            if !value.is_empty() {
                out.push(Part {
                    kind: kind.into(),
                    mime,
                    value,
                });
            }
        }
        other => append_parts(out, other),
    }
}

fn without_cache_control(value: &GoValue) -> GoValue {
    match value {
        GoValue::Object(object) => GoValue::Object(
            object
                .iter()
                .filter(|(k, _)| !k.trim().eq_ignore_ascii_case("cache_control"))
                .map(|(k, v)| (k.clone(), without_cache_control(v)))
                .collect(),
        ),
        GoValue::Array(items) => GoValue::Array(items.iter().map(without_cache_control).collect()),
        other => other.clone(),
    }
}

/// Go `appendInstruction`: the value's text parts joined by newlines, first 50 runes.
fn append_instruction(instructions: &mut Vec<String>, value: &GoValue) {
    let text: Vec<String> = parts(value)
        .into_iter()
        .filter(|p| p.kind == "text" && !p.value.is_empty())
        .map(|p| p.value)
        .collect();
    if !text.is_empty() {
        instructions.push(text.join("\n").chars().take(50).collect());
    }
}

pub(super) type Root = (Vec<String>, Vec<Part>);

/// A JSON null to borrow (`GoValue` implements `Drop`, so `&GoValue::Null` is not promoted).
static NULL: GoValue = GoValue::Null;

/// The first of `keys` the root has, decoded.
pub(super) fn member(root: &Index<'_>, keys: &[&str]) -> Option<GoValue> {
    keys.iter().find_map(|k| root.member(k)).and_then(GoValue::parse_f64)
}

/// The items of an array member, each decoded when the walk reaches it, so that the walk
/// ends with the item that answers. Anything but an array has none.
fn items(raw: Option<&[u8]>) -> impl Iterator<Item = GoValue> {
    json::array_items(raw.unwrap_or_default()).filter_map(GoValue::parse_f64)
}

/// The parts of an input that is one string.
fn string_input(raw: &[u8]) -> Vec<Part> {
    GoValue::parse_f64(raw).map(|value| parts(&value)).unwrap_or_default()
}

pub(super) fn messages_root(body: &Index<'_>, top_level_system: bool) -> Root {
    let mut instructions = Vec::new();
    if top_level_system && let Some(system) = member(body, &["system"]) {
        append_instruction(&mut instructions, &system);
    }
    for message in items(body.member("messages")) {
        let GoValue::Object(message) = &message else {
            continue;
        };
        let content = message.get("content").unwrap_or(&NULL);
        match lower(message.get("role")).as_str() {
            "system" | "developer" => append_instruction(&mut instructions, content),
            "user" => {
                let user = parts(content);
                if !user.is_empty() {
                    return (instructions, user);
                }
            }
            _ => {}
        }
    }
    (instructions, Vec::new())
}

pub(super) fn responses_root(body: &Index<'_>) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = member(body, &["instructions"]) {
        append_instruction(&mut instructions, &value);
    }
    let input = body.member("input");
    if let Some(input) = input.filter(|input| input.starts_with(b"\"")) {
        return (instructions, string_input(input));
    }
    for item in items(input) {
        let GoValue::Object(item) = &item else {
            continue;
        };
        let content = item.get("content").unwrap_or(&NULL);
        match lower(item.get("role")).as_str() {
            "system" | "developer" => append_instruction(&mut instructions, content),
            "user" => {
                let user = parts(content);
                if !user.is_empty() {
                    return (instructions, user);
                }
            }
            _ => {}
        }
    }
    (instructions, Vec::new())
}

/// `body` is the `request` envelope when there is one.
pub(super) fn gemini_root(body: &Index<'_>) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = member(body, &["systemInstruction", "system_instruction"]) {
        append_instruction(&mut instructions, content_value(&value));
    }
    for content in items(body.member("contents")) {
        let GoValue::Object(object) = &content else {
            continue;
        };
        if lower(object.get("role")) != "user" {
            continue;
        }
        let user = parts(content_value(&content));
        if !user.is_empty() {
            return (instructions, user);
        }
    }
    (instructions, Vec::new())
}

pub(super) fn interactions_root(body: &Index<'_>) -> Root {
    let mut instructions = Vec::new();
    if let Some(value) = member(body, &["system_instruction", "systemInstruction"]) {
        append_instruction(&mut instructions, content_value(&value));
    }
    let Some(input) = body.member("input") else {
        return (instructions, Vec::new());
    };
    if input.starts_with(b"\"") {
        return (instructions, string_input(input));
    }
    // An input that is not an array is its own only entry.
    let single = (!input.starts_with(b"[")).then_some(input);
    let entries = single
        .into_iter()
        .chain(json::array_items(input))
        .filter_map(GoValue::parse_f64)
        .flat_map(|value| flatten_interaction_entries(&value));
    for entry in entries {
        let step = match &entry {
            GoValue::String(_) => return (instructions, parts(&entry)),
            GoValue::Object(step) => step,
            _ => continue,
        };
        let role = lower(step.get("role"));
        let kind = lower(step.get("type"));
        if matches!(role.as_str(), "system" | "developer")
            || matches!(kind.as_str(), "system_instruction" | "developer_instruction")
        {
            append_instruction(&mut instructions, content_value(&entry));
            continue;
        }
        if role == "user" || kind == "user_input" || (matches!(kind.as_str(), "message" | "") && role.is_empty()) {
            return (instructions, parts(content_value(&entry)));
        }
    }
    (instructions, Vec::new())
}

/// Go `flattenInteractionEntries`: steps flattened depth-first, inheriting the role.
fn flatten_interaction_entries(value: &GoValue) -> Vec<GoValue> {
    fn walk(value: &GoValue, inherited: &str, out: &mut Vec<GoValue>) {
        match value {
            GoValue::Array(items) => items.iter().for_each(|item| walk(item, inherited, out)),
            GoValue::Object(object) => {
                let own = lower(object.get("role"));
                let role = if own.is_empty() {
                    inherited.to_owned()
                } else {
                    own.clone()
                };
                if let Some(GoValue::Array(steps)) = object.get("steps") {
                    steps.iter().for_each(|step| walk(step, &role, out));
                    return;
                }
                if !role.is_empty() && own.is_empty() {
                    let mut cloned = object.clone();
                    cloned.insert("role".into(), GoValue::String(role));
                    out.push(GoValue::Object(cloned));
                } else {
                    out.push(value.clone());
                }
            }
            other => out.push(other.clone()),
        }
    }
    let mut out = Vec::new();
    walk(value, "", &mut out);
    out
}
