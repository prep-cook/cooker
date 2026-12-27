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
    let mut root = match root.into_object().ok() {
        Some(map) if !is_api_request_document(&map) => map,
        _ => return json,
    };
    if root.len() == 1 {
        match root.get_mut("schema") {
            Some(GoValue::Object(inner)) => {
                if !repair_node(inner, add_missing_array_items) {
                    return json;
                }
                return GoValue::Object(root).marshal_no_html();
            }
            Some(GoValue::Bool(true)) => return br#"{"schema":{}}"#.to_vec(),
            _ => {}
        }
    }
    if !repair_node(&mut root, add_missing_array_items) {
        return json;
    }
    GoValue::Object(root).marshal_no_html()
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

/// Repairs `node` and everything below it in place, so that a deep schema is never copied
/// per level; true when anything changed.
fn repair_node(node: &mut Map, add_items: bool) -> bool {
    let mut modified = lift_bare_properties(node, add_items);
    modified |= repair_declared_properties(node, add_items);
    modified |= add_items && complete_array(node);
    modified |= repair_subschemas(node, add_items);
    modified
}

/// Unknown members holding objects are properties written one level too high.
fn lift_bare_properties(node: &mut Map, add_items: bool) -> bool {
    if is_non_object_type(node.get("type")) {
        return false;
    }
    let names: Vec<String> = node
        .iter()
        .filter(|(k, v)| matches!(v, GoValue::Object(_)) && !is_known_keyword_or_extension(k))
        .map(|(k, _)| k.clone())
        .collect();
    if names.is_empty() {
        return false;
    }
    let mut bare: Map = names.iter().filter_map(|name| node.remove_entry(name)).collect();
    let (promoted, _) = repair_property_map(&mut bare, add_items);
    match node.get_mut("properties") {
        Some(GoValue::Object(existing)) => existing.append(&mut bare),
        _ => {
            node.insert("properties".into(), GoValue::Object(bare));
            node.entry("type".into())
                .or_insert_with(|| GoValue::String("object".into()));
        }
    }
    if !promoted.is_empty() {
        promote_required(node, &promoted);
    }
    true
}

fn repair_declared_properties(node: &mut Map, add_items: bool) -> bool {
    if !matches!(node.get("properties"), Some(GoValue::Object(_))) {
        return false;
    }
    let mut modified = false;
    if !node.contains_key("type") {
        node.insert("type".into(), GoValue::String("object".into()));
        modified = true;
    }
    let Some(GoValue::Object(props)) = node.get_mut("properties") else {
        return modified;
    };
    let (promoted, props_modified) = repair_property_map(props, add_items);
    modified |= props_modified;
    if !promoted.is_empty() {
        promote_required(node, &promoted);
        modified = true;
    }
    modified
}

/// Gives an array its items, and items their array type. A node still holding a $ref gets
/// neither: both would clobber the target during inlining.
fn complete_array(node: &mut Map) -> bool {
    if !matches!(node.get("$ref"), None | Some(GoValue::Null)) {
        return false;
    }
    if is_array_type(node.get("type")) {
        if node.contains_key("items") {
            return false;
        }
        let mut items = Map::new();
        items.insert("type".into(), GoValue::String("string".into()));
        node.insert("items".into(), GoValue::Object(items));
    } else if node.contains_key("items") && type_unset(node.get("type")) {
        node.insert("type".into(), GoValue::String("array".into()));
    } else {
        return false;
    }
    true
}

fn repair_subschemas(node: &mut Map, add_items: bool) -> bool {
    let mut modified = match node.get_mut("items") {
        Some(GoValue::Array(list)) => repair_list(list, add_items),
        Some(items) => repair_schema(items, add_items),
        None => false,
    };
    if let Some(GoValue::Object(add)) = node.get_mut("additionalProperties") {
        modified |= repair_node(add, add_items);
    }
    if let Some(GoValue::Object(pattern)) = node.get_mut("patternProperties") {
        modified |= repair_property_map(pattern, add_items).1;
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
        if let Some(sub) = node.get_mut(key) {
            modified |= repair_schema(sub, add_items);
        }
    }
    for key in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(GoValue::Array(list)) = node.get_mut(key) {
            modified |= repair_list(list, add_items);
        }
    }
    for key in ["$defs", "definitions", "dependentSchemas", "dependencies"] {
        if let Some(GoValue::Object(defs)) = node.get_mut(key) {
            for def in defs.values_mut() {
                modified |= repair_schema(def, add_items);
            }
        }
    }
    modified
}

/// One subschema; `true` becomes `{}`.
fn repair_schema(value: &mut GoValue, add_items: bool) -> bool {
    match value {
        GoValue::Object(node) => repair_node(node, add_items),
        GoValue::Bool(true) => {
            *value = empty_object();
            true
        }
        _ => false,
    }
}

fn repair_list(list: &mut [GoValue], add_items: bool) -> bool {
    list.iter_mut()
        .fold(false, |modified, item| repair_schema(item, add_items) | modified)
}

/// Repairs each property and takes its boolean `required` off it: the names that were
/// true, in order, and whether anything changed.
fn repair_property_map(props: &mut Map, add_items: bool) -> (Vec<String>, bool) {
    let mut promoted = vec![];
    let mut modified = false;
    for (name, value) in props.iter_mut() {
        if let GoValue::Object(child) = value
            && let Some(GoValue::Bool(required)) = child.get("required")
        {
            if *required {
                promoted.push(name.clone());
            }
            child.remove("required");
            modified = true;
        }
        modified |= repair_schema(value, add_items);
    }
    (promoted, modified)
}
