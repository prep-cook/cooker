//! Codex tool schema normalization.
use super::*;
use crate::rawjson;
use std::borrow::Cow;
use std::collections::HashSet;

/// `helps.NormalizeCodexToolSchemas` (codex_tool_schema.go): strip what strict upstream
/// validators reject, then collapse large pure-`const` unions into `enum`. Only the Codex
/// executors call it, so it lives here rather than in `crate::payload`.
pub(crate) fn normalize_tool_schemas(body: String) -> String {
    let tools = rawjson::get(&body, "tools");
    match normalize_tool_list(&tools) {
        Some(updated) => set_raw(body, "tools", &updated),
        None => body,
    }
}

fn normalize_tool_list(tools: &rawjson::Value<'_>) -> Option<String> {
    if tools.kind() != Kind::Array {
        return None;
    }
    rewrite_values(tools, normalize_tool)
}

/// `container` with each value `edit` returns text for replaced, in one pass: setting each by
/// its path would copy the whole container once per value.
fn rewrite_values(
    container: &rawjson::Value<'_>,
    edit: impl Fn(&rawjson::Value<'_>) -> Option<String>,
) -> Option<String> {
    let raw = container.json();
    let mut out = String::new();
    let mut offset = 0;
    let mut changed = false;
    container.each(|_, value| {
        if let Some(updated) = edit(&value) {
            let start = value.json().as_ptr() as usize - raw.as_ptr() as usize;
            out.push_str(&raw[offset..start]);
            out.push_str(&updated);
            offset = start + value.json().len();
            changed = true;
        }
        true
    });
    changed.then(|| {
        out.push_str(&raw[offset..]);
        out
    })
}

fn normalize_tool(tool: &rawjson::Value<'_>) -> Option<String> {
    let kind = tool.get("type");
    match kind.str() {
        "namespace" => {
            let inner = normalize_tool_list(&tool.get("tools"))?;
            Some(set_raw(tool.json(), "tools", &inner))
        }
        "function" | "custom" => {
            let params = tool.get("parameters");
            if params.kind() != Kind::Object {
                return None;
            }
            let stripped = strip_incompatible(params.json());
            let mut changed = stripped.is_some();
            let mut raw = stripped.map_or_else(|| Cow::Borrowed(params.json()), Cow::Owned);
            if let Some(updated) = normalize_properties(&raw) {
                raw = updated.into();
                changed = true;
            }
            changed.then(|| set_raw(tool.json(), "parameters", &raw))
        }
        _ => None,
    }
}

/// `params` with its large unions collapsed. Go sets each property by a path that leaves
/// `*`, `?` and the like in its name as path syntax, so such a name may edit another
/// property; a schema with one is edited by path too, in Go's order.
fn normalize_properties(params: &str) -> Option<String> {
    let properties = rawjson::get(params, "properties");
    if properties.kind() != Kind::Object {
        return None;
    }
    let mut literal = true;
    properties.each(|name, _| {
        literal = literal_key(name.json());
        literal
    });
    if literal {
        let updated = rewrite_values(&properties, normalize_property)?;
        return Some(set_raw(params, "properties", &updated));
    }
    let mut updates = Vec::new();
    properties.each(|name, prop| {
        if let Some(updated) = normalize_property(&prop) {
            updates.push((name.str().to_owned(), updated));
        }
        true
    });
    if updates.is_empty() {
        return None;
    }
    let mut out = params.to_owned();
    for (name, updated) in updates {
        let key = name.replace('\\', "\\\\").replace('.', "\\.").replace(':', "\\:");
        out = set_raw(out, &format!("properties.{key}"), &updated);
    }
    Some(out)
}

/// Whether a quoted key, as written, names only itself in a path once `.` and `:` are escaped.
fn literal_key(raw: &str) -> bool {
    let key = raw.trim_matches('"');
    !key.is_empty() && !key.bytes().any(|c| b"*?|#@!{}[]\\".contains(&c))
}

/// `stripIncompatiblePatternsFromJSON`: drops `pattern`s (and `patternProperties` keys)
/// with unsupported regex escapes, integer numeric bounds outside int64 (57d005fe) and
/// `uniqueItems`, visiting only subschema locations. A changed schema is re-encoded as Go's
/// Encoder writes a `map[string]any` (sorted keys, no HTML escaping, literal numbers).
fn strip_incompatible(raw: &str) -> Option<String> {
    // Go's fast path: a JSON-escaped `\\p{` contains `\p{`; `\\0`; any `\u` escape;
    // the four bound keywords; `uniqueItems`.
    if !["\\p{", "\\P{", "\\u", "\\\\0", "inimum", "aximum", "\"uniqueItems\""]
        .iter()
        .any(|needle| raw.contains(needle))
    {
        return None;
    }
    let mut root = crate::json::GoValue::parse(raw.as_bytes())?;
    if root == crate::json::GoValue::Null || !strip_schema(&mut root) {
        return None;
    }
    String::from_utf8(root.marshal_no_html()).ok()
}

/// `codexNumericBoundKeywords`.
const NUMERIC_BOUNDS: [&str; 4] = ["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum"];

/// `stripIncompatiblePatterns`.
fn strip_schema(value: &mut crate::json::GoValue) -> bool {
    use crate::json::GoValue;
    let escape = |s: &str| crate::schema::has_unsupported_unicode_property_escape(s.as_bytes());
    let mut changed = false;
    match value {
        GoValue::Object(map) => {
            if matches!(map.get("pattern"), Some(GoValue::String(p)) if escape(p)) {
                map.remove("pattern");
                changed = true;
            }
            changed |= map.remove("uniqueItems").is_some();
            for key in NUMERIC_BOUNDS {
                if matches!(map.get(key), Some(GoValue::Number(n)) if bound_out_of_int64(n)) {
                    map.remove(key);
                    changed = true;
                }
            }
            if let Some(GoValue::Object(patterns)) = map.get_mut("patternProperties") {
                patterns.retain(|key, sub| {
                    if escape(key) {
                        changed = true;
                        return false;
                    }
                    changed |= strip_schema(sub);
                    true
                });
            }
            for key in crate::schema::SCHEMA_MAP_KEYWORDS {
                let key = std::str::from_utf8(key).unwrap_or_default();
                if key == "patternProperties" {
                    continue;
                }
                if let Some(GoValue::Object(sub)) = map.get_mut(key) {
                    for schema in sub.values_mut() {
                        changed |= strip_schema(schema);
                    }
                }
            }
            for key in crate::schema::SCHEMA_VALUE_KEYWORDS {
                match map.get_mut(std::str::from_utf8(key).unwrap_or_default()) {
                    Some(sub @ GoValue::Object(_)) => changed |= strip_schema(sub),
                    Some(GoValue::Array(items)) => {
                        for item in items {
                            changed |= strip_schema(item);
                        }
                    }
                    _ => {}
                }
            }
        }
        GoValue::Array(items) => {
            for item in items {
                changed |= strip_schema(item);
            }
        }
        _ => {}
    }
    changed
}

/// `isNumericBoundOutOfInt64`: whether a JSON number is an integer outside int64. A
/// fraction or a negative effective exponent is not an integer and stays.
fn bound_out_of_int64(number: &str) -> bool {
    use std::num::IntErrorKind::{NegOverflow, PosOverflow};
    let overflows = |text: &str| matches!(text.parse::<i64>(), Err(e) if matches!(e.kind(), PosOverflow | NegOverflow));
    let raw = number.trim();
    if raw.is_empty() {
        return false;
    }
    if !raw.contains(['.', 'e', 'E']) {
        return overflows(raw);
    }
    let (negative, s) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw.strip_prefix('+').unwrap_or(raw)),
    };
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(at) => {
            let (mantissa, exp) = (&s[..at], &s[at + 1..]);
            match exp.parse::<i64>() {
                Ok(exp) => (mantissa, exp),
                Err(e) if matches!(e.kind(), PosOverflow | NegOverflow) => {
                    return !exp.starts_with('-') && !mantissa.trim_matches(['0', '.']).is_empty();
                }
                Err(_) => return false,
            }
        }
        None => (s, 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((_, frac)) if frac.contains('.') => return false,
        Some(parts) => parts,
        None => (mantissa, ""),
    };
    if int_part.is_empty() && frac_part.is_empty() {
        return false;
    }
    if !int_part.bytes().chain(frac_part.bytes()).all(|b| b.is_ascii_digit()) {
        return false;
    }
    let digits = format!("{int_part}{frac_part}");
    let significant = digits.trim_start_matches('0');
    if significant.is_empty() {
        return false;
    }
    let len = raw.len() as i64;
    if exp < -len {
        return false;
    }
    if exp > len + 20 {
        return true;
    }
    let trimmed = significant.trim_end_matches('0');
    let trailing_zeros = (significant.len() - trimmed.len()) as i64;
    let effective = exp - frac_part.len() as i64 + trailing_zeros;
    if effective < 0 {
        return false;
    }
    if effective > 19 || trimmed.len() as i64 + effective > 19 {
        return true;
    }
    let sign = if negative { "-" } else { "" };
    overflows(&format!("{sign}{trimmed}{}", "0".repeat(effective as usize)))
}

fn normalize_property(prop: &rawjson::Value<'_>) -> Option<String> {
    if prop.kind() != Kind::Object {
        return None;
    }
    let name = match (prop.get("oneOf").exists(), prop.get("anyOf").exists()) {
        (true, false) => "oneOf",
        (false, true) => "anyOf",
        _ => return None,
    };
    let union = prop.get(name);
    let branches = union.array();
    if union.kind() != Kind::Array || branches.len() < 8 {
        return None;
    }
    // A set: the client chooses how many branches there are.
    let mut keys = HashSet::new();
    let mut raws = Vec::new();
    for branch in &branches {
        if branch.kind() != Kind::Object {
            return None;
        }
        let mut only_const = true;
        branch.each(|k, _| {
            only_const &= matches!(k.str(), "const" | "description" | "title");
            true
        });
        let value = branch.get("const");
        if !only_const || !value.exists() {
            return None;
        }
        if !keys.insert(canonical_key(&value)?) {
            return None;
        }
        raws.push(value.json().to_owned());
    }
    let existing = prop.get("enum");
    if existing.exists() && existing.kind() == Kind::Array {
        let mut existing_keys = Vec::new();
        for v in existing.array() {
            existing_keys.push(canonical_key(&v)?);
        }
        // The same count, all in the union and none twice: the same set.
        let count = existing_keys.len();
        let same = count == keys.len()
            && existing_keys.iter().all(|key| keys.contains(key))
            && existing_keys.into_iter().collect::<HashSet<_>>().len() == count;
        return same.then(|| delete(prop.json(), name));
    }
    let with_enum = set_raw(prop.json(), "enum", &format!("[{}]", raws.join(",")));
    Some(delete(with_enum, name))
}

/// `canonicalJSONValueKey`: numbers compare as exact rationals (`1` == `1.0` == `1e0`).
fn canonical_key(value: &rawjson::Value<'_>) -> Option<String> {
    Some(match value.kind() {
        Kind::String => format!("s:{}", value.str()),
        Kind::Number => format!("n:{}", rational(value.json().trim())),
        Kind::True => "b:true".into(),
        Kind::False => "b:false".into(),
        Kind::Null => "null".into(),
        _ => return None,
    })
}

/// Exact decimal normal form of a JSON number: sign, significant digits, exponent.
pub(super) fn rational(raw: &str) -> String {
    let (mantissa, exp) = match raw.find(['e', 'E']) {
        Some(i) => (&raw[..i], raw[i + 1..].parse::<i64>().unwrap_or(0)),
        None => (raw, 0),
    };
    let negative = mantissa.starts_with('-');
    let mantissa = mantissa.trim_start_matches(['-', '+']);
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{int}{frac}");
    let exp = exp - frac.len() as i64;
    let digits = digits.trim_start_matches('0');
    if digits.is_empty() {
        return "0".into();
    }
    let trimmed = digits.trim_end_matches('0');
    let exp = exp + (digits.len() - trimmed.len()) as i64;
    format!("{}{trimmed}e{exp}", if negative { "-" } else { "" })
}
