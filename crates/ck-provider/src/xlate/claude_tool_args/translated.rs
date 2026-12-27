//! Argument cleaning guided by the translated schema.

use super::*;

/// findTranslatedClaudeToolSchemas: the declarations the translated (sent) request
/// gave this tool, matched by the name actually sent when it can be derived.
pub(super) fn find_translated_schemas<'a>(translated: &'a [u8], name: &[u8], original: &[u8]) -> Vec<Res<'a>> {
    if name.is_empty() || translated.is_empty() || !gj::valid(translated) {
        return vec![];
    }
    let root = gj::parse(translated);
    let mut named: Vec<(Vec<u8>, Res<'a>)> = vec![];
    for tools in [root.get("tools"), root.get("request.tools")] {
        if !tools.is_array() {
            continue;
        }
        for group in tools.array() {
            let declarations = group.get("functionDeclarations");
            if !declarations.is_array() {
                continue;
            }
            for declaration in declarations.array() {
                let declared = trim_space(&declaration.get("name").bytes()).to_vec();
                if declared.is_empty() {
                    continue;
                }
                let mut schema = declaration.get("parametersJsonSchema");
                if !schema.exists() {
                    schema = declaration.get("parameters");
                }
                if schema.exists() && schema.is_object() {
                    named.push((declared, schema));
                }
            }
        }
    }
    if named.is_empty() {
        return vec![];
    }
    let canonical = canonical_tool_name(name);
    let sanitized = common::sanitize_function_name(name);
    let sent = crate::xlate::responses_tools::sanitized_function_name_map(original)
        .remove(name)
        .unwrap_or_default();
    let mut exact = vec![];
    let mut by_name: Vec<(Vec<u8>, Vec<Res<'a>>)> = vec![];
    for (declared, schema) in named {
        if declared == name || (!sent.is_empty() && declared == sent) {
            exact.push(schema.clone());
        }
        if canonical_tool_name(&declared) == canonical
            || declared == sanitized
            || common::sanitize_function_name(&declared) == sanitized
        {
            match by_name.iter_mut().find(|(n, _)| *n == declared) {
                Some((_, list)) => list.push(schema),
                None => by_name.push((declared, vec![schema])),
            }
        }
    }
    if !exact.is_empty() {
        return exact;
    }
    match by_name.len() {
        1 => by_name.pop().map(|(_, list)| list).unwrap_or_default(),
        _ => vec![],
    }
}

/// claudeOriginalDeclaresPropertyDeep.
fn declares_property_deep(
    schema: &Res<'_>,
    root: &Res<'_>,
    property: &[u8],
    depth: usize,
    visited: &mut HashSet<Vec<u8>>,
) -> bool {
    if depth > 16 || !schema.exists() || !schema.is_object() {
        return false;
    }
    let reference = schema.get("$ref");
    if reference.exists() {
        let value = reference.bytes().into_owned();
        if !visited.contains(&value)
            && let Some(target) = resolve_local_ref(root, &value)
        {
            visited.insert(value.clone());
            let declared = declares_property_deep(&target, root, property, depth + 1, visited);
            visited.remove(&value);
            if declared {
                return true;
            }
        }
    }
    if has_key(&schema.get("properties"), property)
        || schema.get("required").array().iter().any(|r| &*r.bytes() == property)
    {
        return true;
    }
    ["allOf", "anyOf", "oneOf"].iter().any(|keyword| {
        schema
            .get(*keyword)
            .array()
            .iter()
            .any(|branch| declares_property_deep(branch, root, property, depth + 1, visited))
    })
}

fn requires(schema: &Res<'_>, name: &[u8]) -> bool {
    schema.get("required").array().iter().any(|r| &*r.bytes() == name)
}

/// Whether the translated schemas show that `placeholder` was injected for this object.
fn placeholder_injected(placeholder: &[u8], translated: &[Res<'_>], top_level: bool, forbids: bool) -> bool {
    for schema in translated {
        let info = analyze(schema, schema);
        let Some(placeholder_schemas) = info.properties.get(placeholder) else {
            continue;
        };
        if placeholder == b"reason" {
            if requires(schema, b"reason")
                || placeholder_schemas
                    .iter()
                    .any(|p| &*p.get("description").bytes() == PLACEHOLDER_REASON_DESCRIPTION)
            {
                return true;
            }
        } else {
            if requires(schema, b"_") {
                return true;
            }
            // Without `required` (dropped by branch flattening), a boolean `_` marks the
            // injection, but only for nested objects.
            if !top_level
                && placeholder_schemas
                    .iter()
                    .any(|p| &*p.get("type").bytes() == b"boolean")
            {
                return true;
            }
        }
    }
    // Union branches: the original declares the field nowhere, so a required
    // occurrence in a sent branch is the injected one.
    for schema in translated {
        for keyword in ["anyOf", "oneOf"] {
            for branch in schema.get(keyword).array() {
                if analyze(&branch, &branch).properties.contains_key(placeholder) && requires(&branch, placeholder) {
                    return true;
                }
            }
        }
    }
    // The Antigravity executor re-cleans wrapped tool schemas after translation and can
    // inject placeholders the translated request does not show yet; simulated only for
    // closed objects, where the key cannot be legitimate user data.
    if top_level && forbids {
        for schema in translated {
            let mut wrapped = b"{}".to_vec();
            if !gj::set_raw(&mut wrapped, "schema", &schema.raw) {
                continue;
            }
            let recleaned_doc = crate::gemini_schema::for_antigravity(&wrapped, &mut Default::default());
            let recleaned = gj::get(&recleaned_doc, "schema");
            if !recleaned.exists() {
                continue;
            }
            if analyze(&recleaned, &recleaned).properties.contains_key(placeholder) && requires(&recleaned, placeholder)
            {
                return true;
            }
        }
    }
    false
}

/// cleanClaudeToolArgumentsByTranslatedSchema.
pub(super) fn clean_by_translated(
    json: Vec<u8>,
    translated: &[Res<'_>],
    originals: &[Res<'_>],
    root: &Res<'_>,
    path: &[u8],
    top_level: bool,
) -> Vec<u8> {
    if !at(&json, path).is_object() || translated.is_empty() || originals.is_empty() {
        return json;
    }
    if originals.iter().any(|original| !original.is_object()) {
        return json;
    }
    let original_info = merged_info(originals, root);
    if original_info.unsafe_complex {
        return json;
    }
    if original_info.complex
        && !originals
            .iter()
            .any(|o| o.get("anyOf").is_array() || o.get("oneOf").is_array())
    {
        // Only multi-branch unions fall through, relying on the translated schema.
        return json;
    }
    let mut cleaned = json;
    if original_info.has_properties {
        for key in sorted_keys(&original_info) {
            let child_path = join_path(path, &escape_key(key));
            let child = gj::get(&cleaned, &child_path);
            if !child.exists() {
                continue;
            }
            let mut translated_children = vec![];
            for schema in translated {
                if let Some(children) = analyze(schema, schema).properties.get(key) {
                    children
                        .iter()
                        .for_each(|c| push_unique(&mut translated_children, c.clone()));
                }
            }
            if translated_children.is_empty() {
                continue;
            }
            let current = at(&cleaned, path);
            if parent_branch_accepts_child(&original_info, key, &current)
                || originals_may_permit_child(originals, root, key, &current)
            {
                // Another branch or candidate may accept this key without an explicit
                // schema, so the explicit candidates do not constrain it.
                continue;
            }
            let original_children = &original_info.properties[key];
            let (is_object, is_array) = (child.is_object(), child.is_array());
            if is_object && !original_children.is_empty() {
                cleaned = clean_by_translated(
                    cleaned,
                    &translated_children,
                    original_children,
                    root,
                    &child_path,
                    false,
                );
            } else if is_array && !original_children.is_empty() {
                cleaned = clean_translated_array(cleaned, &translated_children, original_children, root, &child_path);
            }
        }
    }
    if !at(&cleaned, path).is_object() {
        return cleaned;
    }
    for placeholder in [&b"reason"[..], b"_"] {
        let current = at(&cleaned, path);
        if original_info.properties.contains_key(placeholder)
            || original_info.required.contains(placeholder)
            || any_branch_allows_dynamic(&original_info)
            || originals_allow_dynamic(originals, root)
            || originals_accept_implicitly(originals, root, &current)
            || parent_branch_accepts_child(&original_info, placeholder, &current)
            || originals
                .iter()
                .any(|o| declares_property_deep(o, root, placeholder, 0, &mut HashSet::new()))
            || !has_key(&current, placeholder)
        {
            continue;
        }
        if placeholder_injected(placeholder, translated, top_level, original_info.forbids_dynamic) {
            gj::delete(&mut cleaned, &join_path(path, placeholder));
        }
    }
    // A parameterless declaration (no candidate allowing dynamic or free-form data):
    // any remaining keys can only be injected placeholders.
    let current = at(&cleaned, path);
    if !original_info.complex
        && all_declare_object(originals, root)
        && !any_branch_allows_dynamic(&original_info)
        && !originals_allow_dynamic(originals, root)
        && !originals_accept_implicitly(originals, root, &current)
        && original_info.declares_object
        && is_empty_schema(&original_info)
    {
        return normalize_empty(cleaned, path, top_level);
    }
    finish(cleaned, path)
}

/// cleanClaudeTranslatedArray.
fn clean_translated_array(
    json: Vec<u8>,
    translated: &[Res<'_>],
    originals: &[Res<'_>],
    root: &Res<'_>,
    path: &[u8],
) -> Vec<u8> {
    if originals.iter().any(|schema| analyze(schema, root).unsafe_complex) {
        return json;
    }
    let mut translated_items = vec![];
    let mut original_items = vec![];
    let mut deterministic = true;
    for schema in translated {
        let (items, ok) = resolve_items(schema, schema);
        deterministic &= ok;
        items.into_iter().for_each(|i| push_unique(&mut translated_items, i));
    }
    for schema in originals {
        let (items, ok) = resolve_items(schema, root);
        deterministic &= ok;
        if ok && items.is_empty() {
            push_unique(&mut original_items, schema.clone());
            continue;
        }
        items.into_iter().for_each(|i| push_unique(&mut original_items, i));
    }
    if !deterministic || translated_items.is_empty() || original_items.is_empty() {
        return json;
    }
    let count = gj::get(&json, path).array().len();
    let mut cleaned = json;
    for index in 0..count {
        let element_path = join_path(path, index.to_string().as_bytes());
        let element = gj::get(&cleaned, &element_path);
        if element.is_object() {
            cleaned = clean_by_translated(cleaned, &translated_items, &original_items, root, &element_path, false);
        } else if element.is_array() {
            cleaned = clean_translated_array(cleaned, &translated_items, &original_items, root, &element_path);
        }
    }
    cleaned
}
