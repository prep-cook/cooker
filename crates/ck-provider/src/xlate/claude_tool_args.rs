//! Claude tool names and arguments on the way back to a Claude client
//! (internal/util/translator.go, 202b8b8c): exact declared names win over canonical
//! restoration, and the `reason` / `_` placeholders a Gemini-family schema cleaner
//! injected for empty object schemas are removed from the returned arguments, judged
//! against the client's original schema and, when present, the schema actually sent.
//!
//! Schemas the analysis does not model (unknown keywords, multi-branch unions it
//! cannot resolve, unresolvable `$ref`) leave the arguments untouched.

use std::collections::{HashMap, HashSet};

use crate::json::{self as gj, Kind, Res};

use crate::xlate::common::{self, canonical_tool_name, trim_space};

mod schema;
mod translated;

use schema::*;
use translated::*;

/// util.placeholderReasonDescription.
const PLACEHOLDER_REASON_DESCRIPTION: &[u8] = b"Brief explanation of why you are calling this tool";

/// A tool's declared name: `name`, else `function.name`, trimmed.
fn declared_name(tool: &Res<'_>) -> Vec<u8> {
    let name = trim_space(&tool.get("name").bytes()).to_vec();
    if name.is_empty() {
        trim_space(&tool.get("function.name").bytes()).to_vec()
    } else {
        name
    }
}

/// util.MapClaudeToolName: an exact declared name is kept, and a name several distinct
/// declarations share canonically stays as the upstream returned it; otherwise
/// canonical restoration ([`common::map_tool_name`]).
pub fn map_claude_tool_name(map: Option<&HashMap<Vec<u8>, Vec<u8>>>, original: &[u8], name: &[u8]) -> Vec<u8> {
    if name.is_empty() {
        return vec![];
    }
    if !original.is_empty() && gj::valid(original) {
        let tools = gj::get(original, "tools");
        if tools.is_array() {
            let canonical = canonical_tool_name(name);
            let mut canonical_names = HashSet::new();
            for tool in tools.array() {
                let declared = declared_name(&tool);
                if declared == name {
                    return name.to_vec();
                }
                if !declared.is_empty() && canonical_tool_name(&declared) == canonical {
                    canonical_names.insert(declared);
                }
            }
            if canonical_names.len() > 1 {
                return name.to_vec();
            }
        }
    }
    common::map_tool_name(map, name)
}

/// findClaudeToolSchema: the input schema of the original tool named `name` (exactly,
/// else its only canonical match), when unambiguous. `Some(None)` means the tool
/// declares no schema.
fn find_tool_schema<'a>(original: &'a [u8], name: &[u8]) -> Option<Option<Res<'a>>> {
    if name.is_empty() || original.is_empty() || !gj::valid(original) {
        return None;
    }
    let tools = gj::parse(original).get("tools");
    if !tools.is_array() {
        return None;
    }
    let canonical = canonical_tool_name(name);
    let mut exact: Vec<Res<'a>> = vec![];
    let mut canonical_matches: Vec<(Vec<u8>, Vec<Res<'a>>)> = vec![];
    for tool in tools.array() {
        let declared = declared_name(&tool);
        if declared.is_empty() {
            continue;
        }
        let mut schema = tool.get("input_schema");
        if !schema.exists() {
            schema = tool.get("parameters");
        }
        if !schema.exists() {
            schema = tool.get("function.parameters");
        }
        if declared == name {
            exact.push(schema.clone());
        }
        if canonical_tool_name(&declared) == canonical {
            match canonical_matches.iter_mut().find(|(n, _)| *n == declared) {
                Some((_, list)) => list.push(schema),
                None => canonical_matches.push((declared, vec![schema])),
            }
        }
    }
    let identical = |list: &[Res<'a>]| list.iter().all(|s| s.raw == list[0].raw);
    let found = |schema: &Res<'a>| Some(schema.exists().then(|| schema.clone()));
    if !exact.is_empty() {
        return if identical(&exact) { found(&exact[0]) } else { None };
    }
    match canonical_matches.as_slice() {
        [(_, list)] if identical(list) => found(&list[0]),
        _ => None,
    }
}

/// util.ClaudeToolIsParameterless: the original tool declared an empty or missing
/// object schema, so the arguments Claude receives must be `{}`.
pub fn claude_tool_is_parameterless(name: &[u8], original: &[u8]) -> bool {
    let Some(schema) = find_tool_schema(original, name) else {
        return false;
    };
    let Some(schema) = schema else {
        return true;
    };
    let info = analyze(&schema, &schema);
    if info.complex || any_branch_allows_dynamic(&info) || !info.declares_object {
        return false;
    }
    info.required.is_empty() && (!info.has_properties || info.properties.is_empty())
}

/// resolveClaudeArrayItemsSchema: the item schemas of an array schema, and whether
/// they could be resolved deterministically.
fn array_items<'a>(
    schema: &Res<'a>,
    root: &Res<'a>,
    depth: usize,
    visited: &mut HashSet<Vec<u8>>,
) -> Option<(Vec<Res<'a>>, bool)> {
    if depth > 16 || !schema.exists() || !schema.is_object() {
        return None;
    }
    let mut items = vec![];
    let mut deterministic = true;
    let reference = schema.get("$ref");
    if reference.exists() {
        let value = reference.bytes().into_owned();
        if visited.contains(&value) {
            return None;
        }
        let target = resolve_local_ref(root, &value)?;
        visited.insert(value.clone());
        let resolved = array_items(&target, root, depth + 1, visited);
        visited.remove(&value);
        match resolved {
            Some((found, true)) => found.into_iter().for_each(|i| push_unique(&mut items, i)),
            _ => deterministic = false,
        }
    }
    if schema.get("anyOf").exists() || schema.get("oneOf").exists() {
        match union_branches(schema) {
            Some(branches) if branches.len() == 1 => match array_items(&branches[0], root, depth + 1, visited) {
                Some((found, true)) => found.into_iter().for_each(|i| push_unique(&mut items, i)),
                _ => deterministic = false,
            },
            _ => deterministic = false,
        }
    }
    let all_of = schema.get("allOf");
    if all_of.is_array() {
        for branch in all_of.array() {
            match array_items(&branch, root, depth + 1, visited) {
                Some((found, true)) => found.into_iter().for_each(|i| push_unique(&mut items, i)),
                _ => deterministic = false,
            }
        }
    } else if all_of.exists() {
        deterministic = false;
    }
    let direct = schema.get("items");
    if direct.exists() {
        push_unique(&mut items, direct);
    }
    Some((items, deterministic))
}

/// Go's `([]gjson.Result, bool)` from resolveClaudeArrayItemsSchema.
fn resolve_items<'a>(schema: &Res<'a>, root: &Res<'a>) -> (Vec<Res<'a>>, bool) {
    array_items(schema, root, 0, &mut HashSet::new()).unwrap_or((vec![], false))
}

/// joinPath.
fn join_path(base: &[u8], suffix: &[u8]) -> Vec<u8> {
    if base.is_empty() {
        suffix.to_vec()
    } else {
        [base, b".", suffix].concat()
    }
}

/// escapeGJSONPathKey.
fn escape_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len());
    for &c in key {
        if matches!(c, b'.' | b'*' | b'?') {
            out.push(b'\\');
        }
        out.push(c);
    }
    out
}

/// The value at `path`, or the whole document for the empty path.
fn at<'j>(json: &'j [u8], path: &[u8]) -> Res<'j> {
    if path.is_empty() {
        gj::parse(json)
    } else {
        gj::get(json, path)
    }
}

fn set_raw(json: &mut Vec<u8>, path: &[u8], raw: &[u8]) {
    gj::set_raw(json, path, raw);
}

fn sorted_keys<'a, 'b>(info: &'b Info<'a>) -> Vec<&'b Vec<u8>> {
    let mut keys: Vec<_> = info.properties.keys().collect();
    keys.sort();
    keys
}

/// claudeInfoAnyBranchAllowsDynamic.
fn any_branch_allows_dynamic(info: &Info<'_>) -> bool {
    info.has_pattern_properties
        || info.branch_infos.iter().any(any_branch_allows_dynamic)
        || (info.allows_dynamic && !info.forbids_dynamic)
}

fn carries_required(info: &Info<'_>, current: &Res<'_>) -> bool {
    info.required.iter().all(|name| has_key(current, name))
}

/// claudeBranchMayAccept.
fn branch_may_accept(info: &Info<'_>, key: &[u8], current: &Res<'_>) -> bool {
    if info.has_pattern_properties {
        return true;
    }
    // An open branch accepts the key by default, but only counts when the current
    // object carries every property the branch requires.
    if !info.forbids_dynamic && carries_required(info, current) {
        return true;
    }
    if info.allows_dynamic && !info.forbids_dynamic {
        return true;
    }
    info.branch_infos
        .iter()
        .any(|branch| !branch.properties.contains_key(key) && branch_may_accept(branch, key, current))
}

/// claudeParentBranchAcceptsChild.
fn parent_branch_accepts_child(info: &Info<'_>, key: &[u8], current: &Res<'_>) -> bool {
    info.branch_infos
        .iter()
        .any(|branch| !branch.properties.contains_key(key) && branch_may_accept(branch, key, current))
}

/// claudeCandidateMayPermitChild.
fn candidate_may_permit_child(info: &Info<'_>, key: &[u8], current: &Res<'_>) -> bool {
    if info.properties.contains_key(key) {
        return false;
    }
    if info.has_pattern_properties {
        return true;
    }
    !info.forbids_dynamic && carries_required(info, current)
}

/// claudeOriginalsMayPermitChild.
fn originals_may_permit_child(originals: &[Res<'_>], root: &Res<'_>, key: &[u8], current: &Res<'_>) -> bool {
    originals.len() > 1
        && originals.iter().any(|original| {
            let info = analyze(original, root);
            !info.complex && candidate_may_permit_child(&info, key, current)
        })
}

/// claudeOriginalsAnyCandidateAcceptsImplicitly.
fn originals_accept_implicitly(originals: &[Res<'_>], root: &Res<'_>, current: &Res<'_>) -> bool {
    originals.len() > 1
        && originals.iter().any(|original| {
            let info = analyze(original, root);
            !info.complex && !info.forbids_dynamic && carries_required(&info, current)
        })
}

/// claudeOriginalsAnyBranchAllowsDynamic.
fn originals_allow_dynamic(originals: &[Res<'_>], root: &Res<'_>) -> bool {
    originals
        .iter()
        .any(|original| any_branch_allows_dynamic(&analyze(original, root)))
}

fn merged_info<'a>(schemas: &[Res<'a>], root: &Res<'a>) -> Info<'a> {
    let mut merged = Info::default();
    for schema in schemas {
        merge(&mut merged, analyze(schema, root));
    }
    merged
}

fn all_declare_object(schemas: &[Res<'_>], root: &Res<'_>) -> bool {
    schemas.iter().all(|schema| analyze(schema, root).declares_object)
}

fn is_empty_schema(info: &Info<'_>) -> bool {
    info.required.is_empty() && (!info.has_properties || info.properties.is_empty())
}

/// Replaces the object at `path` with `{}` (the whole document at the top level).
fn normalize_empty(json: Vec<u8>, path: &[u8], top_level: bool) -> Vec<u8> {
    if top_level {
        return b"{}".to_vec();
    }
    let mut json = json;
    set_raw(&mut json, path, b"{}");
    json
}

/// The top-level object left empty becomes the canonical `{}`.
fn finish(json: Vec<u8>, path: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        let parsed = gj::parse(&json);
        if parsed.is_object() && parsed.map().is_empty() {
            return b"{}".to_vec();
        }
    }
    json
}

/// cleanClaudeToolArray.
fn clean_array(json: Vec<u8>, schemas: &[Res<'_>], root: &Res<'_>, path: &[u8]) -> Vec<u8> {
    if schemas.iter().any(|schema| analyze(schema, root).unsafe_complex) {
        return json;
    }
    let mut item_schemas = vec![];
    let mut deterministic = true;
    for schema in schemas {
        let (items, ok) = resolve_items(schema, root);
        if !ok {
            deterministic = false;
            continue;
        }
        if items.is_empty() {
            // A candidate without items accepts arbitrary elements; keep it so element
            // cleaning sees the free alternative.
            push_unique(&mut item_schemas, schema.clone());
            continue;
        }
        items.into_iter().for_each(|i| push_unique(&mut item_schemas, i));
    }
    if !deterministic || item_schemas.is_empty() {
        return json;
    }
    let count = gj::get(&json, path).array().len();
    let mut cleaned = json;
    for index in 0..count {
        let element_path = join_path(path, index.to_string().as_bytes());
        let element = gj::get(&cleaned, &element_path);
        if element.is_object() {
            cleaned = clean_object(cleaned, &item_schemas, root, &element_path, false);
        } else if element.is_array() {
            cleaned = clean_array(cleaned, &item_schemas, root, &element_path);
        }
    }
    cleaned
}

/// cleanClaudeToolObject: placeholder removal judged from the original schemas only.
fn clean_object(json: Vec<u8>, schemas: &[Res<'_>], root: &Res<'_>, path: &[u8], top_level: bool) -> Vec<u8> {
    let args = at(&json, path);
    if !args.is_object() || schemas.is_empty() {
        return json;
    }
    let merged = merged_info(schemas, root);
    if merged.complex || !merged.declares_object {
        return json;
    }
    if is_empty_schema(&merged)
        && all_declare_object(schemas, root)
        && !any_branch_allows_dynamic(&merged)
        && !originals_allow_dynamic(schemas, root)
        && !originals_accept_implicitly(schemas, root, &args)
    {
        if args.map().is_empty() {
            return json;
        }
        return normalize_empty(json, path, top_level);
    }
    let mut cleaned = json;
    for key in sorted_keys(&merged) {
        let child_path = join_path(path, &escape_key(key));
        let child = gj::get(&cleaned, &child_path);
        if !child.exists() {
            continue;
        }
        let current = at(&cleaned, path);
        if parent_branch_accepts_child(&merged, key, &current)
            || originals_may_permit_child(schemas, root, key, &current)
        {
            continue;
        }
        let (is_object, is_array) = (child.is_object(), child.is_array());
        let property_schemas = &merged.properties[key];
        if is_object {
            cleaned = clean_object(cleaned, property_schemas, root, &child_path, false);
        } else if is_array {
            cleaned = clean_array(cleaned, property_schemas, root, &child_path);
        }
    }
    if any_branch_allows_dynamic(&merged) {
        return cleaned;
    }
    if !at(&cleaned, path).is_object() {
        return cleaned;
    }
    for placeholder in [&b"reason"[..], b"_"] {
        let current = at(&cleaned, path);
        if merged.properties.contains_key(placeholder)
            || merged.required.contains(placeholder)
            || originals_allow_dynamic(schemas, root)
            || parent_branch_accepts_child(&merged, placeholder, &current)
            || originals_accept_implicitly(schemas, root, &current)
            || !has_key(&current, placeholder)
        {
            continue;
        }
        let placeholder_path = join_path(path, placeholder);
        gj::delete(&mut cleaned, &placeholder_path);
    }
    finish(cleaned, path)
}

/// The open streamed tool_use block (CurrentToolName, CurrentToolIsParameterless,
/// CurrentToolInputEmitted in Go's Gemini and Antigravity Claude response params).
#[derive(Default)]
pub(crate) struct OpenTool {
    pub name: Vec<u8>,
    parameterless: bool,
    emitted: bool,
}

impl OpenTool {
    pub fn open(&mut self, name: &[u8], original: &[u8]) {
        self.name = name.to_vec();
        self.parameterless = claude_tool_is_parameterless(name, original);
        self.emitted = false;
    }

    /// The cleaned `partial_json` for streamed arguments: a parameterless tool emits its
    /// input once, and later chunks emit an empty string.
    pub fn input(&mut self, args: &[u8], original: &[u8], translated: &[u8]) -> Vec<u8> {
        let mut partial = clean_claude_tool_arguments_with_translated(args, &self.name, original, translated);
        if self.parameterless {
            if self.emitted {
                partial.clear();
            }
            self.emitted = true;
        } else if !partial.is_empty() {
            self.emitted = true;
        }
        partial
    }
}

/// util.CleanClaudeToolArgumentsWithTranslated: placeholders are removed only where
/// the translated (sent) schema shows they were injected; without a translated schema,
/// [`clean_claude_tool_arguments`]. Parameterless tools always get `{}`.
pub fn clean_claude_tool_arguments_with_translated(
    raw: &[u8],
    name: &[u8],
    original: &[u8],
    translated: &[u8],
) -> Vec<u8> {
    let schemas = find_translated_schemas(translated, name, original);
    if schemas.is_empty() {
        return clean_claude_tool_arguments(raw, name, original);
    }
    let raw = trim_space(raw);
    if raw.is_empty() || raw == b"{}" {
        return b"{}".to_vec();
    }
    if !gj::valid(raw) || !gj::parse(raw).is_object() {
        return raw.to_vec();
    }
    match find_tool_schema(original, name) {
        None => raw.to_vec(),
        Some(None) => b"{}".to_vec(),
        Some(Some(schema)) => clean_by_translated(
            raw.to_vec(),
            &schemas,
            std::slice::from_ref(&schema),
            &schema,
            b"",
            true,
        ),
    }
}

/// util.CleanClaudeToolArguments: placeholders injected for empty object schemas are
/// removed, judged from the original declaration; parameterless tools get `{}`.
pub fn clean_claude_tool_arguments(raw: &[u8], name: &[u8], original: &[u8]) -> Vec<u8> {
    let raw = trim_space(raw);
    if raw.is_empty() || raw == b"{}" {
        return b"{}".to_vec();
    }
    if !gj::valid(raw) {
        return raw.to_vec();
    }
    let schema = match find_tool_schema(original, name) {
        None => return raw.to_vec(),
        Some(None) => return b"{}".to_vec(),
        Some(Some(schema)) => schema,
    };
    if !gj::parse(raw).is_object() {
        return raw.to_vec();
    }
    let info = analyze(&schema, &schema);
    if info.complex || !info.declares_object {
        return raw.to_vec();
    }
    if is_empty_schema(&info) && !any_branch_allows_dynamic(&info) {
        return b"{}".to_vec();
    }
    clean_object(raw.to_vec(), std::slice::from_ref(&schema), &schema, b"", true)
}
