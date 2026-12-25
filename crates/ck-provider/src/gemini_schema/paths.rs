//! Paths into a schema and small edits at them.

use super::*;

// ---------------------------------------------------------------------------------------
// Path helpers

pub(super) fn escape_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len());
    for &c in key {
        if matches!(c, b'.' | b'*' | b'?') {
            out.push(b'\\');
        }
        out.push(c);
    }
    out
}

pub(super) fn unescape_key(key: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(key.len());
    let mut i = 0;
    while i < key.len() {
        if key[i] == b'\\' && i + 1 < key.len() {
            i += 1;
        }
        out.push(key[i]);
        i += 1;
    }
    out
}

/// splitGJSONPath: segments keep their escapes.
pub(super) fn split_path(path: &[u8]) -> Vec<&[u8]> {
    if path.is_empty() {
        return vec![];
    }
    let mut parts = vec![];
    let mut start = 0;
    let mut i = 0;
    while i < path.len() {
        if path[i] == b'\\' && i + 1 < path.len() {
            i += 2;
            continue;
        }
        if path[i] == b'.' {
            parts.push(&path[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    parts.push(&path[start..]);
    parts
}

pub(super) fn join_path(base: &[u8], suffix: &[u8]) -> Vec<u8> {
    if base.is_empty() {
        return suffix.to_vec();
    }
    [base, b".", suffix].concat()
}

pub(super) fn trim_suffix<'a>(path: &'a [u8], suffix: &[u8]) -> &'a [u8] {
    if path == suffix.strip_prefix(b".").unwrap_or(suffix) {
        return b"";
    }
    path.strip_suffix(suffix).unwrap_or(path)
}

pub(super) fn depth_sorted(mut paths: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    paths.sort_by_key(|p| std::cmp::Reverse(split_path(p).len()));
    paths
}

/// util.WalkSchema: every path (keys escaped) whose last key equals `field`, in document
/// order, without descending into literal values.
pub(super) fn find_paths(json: &[u8], field: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = vec![];
    walk_fields(&gj::parse(json), b"", true, &mut |key, path| {
        if key == field {
            paths.push(path.to_vec());
        }
    });
    paths
}

pub(super) fn find_paths_by_fields(json: &[u8], fields: &[&[u8]]) -> HashMap<Vec<u8>, Vec<Vec<u8>>> {
    let mut paths: HashMap<Vec<u8>, Vec<Vec<u8>>> = HashMap::new();
    walk_fields(&gj::parse(json), b"", true, &mut |key, path| {
        if fields.contains(&key) {
            paths.entry(key.to_vec()).or_default().push(path.to_vec());
        }
    });
    paths
}

/// util.Walk: the escaped gjson paths of every `field` key inside `value`, depth first
/// in document order.
pub fn walk(value: &Res<'_>, field: &[u8]) -> Vec<Vec<u8>> {
    let mut paths = vec![];
    walk_fields(value, b"", false, &mut |key, path| {
        if key == field {
            paths.push(path.to_vec());
        }
    });
    paths
}

/// `schema_aware` (WalkSchema) records a literal keyword but does not descend into its value,
/// except under a name map, where the key is a property name.
fn walk_fields(value: &Res<'_>, path: &[u8], schema_aware: bool, visit: &mut dyn FnMut(&[u8], &[u8])) {
    if value.kind != Kind::Json {
        return;
    }
    value.each(|key, child| {
        let key = key.bytes();
        let child_path = join_path(path, &escape_key(&key));
        visit(&key, &child_path);
        if !(schema_aware && is_literal_value_keyword(&key) && !is_property_definition(path)) {
            walk_fields(&child, &child_path, schema_aware, visit);
        }
        true
    });
}

/// literalValueKeywords: their values are client data, never subschemas.
pub(super) fn is_literal_value_keyword(key: &[u8]) -> bool {
    matches!(key, b"default" | b"example" | b"examples" | b"const" | b"enum")
}

/// isPropertyDefinition: an odd run of trailing name-map keywords means `path` is a map
/// of author-chosen names, not a schema.
pub(super) fn is_property_definition(path: &[u8]) -> bool {
    let trailing = split_path(path)
        .iter()
        .rev()
        .take_while(|seg| {
            matches!(
                unescape_key(seg).as_slice(),
                b"properties"
                    | b"patternProperties"
                    | b"dependentSchemas"
                    | b"dependencies"
                    | b"$defs"
                    | b"definitions"
            )
        })
        .count();
    trailing % 2 == 1
}

pub(super) fn description_path(parent: &[u8]) -> Vec<u8> {
    if parent.is_empty() || parent == b"@this" {
        return b"description".to_vec();
    }
    [parent, b".description"].concat()
}

pub(super) fn contains_seq(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty() || haystack.windows(needle.len()).any(|w| w == needle)
}

/// mergeHint: an existing copy of the hint is kept as is.
pub(super) fn merge_hint(existing: &[u8], hint: &[u8]) -> Vec<u8> {
    if existing.is_empty() {
        return hint.to_vec();
    }
    if existing == hint
        || existing.starts_with(&[hint, b" ("].concat())
        || contains_seq(existing, &[&b"("[..], hint, b")"].concat())
    {
        return existing.to_vec();
    }
    [existing, b" (", hint, b")"].concat()
}

pub(super) fn append_hint(mut json: Vec<u8>, parent: &[u8], hint: &[u8]) -> Vec<u8> {
    let path = description_path(parent);
    let merged = merge_hint(&gj::get(&json, &path).bytes(), hint);
    gj::set_str(&mut json, &path, merged);
    json
}

pub(super) fn get_strings(json: &[u8], path: &[u8]) -> Vec<Vec<u8>> {
    let arr = gj::get(json, path);
    if !arr.is_array() {
        return vec![];
    }
    arr.array().iter().map(|r| r.bytes().into_owned()).collect()
}

/// `sjson.SetBytes(json, path, []string)`: a nil (empty) slice marshals as `null`.
pub(super) fn set_strings(json: &mut Vec<u8>, path: &[u8], items: &[Vec<u8>]) {
    if items.is_empty() {
        gj::set_raw(json, path, b"null");
    } else {
        gj::set_strs(json, path, items);
    }
}

pub(super) fn set_raw_at(json: Vec<u8>, path: &[u8], value: &[u8]) -> Vec<u8> {
    if path.is_empty() {
        return value.to_vec();
    }
    let mut json = json;
    gj::set_raw(&mut json, path, value);
    json
}

pub(super) fn delete(mut json: Vec<u8>, path: &[u8]) -> Vec<u8> {
    gj::delete(&mut json, path);
    json
}

pub(super) fn ref_name(reference: &[u8]) -> Vec<u8> {
    match reference.iter().rposition(|&c| c == b'/') {
        Some(i) if i + 1 < reference.len() => pointer_unescape(&reference[i + 1..]),
        _ => reference.to_vec(),
    }
}

/// `~1` -> `/`, then `~0` -> `~` (two strings.ReplaceAll passes).
pub(super) fn pointer_unescape(part: &[u8]) -> Vec<u8> {
    let replace = |s: &[u8], from: &[u8], to: u8| {
        let mut out = Vec::with_capacity(s.len());
        let mut i = 0;
        while i < s.len() {
            if s[i..].starts_with(from) {
                out.push(to);
                i += from.len();
            } else {
                out.push(s[i]);
                i += 1;
            }
        }
        out
    };
    replace(&replace(part, b"~1", b'/'), b"~0", b'~')
}

// ---------------------------------------------------------------------------------------
// Phase 0: malformed object repair (Go's `any` model)

pub(super) type Map = BTreeMap<String, GoValue>;

/// json.Decoder.Decode: only the first value is decoded; the decoder reports bytes after
/// it on the next call, so they never fail this one.
pub(super) fn decode_first(text: &[u8]) -> Option<GoValue> {
    let start = text.iter().position(|c| !matches!(c, b' ' | b'\t' | b'\n' | b'\r'))?;
    let rest = &text[start..];
    let end = match rest[0] {
        b't' | b'n' => 4,
        b'f' => 5,
        _ => gj::parse(rest).raw.len(),
    };
    GoValue::parse(rest.get(..end)?)
}
