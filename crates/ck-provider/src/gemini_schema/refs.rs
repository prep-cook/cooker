//! Inlining and replacing local references.

use super::*;

// ---------------------------------------------------------------------------------------
// Phase 1: references, enums and hints

/// maxInlinedSchemaBytes: shared definitions fan out once per reference, so expansions past
/// this budget degrade to a typed hint like cycles do.
pub(super) const MAX_INLINED_SCHEMA_BYTES: usize = 256 * 1024;

/// maxFallbackDescriptionBytes: the longest target description a degraded reference copies.
const MAX_FALLBACK_DESCRIPTION_BYTES: usize = 512;

/// The longest `type` or `nullable` name a degraded reference copies. Every reference
/// pays for the copy and the budget is not charged for it.
pub(super) const MAX_FALLBACK_TYPE_BYTES: usize = 32;

type Active = std::collections::HashSet<String>;

/// The inlining budget of one call, and each reference's target size. Targets never
/// change within a call, so a reference used many times is sized once (Go sizes it on
/// every use, which is 14 s for 8,000 references to one 300 KB definition).
struct Budget {
    left: usize,
    /// How deep the value being resolved sits in the expansion.
    depth: usize,
    sizes: HashMap<String, usize>,
}

impl Budget {
    pub(super) fn new() -> Self {
        Self {
            left: MAX_INLINED_SCHEMA_BYTES,
            depth: 0,
            sizes: HashMap::new(),
        }
    }

    /// targetExpansionSize of `reference`'s `target`, memoized.
    fn target_size(&mut self, reference: &str, target: &GoValue, for_clean: bool) -> usize {
        if let Some(size) = self.sizes.get(reference) {
            return *size;
        }
        let size = target_expansion_size(target, for_clean);
        self.sizes.insert(reference.to_owned(), size);
        size
    }
}

fn is_name_map_keyword(key: &str) -> bool {
    matches!(
        key,
        "properties" | "patternProperties" | "dependentSchemas" | "dependencies" | "$defs" | "definitions"
    )
}

fn is_definitions(key: &str) -> bool {
    key == "$defs" || key == "definitions"
}

/// inlineLocalRefs: every reference gets its own copy while the budget lasts, sibling
/// keywords override the target, and cycles end as a typed hint.
pub(super) fn inline_refs(json: Vec<u8>) -> Vec<u8> {
    if !contains_seq(&json, br#""$ref""#) {
        return json;
    }
    let Some(root) = decode_first(&json) else {
        return json;
    };
    let mut budget = Budget::new();
    resolve_schema_root(&root, &mut budget, false).marshal()
}

/// inlineLocalRefsForClean: inside the single-key `{"schema": ...}` carrier, references
/// resolve against the inner schema.
pub(super) fn inline_refs_for_clean(json: Vec<u8>) -> Vec<u8> {
    if !contains_seq(&json, br#""$ref""#) {
        return json;
    }
    let Some(root) = decode_first(&json) else {
        return json;
    };
    let mut budget = Budget::new();
    if let GoValue::Object(map) = &root
        && map.len() == 1
        && let Some(inner @ GoValue::Object(_)) = map.get("schema")
    {
        let resolved = resolve_schema_root(inner, &mut budget, true);
        let mut out = Map::new();
        out.insert("schema".into(), resolved);
        return GoValue::Object(out).marshal();
    }
    resolve_schema_root(&root, &mut budget, true).marshal()
}

/// resolveSchemaRoot: the schema body resolves before the definition containers, which
/// cleaning drops altogether, so the budget is spent on what is kept.
fn resolve_schema_root(root: &GoValue, budget: &mut Budget, for_clean: bool) -> GoValue {
    let GoValue::Object(root_map) = root else {
        return resolve_local_refs(root, root, &mut Active::new(), budget, for_clean);
    };
    let mut out = Map::new();
    for (key, item) in root_map {
        match key.as_str() {
            "$defs" | "definitions" => {
                if !for_clean {
                    out.insert(key.clone(), GoValue::Null); // resolved after the body
                }
            }
            "$ref" => {
                out.insert(key.clone(), item.clone());
            }
            _ => {
                let resolved = resolve_schema_entry(root, key, item, &mut Active::new(), budget, for_clean);
                out.insert(key.clone(), resolved);
            }
        }
    }
    if let Some(GoValue::String(reference)) = root_map.get("$ref")
        && reference.starts_with("#/")
        && let Some(target) = resolve_pointer(root, reference)
    {
        let size = budget.target_size(reference, target, for_clean);
        if size <= budget.left {
            budget.left -= size;
            let mut active = Active::from([reference.clone()]);
            match resolve_local_refs(root, target, &mut active, budget, for_clean).into_object() {
                Ok(mut merged) => {
                    for (key, value) in std::mem::take(&mut out) {
                        if key != "$ref" {
                            merged.insert(key, value);
                        }
                    }
                    out = merged;
                }
                Err(_) => {
                    out = resolve_ref_fallback(root, &out, target, reference, &mut Active::new(), budget, for_clean)
                }
            }
        } else {
            out = resolve_ref_fallback(root, &out, target, reference, &mut Active::new(), budget, for_clean);
        }
        out.remove("$ref");
    }
    if !for_clean {
        for key in ["$defs", "definitions"] {
            if let Some(item) = root_map.get(key) {
                let resolved = resolve_schema_entry(root, key, item, &mut Active::new(), budget, false);
                out.insert(key.into(), resolved);
            }
        }
    }
    GoValue::Object(out)
}

/// targetExpansionSize: when cleaning, definitions inside the target are deleted later, so
/// they cost nothing.
fn target_expansion_size(value: &GoValue, for_clean: bool) -> usize {
    if for_clean {
        clean_expansion_size(value, false)
    } else {
        json_value_size(value)
    }
}

fn clean_expansion_size(value: &GoValue, in_name_map: bool) -> usize {
    const CAP: usize = MAX_INLINED_SCHEMA_BYTES + 1;
    match value {
        GoValue::Array(items) => {
            let mut size = 2;
            for item in items {
                size += clean_expansion_size(item, false) + 1;
                if size > CAP {
                    return CAP;
                }
            }
            size
        }
        GoValue::Object(map) => {
            let mut size = 2;
            for (key, item) in map {
                if !in_name_map && is_definitions(key) {
                    continue;
                }
                let child = if !in_name_map && is_literal_value_keyword(key.as_bytes()) {
                    json_value_size(item)
                } else {
                    clean_expansion_size(item, !in_name_map && is_name_map_keyword(key))
                };
                size += json_string_encoded_size(key) + 1 + child + 1;
                if size > CAP {
                    return CAP;
                }
            }
            size
        }
        scalar => json_value_size(scalar),
    }
}

/// jsonValueSize: the bytes encoding/json writes for a decoded value.
fn json_value_size(value: &GoValue) -> usize {
    match value {
        GoValue::Null => 4,
        GoValue::Bool(_) => 5,
        GoValue::Number(n) => n.len(),
        GoValue::String(s) => json_string_encoded_size(s),
        GoValue::Array(items) => 2 + items.iter().map(|i| json_value_size(i) + 1).sum::<usize>(),
        GoValue::Object(map) => {
            2 + map
                .iter()
                .map(|(k, v)| json_string_encoded_size(k) + 1 + json_value_size(v) + 1)
                .sum::<usize>()
        }
    }
}

/// jsonStringEncodedSize: with encoding/json's HTML escaping.
fn json_string_encoded_size(s: &str) -> usize {
    let b = s.as_bytes();
    let mut size = 2;
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        size += match c {
            b'\n' | b'\r' | b'\t' => 2,
            0..0x20 => 6,
            b'"' | b'\\' => 2,
            b'<' | b'>' | b'&' => 6,
            0xe2 if i + 2 < b.len() && b[i + 1] == 0x80 && matches!(b[i + 2], 0xa8 | 0xa9) => {
                i += 2;
                6
            }
            _ => 1,
        };
        i += 1;
    }
    size
}

fn resolve_local_refs(
    root: &GoValue,
    value: &GoValue,
    active: &mut Active,
    budget: &mut Budget,
    for_clean: bool,
) -> GoValue {
    budget.depth += 1;
    let resolved = resolve_value(root, value, active, budget, for_clean);
    budget.depth -= 1;
    resolved
}

fn resolve_value(
    root: &GoValue,
    value: &GoValue,
    active: &mut Active,
    budget: &mut Budget,
    for_clean: bool,
) -> GoValue {
    match value {
        GoValue::Array(items) => GoValue::Array(
            items
                .iter()
                .map(|i| resolve_local_refs(root, i, active, budget, for_clean))
                .collect(),
        ),
        GoValue::Object(node) => {
            if let Some(GoValue::String(reference)) = node.get("$ref")
                && reference.starts_with("#/")
                && let Some(target) = resolve_pointer(root, reference)
            {
                if active.contains(reference) {
                    return GoValue::Object(resolve_ref_fallback(
                        root, node, target, reference, active, budget, for_clean,
                    ));
                }
                // Each reference charges its stored target; nested references charge their own.
                let size = budget.target_size(reference, target, for_clean);
                if size > budget.left || budget.depth >= MAX_SCHEMA_DEPTH {
                    return GoValue::Object(resolve_ref_fallback(
                        root, node, target, reference, active, budget, for_clean,
                    ));
                }
                budget.left -= size;
                active.insert(reference.clone());
                let resolved = resolve_local_refs(root, target, active, budget, for_clean);
                active.remove(reference);
                if let Ok(target_map) = resolved.into_object() {
                    let mut out = Map::new();
                    for (key, item) in target_map {
                        if !(for_clean && is_definitions(&key)) {
                            out.insert(key, item);
                        }
                    }
                    for (key, item) in node {
                        if key == "$ref" || (for_clean && is_definitions(key)) {
                            continue;
                        }
                        let resolved = resolve_schema_entry(root, key, item, active, budget, for_clean);
                        out.insert(key.clone(), resolved);
                    }
                    return GoValue::Object(out);
                }
            }
            let mut out = Map::new();
            for (key, item) in node {
                if for_clean && is_definitions(key) {
                    continue;
                }
                let resolved = resolve_schema_entry(root, key, item, active, budget, for_clean);
                out.insert(key.clone(), resolved);
            }
            GoValue::Object(out)
        }
        other => other.clone(),
    }
}

/// resolveRefFallback: a reference that cannot expand (cycle, spent budget or depth limit)
/// becomes a typed hint, and its sibling subschemas still resolve.
fn resolve_ref_fallback(
    root: &GoValue,
    node: &Map,
    target: &GoValue,
    reference: &str,
    active: &mut Active,
    budget: &mut Budget,
    for_clean: bool,
) -> Map {
    let mut out = cyclic_ref_fallback(node, target, reference);
    if let GoValue::Object(target_map) = target
        && let Some(GoValue::String(description)) = target_map.get("description")
        && !description.is_empty()
        && description.len() <= MAX_FALLBACK_DESCRIPTION_BYTES
        && !node.contains_key("description")
    {
        let cost = json_string_encoded_size(description);
        if cost > budget.left {
            let hint = [&b"See: "[..], &ref_name(reference.as_bytes())].concat();
            out.insert(
                "description".into(),
                GoValue::String(String::from_utf8_lossy(&hint).into_owned()),
            );
        } else {
            budget.left -= cost;
        }
    }
    for (key, item) in node {
        if key == "$ref" || key == "description" || (for_clean && is_definitions(key)) {
            continue;
        }
        let resolved = resolve_schema_entry(root, key, item, active, budget, for_clean);
        out.insert(key.clone(), resolved);
    }
    out
}

/// resolveSchemaEntry: literal values are copied verbatim; name-map entries are subschemas.
fn resolve_schema_entry(
    root: &GoValue,
    key: &str,
    item: &GoValue,
    active: &mut Active,
    budget: &mut Budget,
    for_clean: bool,
) -> GoValue {
    if is_literal_value_keyword(key.as_bytes()) {
        return item.clone();
    }
    if is_name_map_keyword(key)
        && let GoValue::Object(names) = item
    {
        return GoValue::Object(
            names
                .iter()
                .map(|(name, v)| (name.clone(), resolve_local_refs(root, v, active, budget, for_clean)))
                .collect(),
        );
    }
    resolve_local_refs(root, item, active, budget, for_clean)
}

fn resolve_pointer<'a>(root: &'a GoValue, reference: &str) -> Option<&'a GoValue> {
    let mut current = root;
    for raw in reference["#/".len()..].split('/') {
        let part = String::from_utf8(pointer_unescape(raw.as_bytes())).unwrap_or_default();
        current = match current {
            GoValue::Object(map) => map.get(&part)?,
            GoValue::Array(items) => {
                let index: i64 = part.parse().ok()?;
                items.get(usize::try_from(index).ok()?)?
            }
            _ => return None,
        };
    }
    Some(current)
}

/// A target's `type` or `nullable` that is a name or a short list of names.
fn is_type_sized(value: &GoValue) -> bool {
    let name = |value: &GoValue| match value {
        GoValue::Null | GoValue::Bool(_) => true,
        GoValue::Number(text) | GoValue::String(text) => text.len() <= MAX_FALLBACK_TYPE_BYTES,
        GoValue::Array(_) | GoValue::Object(_) => false,
    };
    match value {
        GoValue::Array(items) => items.len() <= 8 && items.iter().all(name),
        other => name(other),
    }
}

/// The target's type and short description under the reference's own description. The
/// other siblings of the reference are resolved by the caller, so they are not copied.
fn cyclic_ref_fallback(node: &Map, target: &GoValue, reference: &str) -> Map {
    let mut out = Map::new();
    if let GoValue::Object(target) = target {
        for key in ["type", "nullable"] {
            if let Some(v) = target.get(key).filter(|v| is_type_sized(v)) {
                out.insert(key.into(), v.clone());
            }
        }
        if let Some(GoValue::String(d)) = target.get("description")
            && d.len() <= MAX_FALLBACK_DESCRIPTION_BYTES
        {
            out.insert("description".into(), GoValue::String(d.clone()));
        }
    }
    if let Some(own) = node.get("description") {
        out.insert("description".into(), own.clone());
    }
    let hint = [&b"See: "[..], &ref_name(reference.as_bytes())].concat();
    let description = match out.get("description") {
        Some(GoValue::String(d)) if !d.is_empty() => merge_hint(d.as_bytes(), &hint),
        _ => hint,
    };
    out.insert(
        "description".into(),
        GoValue::String(String::from_utf8_lossy(&description).into_owned()),
    );
    out
}

pub(super) fn convert_refs_to_hints(mut json: Vec<u8>, preserve_siblings: bool) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"$ref")) {
        let parent = trim_suffix(&p, b".$ref").to_vec();
        if is_property_definition(&parent) {
            continue; // a property literally named "$ref"
        }
        let name = ref_name(&gj::get(&json, &p).bytes());
        let mut hint = [&b"See: "[..], &name].concat();
        if !preserve_siblings {
            let existing = gj::get(&json, &description_path(&parent)).bytes().into_owned();
            if !existing.is_empty() {
                hint = [&existing[..], b" (", &hint, b")"].concat();
            }
            let mut replacement = br#"{"type":"object","description":""}"#.to_vec();
            gj::set_str(&mut replacement, "description", &hint);
            json = set_raw_at(json, &parent, &replacement);
            continue;
        }
        json = delete(json, &p);
        json = append_hint(json, &parent, &hint);
    }
    json
}
