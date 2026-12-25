//! Removing unsupported keywords and filling required fields.

use super::*;

// ---------------------------------------------------------------------------------------
// Phase 3: cleanup

fn delete_keyword_paths(mut json: Vec<u8>, keywords: &[&[u8]], keep: impl Fn(&[u8], &[u8], &[u8]) -> bool) -> Vec<u8> {
    let by_field = find_paths_by_fields(&json, keywords);
    let mut paths = vec![];
    for key in keywords {
        for p in by_field.get(*key).into_iter().flatten() {
            if is_property_definition(trim_suffix(p, &[b".", *key].concat())) || keep(key, p, &json) {
                continue;
            }
            paths.push(p.clone());
        }
    }
    for p in depth_sorted(paths) {
        gj::delete(&mut json, &p);
    }
    json
}

pub(super) fn remove_unsupported_keywords(json: Vec<u8>, options: Options) -> Vec<u8> {
    let mut keywords = constraint_keywords(options);
    keywords.extend([
        &b"$schema"[..],
        b"$defs",
        b"definitions",
        b"const",
        b"$ref",
        b"$id",
        b"id",
        b"additionalProperties",
        b"$anchor",
        b"$vocabulary",
        b"$dynamicRef",
        b"$dynamicAnchor",
        b"propertyNames",
        b"patternProperties",
        b"dependentRequired",
        b"dependentSchemas",
        b"dependencies",
        b"if",
        b"then",
        b"else",
        b"$comment",
        b"enumDescriptions",
        b"enumTitles",
        b"prefill",
        b"deprecated",
        b"encrypted",
        b"discriminator",
        b"readOnly",
        b"writeOnly",
        b"additionalItems",
        b"unevaluatedProperties",
        b"unevaluatedItems",
        b"contentSchema",
        b"contentMediaType",
        b"contentEncoding",
    ]);
    if options.antigravity_semantics {
        keywords.push(b"not");
    }
    let json = delete_keyword_paths(json, &keywords, |key, p, json| {
        key == b"additionalProperties"
            && (options.preserve_all_additional_properties
                || (options.preserve_additional_properties_false && gj::get(json, p).kind == Kind::False))
    });
    remove_extension_fields(json)
}

fn remove_extension_fields(mut json: Vec<u8>) -> Vec<u8> {
    let mut paths = vec![];
    walk_extensions(&gj::parse(&json), b"", &mut paths);
    for p in paths {
        gj::delete(&mut json, &p);
    }
    json
}

fn walk_extensions(value: &Res<'_>, path: &[u8], paths: &mut Vec<Vec<u8>>) {
    if value.is_array() {
        let items = value.array();
        for (i, item) in items.iter().enumerate().rev() {
            walk_extensions(item, &join_path(path, i.to_string().as_bytes()), paths);
        }
        return;
    }
    if value.is_object() {
        value.each(|key, child| {
            let key = key.bytes();
            let child_path = join_path(path, &escape_key(&key));
            if key.starts_with(b"x-") && !is_property_definition(path) {
                paths.push(child_path);
            } else if is_literal_value_keyword(&key) && !is_property_definition(path) {
                // literal values are client data
            } else {
                walk_extensions(&child, &child_path, paths);
            }
            true
        });
    }
}

pub(super) fn remove_keywords(json: Vec<u8>, keywords: &[&[u8]]) -> Vec<u8> {
    delete_keyword_paths(json, keywords, |_, _, _| false)
}

fn filter_required(json: &mut Vec<u8>, parent: &[u8], name: &[u8]) {
    let path = join_path(parent, b"required");
    let required = gj::get(json, &path);
    if !required.is_array() {
        return;
    }
    let kept: Vec<Vec<u8>> = required
        .array()
        .iter()
        .map(|r| r.bytes().into_owned())
        .filter(|r| r != name)
        .collect();
    if kept.is_empty() {
        gj::delete(json, &path);
    } else {
        gj::set_strs(json, &path, &kept);
    }
}

pub(super) fn remove_placeholder_fields(mut json: Vec<u8>) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"_")) {
        let Some(parent) = p.strip_suffix(b".properties._") else {
            continue;
        };
        gj::delete(&mut json, &p);
        filter_required(&mut json, parent, b"_");
    }
    for p in depth_sorted(find_paths(&json, b"reason")) {
        let Some(parent) = p.strip_suffix(b".properties.reason") else {
            continue;
        };
        let props = gj::get(&json, &join_path(parent, b"properties"));
        let distinct: std::collections::HashSet<Vec<u8>> = props.map().into_iter().map(|(k, _)| k).collect();
        if !props.is_object() || distinct.len() != 1 {
            continue;
        }
        if gj::get(&json, &[&p[..], b".description"].concat()).bytes().as_ref() != PLACEHOLDER_REASON_DESCRIPTION {
            continue;
        }
        gj::delete(&mut json, &p);
        filter_required(&mut json, parent, b"reason");
    }
    json
}

pub(super) fn cleanup_required_fields(mut json: Vec<u8>) -> Vec<u8> {
    for p in find_paths(&json, b"required") {
        let parent = trim_suffix(&p, b".required").to_vec();
        let required = gj::get(&json, &p).into_owned();
        let props = gj::get(&json, &join_path(&parent, b"properties")).into_owned();
        if !required.is_array() {
            continue;
        }
        if !props.is_object() {
            gj::delete(&mut json, &p);
            continue;
        }
        let names = required.array();
        let valid: Vec<Vec<u8>> = names
            .iter()
            .map(|r| r.bytes().into_owned())
            .filter(|key| props.get(&escape_key(key)).exists())
            .collect();
        if valid.len() != names.len() {
            if valid.is_empty() {
                gj::delete(&mut json, &p);
            } else {
                gj::set_strs(&mut json, &p, &valid);
            }
        }
    }
    json
}

/// sanitizeObjectProperties: a node declaring `properties` is typed `object`.
pub(super) fn sanitize_object_properties(mut json: Vec<u8>) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"properties")) {
        let parent = trim_suffix(&p, b".properties").to_vec();
        if is_property_definition(&parent) || !gj::get(&json, &p).is_object() {
            continue;
        }
        let type_path = join_path(&parent, b"type");
        if !gj::get(&json, &type_path).bytes().eq_ignore_ascii_case(b"object") {
            gj::set_str(&mut json, &type_path, "object");
        }
    }
    json
}

/// sanitizeArrayItems; with `add_missing`, an array node still lacking `items` after
/// reference inlining gets Phase 0's placeholder.
pub(super) fn sanitize_array_items(mut json: Vec<u8>, add_missing: bool) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"items")) {
        let parent = trim_suffix(&p, b".items").to_vec();
        if is_property_definition(&parent) {
            continue;
        }
        let type_path = join_path(&parent, b"type");
        let t = gj::get(&json, &type_path).bytes().into_owned();
        if t.is_empty() {
            gj::set_str(&mut json, &type_path, "array");
        } else if !t.eq_ignore_ascii_case(b"array") {
            gj::delete(&mut json, &p);
        }
    }
    if !add_missing {
        return json;
    }
    for p in depth_sorted(find_paths(&json, b"type")) {
        let parent = trim_suffix(&p, b".type").to_vec();
        if is_property_definition(&parent) || !is_array_declared(&gj::get(&json, &p)) {
            continue;
        }
        if gj::get(&json, &join_path(&parent, b"items")).exists()
            || gj::get(&json, &join_path(&parent, b"$ref")).exists()
        {
            continue;
        }
        gj::set_raw(&mut json, &join_path(&parent, b"items"), br#"{"type":"string"}"#);
    }
    json
}

/// isArrayDeclaredType on a gjson value.
fn is_array_declared(t: &Res<'_>) -> bool {
    match t.kind {
        Kind::String => t.bytes().eq_ignore_ascii_case(b"array"),
        _ if t.is_array() => t
            .array()
            .iter()
            .any(|i| i.kind == Kind::String && i.bytes().eq_ignore_ascii_case(b"array")),
        _ => false,
    }
}

pub(super) fn add_empty_schema_placeholder(mut json: Vec<u8>) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"type")) {
        if !gj::get(&json, &p).bytes().eq_ignore_ascii_case(b"object") {
            continue;
        }
        let parent = trim_suffix(&p, b".type").to_vec();
        let props_path = join_path(&parent, b"properties");
        let props = gj::get(&json, &props_path).into_owned();
        let required_path = join_path(&parent, b"required");
        let required = gj::get(&json, &required_path);
        let has_required = required.is_array() && !required.array().is_empty();
        if gj::get(&json, &join_path(&parent, b"anyOf")).is_array()
            || gj::get(&json, &join_path(&parent, b"oneOf")).is_array()
        {
            continue;
        }
        if !props.exists() || (props.is_object() && props.map().is_empty()) {
            let reason = join_path(&props_path, b"reason");
            gj::set_str(&mut json, &[&reason[..], b".type"].concat(), "string");
            gj::set_str(
                &mut json,
                &[&reason[..], b".description"].concat(),
                PLACEHOLDER_REASON_DESCRIPTION,
            );
            gj::set_strs(&mut json, &required_path, &["reason"]);
            continue;
        }
        if props.is_object() && !has_required {
            if parent.is_empty() {
                continue;
            }
            let placeholder = join_path(&props_path, b"_");
            if !gj::get(&json, &placeholder).exists() {
                gj::set_str(&mut json, &[&placeholder[..], b".type"].concat(), "boolean");
            }
            gj::set_strs(&mut json, &required_path, &["_"]);
        }
    }
    json
}
