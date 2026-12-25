//! Repairing malformed schema objects.

use super::*;

fn is_known_keyword_or_extension(key: &str) -> bool {
    key.starts_with("x-")
        || matches!(
            key,
            "properties"
                | "patternProperties"
                | "additionalProperties"
                | "items"
                | "prefixItems"
                | "$defs"
                | "definitions"
                | "dependentSchemas"
                | "dependentRequired"
                | "dependencies"
                | "if"
                | "then"
                | "else"
                | "not"
                | "contains"
                | "propertyNames"
                | "unevaluatedProperties"
                | "unevaluatedItems"
                | "contentSchema"
                | "additionalItems"
                | "default"
                | "const"
                | "example"
                | "examples"
                | "discriminator"
                | "xml"
                | "externalDocs"
                | "enumDescriptions"
                | "enumTitles"
        )
}

// strings.EqualFold against an ASCII word with no special Unicode folds ("object" and
// "array" contain neither k nor s) is an ASCII case-insensitive comparison.
fn is_non_object_type(t: Option<&GoValue>) -> bool {
    match t {
        Some(GoValue::String(s)) => !s.is_empty() && !s.eq_ignore_ascii_case("object"),
        Some(GoValue::Array(items)) => {
            !items
                .iter()
                .any(|i| matches!(i, GoValue::String(s) if s.eq_ignore_ascii_case("object")))
                && !items.is_empty()
        }
        _ => false,
    }
}

fn is_array_type(t: Option<&GoValue>) -> bool {
    match t {
        Some(GoValue::String(s)) => s.eq_ignore_ascii_case("array"),
        Some(GoValue::Array(items)) => items
            .iter()
            .any(|i| matches!(i, GoValue::String(s) if s.eq_ignore_ascii_case("array"))),
        _ => false,
    }
}

/// `clone["type"] == nil || clone["type"] == ""`.
fn type_unset(t: Option<&GoValue>) -> bool {
    matches!(t, None | Some(GoValue::Null)) || matches!(t, Some(GoValue::String(s)) if s.is_empty())
}

fn is_api_request_document(m: &Map) -> bool {
    for key in [
        "tools",
        "contents",
        "messages",
        "functionDeclarations",
        "function_declarations",
    ] {
        if matches!(m.get(key), Some(GoValue::Array(_))) {
            return true;
        }
    }
    matches!(m.get("request"), Some(GoValue::Object(r)) if is_api_request_document(r))
}

pub(super) fn normalize_malformed_schema_objects(json: Vec<u8>, add_missing_array_items: bool) -> Vec<u8> {
    if json.is_empty() {
        return json;
    }
    let Some(root) = decode_first(&json) else {
        return json;
    };
    if root == GoValue::Bool(true) {
        return b"{}".to_vec();
    }
    let root = match root.into_object().ok() {
        Some(map) if !is_api_request_document(&map) => map,
        _ => return json,
    };
    if root.len() == 1 {
        match root.get("schema") {
            Some(GoValue::Object(inner)) => {
                let (repaired, modified) = repair_node(inner, add_missing_array_items);
                if !modified {
                    return json;
                }
                let mut wrapped = Map::new();
                wrapped.insert("schema".into(), GoValue::Object(repaired));
                return GoValue::Object(wrapped).marshal_no_html();
            }
            Some(GoValue::Bool(true)) => return br#"{"schema":{}}"#.to_vec(),
            _ => {}
        }
    }
    let (repaired, modified) = repair_node(&root, add_missing_array_items);
    if !modified {
        return json;
    }
    GoValue::Object(repaired).marshal_no_html()
}

fn string_array(value: Option<&GoValue>) -> Vec<String> {
    match value {
        Some(GoValue::Array(items)) => items
            .iter()
            .filter_map(|i| match i {
                GoValue::String(s) => Some(s.clone()),
                _ => None,
            })
            .collect(),
        _ => vec![],
    }
}

fn merge_string_slices(existing: Vec<String>, promoted: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    existing
        .into_iter()
        .chain(promoted.iter().cloned())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect()
}

fn promote_required(clone: &mut Map, promoted: &[String]) {
    let merged = merge_string_slices(string_array(clone.get("required")), promoted);
    // A nil []string marshals as null.
    let value = if merged.is_empty() {
        GoValue::Null
    } else {
        GoValue::Array(merged.into_iter().map(GoValue::String).collect())
    };
    clone.insert("required".into(), value);
}

fn empty_object() -> GoValue {
    GoValue::Object(Map::new())
}

fn repair_node(node: &Map, add_items: bool) -> (Map, bool) {
    let mut modified = false;
    let mut clone = node.clone();

    if !is_non_object_type(clone.get("type")) {
        let bare: Map = clone
            .iter()
            .filter(|(k, v)| matches!(v, GoValue::Object(_)) && !is_known_keyword_or_extension(k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if !bare.is_empty() {
            let (repaired, promoted, _) = repair_property_map(&bare, add_items);
            for k in bare.keys() {
                clone.remove(k);
            }
            match clone.get_mut("properties") {
                Some(GoValue::Object(existing)) => existing.extend(repaired),
                _ => {
                    clone.insert("properties".into(), GoValue::Object(repaired));
                    clone
                        .entry("type".into())
                        .or_insert_with(|| GoValue::String("object".into()));
                }
            }
            if !promoted.is_empty() {
                promote_required(&mut clone, &promoted);
            }
            modified = true;
        }
    }

    if let Some(GoValue::Object(props)) = clone.get("properties") {
        let props = props.clone();
        if !clone.contains_key("type") {
            clone.insert("type".into(), GoValue::String("object".into()));
            modified = true;
        }
        let (repaired, promoted, props_modified) = repair_property_map(&props, add_items);
        if props_modified {
            clone.insert("properties".into(), GoValue::Object(repaired));
            modified = true;
        }
        if !promoted.is_empty() {
            promote_required(&mut clone, &promoted);
            modified = true;
        }
    }

    // A node still holding a $ref gets neither: both would clobber the target during inlining.
    if add_items && matches!(clone.get("$ref"), None | Some(GoValue::Null)) {
        if is_array_type(clone.get("type")) {
            if !clone.contains_key("items") {
                let mut items = Map::new();
                items.insert("type".into(), GoValue::String("string".into()));
                clone.insert("items".into(), GoValue::Object(items));
                modified = true;
            }
        } else if clone.contains_key("items") && type_unset(clone.get("type")) {
            clone.insert("type".into(), GoValue::String("array".into()));
            modified = true;
        }
    }

    match clone.get("items") {
        Some(GoValue::Object(items)) => {
            let (repaired, m) = repair_node(items, add_items);
            if m {
                clone.insert("items".into(), GoValue::Object(repaired));
                modified = true;
            }
        }
        Some(GoValue::Array(list)) => {
            if let Some(repaired) = repair_list(list, add_items) {
                clone.insert("items".into(), GoValue::Array(repaired));
                modified = true;
            }
        }
        Some(GoValue::Bool(true)) => {
            clone.insert("items".into(), empty_object());
            modified = true;
        }
        _ => {}
    }

    if let Some(GoValue::Object(add)) = clone.get("additionalProperties") {
        let (repaired, m) = repair_node(add, add_items);
        if m {
            clone.insert("additionalProperties".into(), GoValue::Object(repaired));
            modified = true;
        }
    }
    if let Some(GoValue::Object(pattern)) = clone.get("patternProperties") {
        let (repaired, _, m) = repair_property_map(pattern, add_items);
        if m {
            clone.insert("patternProperties".into(), GoValue::Object(repaired));
            modified = true;
        }
    }
    for key in [
        "if",
        "then",
        "else",
        "not",
        "contains",
        "propertyNames",
        "unevaluatedProperties",
        "unevaluatedItems",
        "contentSchema",
        "additionalItems",
    ] {
        match clone.get(key) {
            Some(GoValue::Object(sub)) => {
                let (repaired, m) = repair_node(sub, add_items);
                if m {
                    clone.insert(key.into(), GoValue::Object(repaired));
                    modified = true;
                }
            }
            Some(GoValue::Bool(true)) => {
                clone.insert(key.into(), empty_object());
                modified = true;
            }
            _ => {}
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(GoValue::Array(list)) = clone.get(key)
            && let Some(repaired) = repair_list(list, add_items)
        {
            clone.insert(key.into(), GoValue::Array(repaired));
            modified = true;
        }
    }
    for key in ["$defs", "definitions", "dependentSchemas", "dependencies"] {
        if let Some(GoValue::Object(defs)) = clone.get(key) {
            let mut repaired = Map::new();
            let mut defs_modified = false;
            for (k, v) in defs {
                let value = match v {
                    GoValue::Object(def) => {
                        let (r, m) = repair_node(def, add_items);
                        defs_modified |= m;
                        GoValue::Object(r)
                    }
                    GoValue::Bool(true) => {
                        defs_modified = true;
                        empty_object()
                    }
                    other => other.clone(),
                };
                repaired.insert(k.clone(), value);
            }
            if defs_modified {
                clone.insert(key.into(), GoValue::Object(repaired));
                modified = true;
            }
        }
    }
    (clone, modified)
}

/// repairSchemaList: `Some` only when an entry changed.
fn repair_list(list: &[GoValue], add_items: bool) -> Option<Vec<GoValue>> {
    let mut modified = false;
    let repaired = list
        .iter()
        .map(|item| match item {
            GoValue::Object(m) => {
                let (r, changed) = repair_node(m, add_items);
                modified |= changed;
                GoValue::Object(r)
            }
            GoValue::Bool(true) => {
                modified = true;
                empty_object()
            }
            other => other.clone(),
        })
        .collect();
    modified.then_some(repaired)
}

fn repair_property_map(props: &Map, add_items: bool) -> (Map, Vec<String>, bool) {
    let mut out = Map::new();
    let mut promoted = vec![];
    let mut modified = false;
    for (k, v) in props {
        match v {
            GoValue::Bool(true) => {
                out.insert(k.clone(), empty_object());
                modified = true;
            }
            GoValue::Object(child) => {
                let mut child = child.clone();
                if let Some(GoValue::Bool(required)) = child.get("required").cloned() {
                    child.remove("required");
                    modified = true;
                    if required {
                        promoted.push(k.clone());
                    }
                }
                let (repaired, m) = repair_node(&child, add_items);
                modified |= m;
                out.insert(k.clone(), GoValue::Object(repaired));
            }
            other => {
                out.insert(k.clone(), other.clone());
            }
        }
    }
    promoted.sort();
    (out, promoted, modified)
}
