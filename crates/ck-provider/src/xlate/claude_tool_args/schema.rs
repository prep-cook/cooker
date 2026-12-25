//! Analysis of tool parameter schemas.

use super::*;

/// claudeObjectSchemaInfo.
#[derive(Default, Clone)]
pub(super) struct Info<'a> {
    pub(super) properties: HashMap<Vec<u8>, Vec<Res<'a>>>,
    pub(super) required: HashSet<Vec<u8>>,
    pub(super) has_properties: bool,
    pub(super) allows_dynamic: bool,
    pub(super) forbids_dynamic: bool,
    pub(super) has_pattern_properties: bool,
    pub(super) complex: bool,
    pub(super) unsafe_complex: bool,
    pub(super) declares_object: bool,
    pub(super) branch_infos: Vec<Info<'a>>,
}

pub(super) fn has_key(object: &Res<'_>, key: &[u8]) -> bool {
    object.map().iter().any(|(k, _)| k == key)
}

pub(super) fn has_pattern_properties(schema: &Res<'_>) -> bool {
    let patterns = schema.get("patternProperties");
    patterns.is_object() && !patterns.map().is_empty()
}

/// claudeSchemaAllowsDynamic: pattern properties, or `additionalProperties` other
/// than `false`.
pub(super) fn allows_dynamic(schema: &Res<'_>) -> bool {
    let additional = schema.get("additionalProperties");
    has_pattern_properties(schema) || (additional.exists() && additional.kind != Kind::False)
}

pub(super) fn forbids_dynamic(schema: &Res<'_>) -> bool {
    let additional = schema.get("additionalProperties");
    additional.exists() && additional.kind == Kind::False
}

/// claudeResolveLocalRef: a `#/...` JSON pointer within `root`.
pub(super) fn resolve_local_ref<'a>(root: &Res<'a>, reference: &[u8]) -> Option<Res<'a>> {
    let pointer = reference.strip_prefix(b"#/")?;
    let mut current = root.clone();
    for segment in pointer.split(|&c| c == b'/') {
        let segment = String::from_utf8_lossy(segment).replace("~1", "/").replace("~0", "~");
        let next = current
            .map()
            .into_iter()
            .find(|(k, _)| k == segment.as_bytes())
            .map(|(_, v)| v);
        current = match next {
            Some(next) => next,
            None if current.is_array() => {
                let items = current.array();
                let index: usize = segment.parse().ok()?;
                items.get(index)?.clone()
            }
            None => return None,
        };
    }
    Some(current)
}

pub(super) fn declares_object(schema: &Res<'_>) -> bool {
    let kind = schema.get("type");
    &*kind.bytes() == b"object" || (kind.is_array() && kind.array().iter().any(|t| &*t.bytes() == b"object"))
}

/// claudeUnionBranches: the non-null `anyOf`/`oneOf` branches, deduplicated; `None`
/// when a union keyword is not an array.
pub(super) fn union_branches<'a>(schema: &Res<'a>) -> Option<Vec<Res<'a>>> {
    let mut branches = vec![];
    let mut seen = HashSet::new();
    for keyword in ["anyOf", "oneOf"] {
        let union = schema.get(keyword);
        if !union.exists() {
            continue;
        }
        if !union.is_array() {
            return None;
        }
        for branch in union.array() {
            let kind = branch.get("type");
            if &*kind.bytes() == b"null" {
                continue;
            }
            if kind.is_array() {
                let kinds = kind.array();
                if kinds.len() == 1 && &*kinds[0].bytes() == b"null" {
                    continue;
                }
            }
            if seen.insert(branch.raw.to_vec()) {
                branches.push(branch);
            }
        }
    }
    Some(branches)
}

/// claudeAnalyzedSchemaKeywords.
const ANALYZED_KEYWORDS: &[&str] = &[
    "type",
    "description",
    "title",
    "properties",
    "required",
    "items",
    "additionalProperties",
    "patternProperties",
    "anyOf",
    "oneOf",
    "allOf",
    "$ref",
    "$defs",
    "definitions",
    "nullable",
    "minLength",
    "maxLength",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "pattern",
    "format",
    "default",
    "examples",
    "minItems",
    "maxItems",
    "maxProperties",
    "$schema",
    "$id",
    "id",
    "$comment",
    "deprecated",
    "readOnly",
    "writeOnly",
    "example",
    "contentEncoding",
    "contentMediaType",
];

fn has_unanalyzed_keyword(schema: &Res<'_>) -> bool {
    schema
        .map()
        .iter()
        .any(|(key, _)| !key.starts_with(b"x-") && !ANALYZED_KEYWORDS.iter().any(|k| k.as_bytes() == key))
}

pub(super) fn push_unique<'a>(schemas: &mut Vec<Res<'a>>, value: Res<'a>) {
    if !schemas.iter().any(|s| s.raw == value.raw) {
        schemas.push(value);
    }
}

/// mergeClaudeObjectSchemaInfo.
pub(super) fn merge<'a>(dst: &mut Info<'a>, src: Info<'a>) {
    if src.has_properties {
        dst.has_properties = true;
        for (key, values) in src.properties {
            let entry = dst.properties.entry(key).or_default();
            for value in values {
                push_unique(entry, value);
            }
        }
    }
    dst.required.extend(src.required);
    dst.branch_infos.extend(src.branch_infos);
    dst.allows_dynamic |= src.allows_dynamic;
    dst.forbids_dynamic |= src.forbids_dynamic;
    dst.has_pattern_properties |= src.has_pattern_properties;
    dst.complex |= src.complex;
    dst.unsafe_complex |= src.unsafe_complex;
    dst.declares_object |= src.declares_object;
}

fn collect_properties<'a>(info: &mut Info<'a>, props: &Res<'a>) {
    info.has_properties = true;
    info.declares_object = true;
    for (key, value) in props.map() {
        push_unique(info.properties.entry(key).or_default(), value);
    }
}

fn collect_required(info: &mut Info<'_>, schema: &Res<'_>) {
    for name in schema.get("required").array() {
        info.required.insert(name.bytes().into_owned());
    }
}

/// analyzeClaudeObjectSchema.
pub(super) fn analyze<'a>(schema: &Res<'a>, root: &Res<'a>) -> Info<'a> {
    analyze_depth(schema, root, 0, &mut HashSet::new())
}

/// Resolves `$ref` against `root` and merges the target's analysis; `false` when the
/// reference cycles or does not resolve.
fn merge_ref<'a>(
    info: &mut Info<'a>,
    reference: &Res<'a>,
    root: &Res<'a>,
    depth: usize,
    visited: &mut HashSet<Vec<u8>>,
) -> bool {
    let value = reference.bytes().into_owned();
    if visited.contains(&value) {
        return false;
    }
    let Some(target) = resolve_local_ref(root, &value) else {
        return false;
    };
    visited.insert(value.clone());
    let resolved = analyze_depth(&target, root, depth + 1, visited);
    visited.remove(&value);
    merge(info, resolved);
    true
}

/// analyzeClaudeObjectSchemaDepth.
fn analyze_depth<'a>(schema: &Res<'a>, root: &Res<'a>, depth: usize, visited: &mut HashSet<Vec<u8>>) -> Info<'a> {
    let mut info = Info::default();
    if depth > 16 || !schema.exists() || !schema.is_object() {
        info.complex = true;
        return info;
    }
    info.declares_object = declares_object(schema);
    if has_unanalyzed_keyword(schema) {
        // Keywords outside the analyzed set (enum, const, conditionals, ...) may constrain
        // legal values in ways this analysis does not model: never clean such a schema.
        info.complex = true;
        info.unsafe_complex = true;
        return info;
    }
    if schema.get("anyOf").exists() || schema.get("oneOf").exists() {
        let branches = match union_branches(schema) {
            Some(branches) if !branches.is_empty() => branches,
            _ => {
                info.complex = true;
                return info;
            }
        };
        if branches.len() > 1 {
            // Multi-branch unions stay complex, but every branch's declared properties
            // are collected; the branch infos are kept apart because branches are
            // alternatives, not simultaneous constraints.
            for branch in &branches {
                let branch_info = analyze_depth(branch, root, depth + 1, visited);
                info.branch_infos.push(branch_info.clone());
                merge(&mut info, branch_info);
            }
            info.allows_dynamic |= allows_dynamic(schema);
            info.forbids_dynamic |= forbids_dynamic(schema);
            info.has_pattern_properties |= has_pattern_properties(schema);
            collect_required(&mut info, schema);
            let props = schema.get("properties");
            if props.is_object() {
                collect_properties(&mut info, &props);
            }
            let reference = schema.get("$ref");
            if reference.exists() {
                merge_ref(&mut info, &reference, root, depth, visited);
            }
            let all_of = schema.get("allOf");
            if all_of.is_array() {
                for branch in all_of.array() {
                    let branch_info = analyze_depth(&branch, root, depth + 1, visited);
                    merge(&mut info, branch_info);
                }
            }
            info.complex = true;
            return info;
        }
        let branch_info = analyze_depth(&branches[0], root, depth + 1, visited);
        merge(&mut info, branch_info);
    }
    let reference = schema.get("$ref");
    if reference.exists() && !merge_ref(&mut info, &reference, root, depth, visited) {
        info.complex = true;
        return info;
    }
    let all_of = schema.get("allOf");
    if all_of.is_array() {
        for branch in all_of.array() {
            let branch_info = analyze_depth(&branch, root, depth + 1, visited);
            merge(&mut info, branch_info);
        }
    } else if all_of.exists() {
        info.complex = true;
    }
    info.allows_dynamic |= allows_dynamic(schema);
    info.forbids_dynamic |= forbids_dynamic(schema);
    info.has_pattern_properties |= has_pattern_properties(schema);
    let props = schema.get("properties");
    if props.exists() {
        if props.is_object() {
            collect_properties(&mut info, &props);
        } else {
            info.complex = true;
        }
    }
    collect_required(&mut info, schema);
    info
}
