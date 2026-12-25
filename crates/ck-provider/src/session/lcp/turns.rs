//! Reading the turns of each request format.

use super::*;

pub(super) fn infer_format(root: &Res<'_>) -> &'static str {
    let mut root = root.clone();
    let request = root.get("request");
    if request.exists() && !root.get("contents").exists() {
        root = request;
    }
    if root.get("contents").is_array()
        || root.get("systemInstruction").exists()
        || root.get("system_instruction").exists()
    {
        return "gemini";
    }
    if root.get("instructions").exists() {
        return "openai-response";
    }
    let input = root.get("input");
    if input.exists() {
        if input.kind == Kind::String {
            return "interactions";
        }
        for item in input.array() {
            let typ = lower_trim(&item.get("type"));
            if typ.contains("user_input") || typ.contains("instruction") {
                return "interactions";
            }
        }
        return "openai-response";
    }
    if root.get("system").exists() {
        return "claude";
    }
    "openai"
}

fn has_capacity(turns: &[Turn]) -> bool {
    turns.len() < MAX_TURNS
}

fn append_turn(turns: &mut Vec<Turn>, role: &str, parts: Vec<Part>) {
    if !has_capacity(turns) || parts.is_empty() {
        return;
    }
    turns.push(Turn {
        role: role.to_owned(),
        parts: limit_parts(Vec::new(), parts),
    });
}

pub(super) fn messages_turns(turns: &mut Vec<Turn>, root: &Res<'_>, top_level_system: bool) {
    if top_level_system {
        let system = root.get("system");
        if system.exists() {
            append_turn(turns, "system", parts_from(&system));
        }
    }
    root.get("messages").each(|_, message| {
        if !has_capacity(turns) {
            return false;
        }
        let mut role = canonical_role(&message.get("role").bytes());
        if role.is_empty() {
            role = "unknown".into();
        }
        let content = message.get("content");
        let mut parts = parts_from(&content);
        for key in ["tool_calls", "tool_call", "function_call", "tool_use"] {
            let value = message.get(key);
            if value.exists() {
                parts.extend(parts_from(&value));
            }
        }
        if parts.is_empty() && !content.exists() {
            parts = parts_from(&message);
        }
        append_turn(turns, &role, parts);
        true
    });
}

pub(super) fn responses_turns(turns: &mut Vec<Turn>, root: &Res<'_>) {
    let instructions = root.get("instructions");
    if instructions.exists() {
        append_turn(turns, "system", parts_from(&instructions));
    }
    if !has_capacity(turns) {
        return;
    }
    let input = root.get("input");
    if !input.exists() {
        return;
    }
    if input.kind == Kind::String {
        append_turn(turns, "user", parts_from(&input));
        return;
    }
    input.each(|_, item| {
        if !has_capacity(turns) {
            return false;
        }
        let typ = lower_trim(&item.get("type"));
        if typ == "reasoning" || typ == "response.output_text" {
            return true;
        }
        let mut role = canonical_role(&item.get("role").bytes());
        if role.is_empty() {
            role = if typ.contains("function_call_output") || typ.contains("tool_result") {
                "tool"
            } else if typ.contains("function_call") || typ.contains("tool_call") {
                "assistant"
            } else if typ.contains("compaction") {
                "system"
            } else {
                "unknown"
            }
            .into();
        }
        let content = item.get("content");
        let mut parts = parts_from(&content);
        if parts.is_empty() && !content.exists() {
            parts = parts_from(&item);
        }
        append_turn(turns, &role, parts);
        true
    });
}

pub(super) fn gemini_turns(turns: &mut Vec<Turn>, root: &Res<'_>) {
    let mut root = root.clone();
    let request = root.get("request");
    if request.exists() && !root.get("contents").exists() {
        root = request;
    }
    let mut cached = root.get("cachedContent");
    if !cached.exists() {
        cached = root.get("cached_content");
    }
    if cached.exists() {
        let mut part = text_part(&cached);
        part.kind = "resource".into();
        append_turn(turns, "system", vec![part]);
    }
    let system = root.get("systemInstruction");
    if system.exists() {
        append_turn(turns, "system", parts_from(&system));
    } else {
        let system = root.get("system_instruction");
        if system.exists() {
            append_turn(turns, "system", parts_from(&system));
        }
    }
    root.get("contents").each(|_, content| {
        if !has_capacity(turns) {
            return false;
        }
        let mut role = canonical_role(&content.get("role").bytes());
        if role.is_empty() {
            role = "unknown".into();
        }
        let content_parts = content.get("parts");
        let mut parts = parts_from(&content_parts);
        if parts.is_empty() && !content_parts.exists() {
            parts = parts_from(&content);
        }
        append_turn(turns, &role, parts);
        true
    });
}

pub(super) fn interaction_turns(turns: &mut Vec<Turn>, root: &Res<'_>) {
    let system = root.get("system_instruction");
    if system.exists() {
        append_turn(turns, "system", parts_from(&system));
    } else {
        let system = root.get("systemInstruction");
        if system.exists() {
            append_turn(turns, "system", parts_from(&system));
        }
    }
    interaction_value(turns, &root.get("input"), "");
}

fn interaction_value(turns: &mut Vec<Turn>, value: &Res<'_>, inherited: &str) -> bool {
    if !value.exists() {
        return true;
    }
    if !has_capacity(turns) {
        return false;
    }
    if value.is_array() {
        value.each(|_, child| interaction_value(turns, &child, inherited));
        return has_capacity(turns);
    }
    if value.kind != Kind::Json {
        append_turn(turns, &default_interaction_role(inherited), parts_from(value));
        return has_capacity(turns);
    }
    let steps = value.get("steps");
    if steps.is_array() {
        let mut role = canonical_role(&value.get("role").bytes());
        if role.is_empty() {
            role = inherited.to_owned();
        }
        steps.each(|_, child| interaction_value(turns, &child, &role));
        return has_capacity(turns);
    }
    let typ = lower_trim(&value.get("type"));
    let mut role = canonical_role(&value.get("role").bytes());
    if role.is_empty() {
        role = if typ.contains("system") || typ.contains("developer") {
            "system".into()
        } else if typ.contains("user") {
            "user".into()
        } else if typ.contains("model") || typ.contains("assistant") {
            "assistant".into()
        } else if typ.contains("tool") || typ.contains("function") {
            "tool".into()
        } else {
            default_interaction_role(inherited)
        };
    }
    let content = value.get("content");
    let mut parts = parts_from(&content);
    if parts.is_empty() && !content.exists() {
        parts = parts_from(value);
    }
    append_turn(turns, &role, parts);
    has_capacity(turns)
}

fn default_interaction_role(inherited: &str) -> String {
    match canonical_role(inherited.as_bytes()) {
        role if role.is_empty() => "user".into(),
        role => role,
    }
}

/// Go `canonicalPartsFromJSON`.
fn parts_from(value: &Res<'_>) -> Vec<Part> {
    if !value.exists() {
        return Vec::new();
    }
    match value.kind {
        Kind::String => vec![text_part(value)],
        Kind::Number | Kind::True | Kind::False => vec![Part {
            kind: "value".into(),
            value: value.raw().to_vec(),
            original_size: value.raw().len() as i64,
            ..Part::default()
        }],
        Kind::Json => {
            if is_reasoning(value) {
                return Vec::new();
            }
            if value.is_array() {
                let mut parts = Vec::new();
                let mut dropped = 0;
                value.each(|_, child| {
                    if parts.len() >= MAX_PARTS {
                        dropped += 1;
                        return true;
                    }
                    let added = parts_from(&child);
                    parts = limit_parts(std::mem::take(&mut parts), added);
                    true
                });
                if dropped > 0 {
                    parts = limit_count(parts, dropped);
                }
                return parts;
            }
            let text = value.get("text");
            if text.kind == Kind::String {
                return vec![text_part(&text)];
            }
            let content = value.get("content");
            if content.exists() {
                return parts_from(&content);
            }
            let parts = value.get("parts");
            if parts.exists() {
                return parts_from(&parts);
            }
            let typ = lower_trim(&value.get("type"));
            if matches!(typ.as_str(), "input_text" | "output_text" | "text") && text.exists() {
                return vec![text_part(&text)];
            }
            if typ.contains("tool") || typ.contains("function_call") || typ == "function" {
                return vec![json_part(format!("tool:{typ}"), value)];
            }
            if let Some(kind) = gemini_tool_kind(value) {
                return vec![json_part(kind.into(), value)];
            }
            let media = [
                "image_url",
                "inlineData",
                "inline_data",
                "fileData",
                "file_data",
                "source",
            ];
            if media.iter().any(|key| value.get(*key).exists()) {
                return vec![json_part("media".into(), value)];
            }
            vec![json_part("json".into(), value)]
        }
        Kind::Null => vec![json_part("value".into(), value)],
    }
}

/// Go `canonicalTextPart`.
fn text_part(value: &Res<'_>) -> Part {
    let text = normalize_text(&value.bytes(), false);
    if text.len() > LARGE_PART {
        return Part {
            kind: "text".into(),
            value: sparse_sample(&text, SPARSE_BYTES),
            digest: sha_hex(&text),
            original_size: text.len() as i64,
            sampled: true,
            ..Part::default()
        };
    }
    Part {
        kind: "text".into(),
        original_size: text.len() as i64,
        value: text,
        ..Part::default()
    }
}

/// Go `canonicalJSONPart`: small values as Go re-marshals them after decoding into `any`
/// (sorted keys, float64 numbers, HTML-escaped); large ones sampled with a digest.
fn json_part(kind: String, value: &Res<'_>) -> Part {
    let raw = value.raw();
    if raw.len() > LARGE_PART {
        return Part {
            kind,
            value: sparse_sample(raw, SPARSE_BYTES),
            digest: sha_hex(raw),
            original_size: raw.len() as i64,
            sampled: true,
            ..Part::default()
        };
    }
    let raw = GoValue::parse_f64(raw).map_or_else(|| raw.to_vec(), |v| v.marshal());
    Part {
        kind,
        original_size: raw.len() as i64,
        value: raw,
        ..Part::default()
    }
}

fn is_marker(part: &Part) -> bool {
    part.kind == "value" && part.value.starts_with(b"<truncated:")
}

/// Go `limitCanonicalParts`: at most 256 parts, the rest folded into one marker that
/// counts them.
pub(super) fn limit_parts(mut parts: Vec<Part>, mut added: Vec<Part>) -> Vec<Part> {
    if added.is_empty() {
        return parts;
    }
    let mut existing_dropped = 0;
    let has_marker = added.last().is_some_and(is_marker);
    if has_marker {
        existing_dropped = added.pop().map_or(0, |m| m.original_size);
    }
    let space = MAX_PARTS as i64 - parts.len() as i64;
    if space <= 0 {
        return limit_count(parts, added.len() as i64 + existing_dropped);
    }
    let space = space as usize;
    if added.len() > space {
        let dropped = (added.len() - space) as i64 + existing_dropped;
        added.truncate(space);
        parts.extend(added);
        return limit_count(parts, dropped);
    }
    parts.extend(added);
    if has_marker || existing_dropped > 0 {
        return limit_count(parts, existing_dropped);
    }
    parts
}

/// Go `limitCanonicalPartsCount`.
fn limit_count(mut parts: Vec<Part>, dropped: i64) -> Vec<Part> {
    if dropped <= 0 {
        return parts;
    }
    if let Some(marker) = parts.last_mut().filter(|p| is_marker(p)) {
        marker.original_size += dropped;
        marker.value = format!("<truncated:{} parts>", marker.original_size).into_bytes();
        return parts;
    }
    parts.push(Part {
        kind: "value".into(),
        value: format!("<truncated:{dropped} parts>").into_bytes(),
        original_size: dropped,
        ..Part::default()
    });
    parts
}
