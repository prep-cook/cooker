//! Flattening conditionals, unions and type arrays.

use super::*;

// ---------------------------------------------------------------------------------------
// Phase 2: flattening

/// The schema after a pass that copies subschemas, unless a copy did not fit.
type Flattened = Result<Vec<u8>, OverLimit>;

pub(super) fn merge_conditionals(mut json: Vec<u8>, allowance: &mut Allowance<'_>) -> Flattened {
    let by_field = find_paths_by_fields(&json, &[b"then", b"else"]);
    let mut paths = vec![];
    for key in [&b"then"[..], b"else"] {
        for p in by_field.get(key).into_iter().flatten() {
            if !is_property_definition(trim_suffix(p, &[b".", key].concat())) {
                paths.push(p.clone());
            }
        }
    }
    for p in depth_sorted(paths) {
        let props = gj::get(&json, &join_path(&p, b"properties")).into_owned();
        if !props.is_object() {
            continue;
        }
        let parent: Vec<u8> = if let Some(parent) = p.strip_suffix(b".then").or_else(|| p.strip_suffix(b".else")) {
            parent.to_vec()
        } else if p == b"then" || p == b"else" {
            vec![]
        } else {
            continue;
        };
        let mut copied = Ok(());
        props.each(|key, value| {
            let dest = join_path(&parent, &[&b"properties."[..], &escape_key(&key.bytes())].concat());
            if !gj::get(&json, &dest).exists() {
                copied = allowance.copy(&parent, &key.raw, &value.raw);
                if copied.is_ok() {
                    gj::set_raw(&mut json, &dest, &value.raw);
                }
            }
            copied.is_ok()
        });
        copied?;
    }
    Ok(json)
}

pub(super) fn merge_all_of(mut json: Vec<u8>) -> Vec<u8> {
    for p in depth_sorted(find_paths(&json, b"allOf")) {
        let all_of = gj::get(&json, &p).into_owned();
        if !all_of.is_array() {
            continue;
        }
        let parent = trim_suffix(&p, b".allOf").to_vec();
        for item in all_of.array() {
            if !item.is_object() {
                continue;
            }
            item.each(|key, value| {
                let field = key.bytes();
                match field.as_ref() {
                    b"required" => {
                        if !value.is_array() {
                            return true;
                        }
                        let path = join_path(&parent, b"required");
                        let mut current = get_strings(&json, &path);
                        for required in value.array() {
                            let name = required.bytes().into_owned();
                            if !current.contains(&name) {
                                current.push(name);
                            }
                        }
                        set_strings(&mut json, &path, &current);
                    }
                    b"if" | b"then" | b"else" | b"allOf" => {}
                    _ => {
                        let dest = join_path(&parent, &escape_key(&field));
                        json = merge_missing_schema(std::mem::take(&mut json), &dest, &value);
                    }
                }
                true
            });
        }
        json = delete(json, &p);
    }
    json
}

/// mergeMissingSchemaAtPath: fills absent fields, never replacing an existing one.
fn merge_missing_schema(mut json: Vec<u8>, dest: &[u8], incoming: &Res<'_>) -> Vec<u8> {
    let existing = gj::get(&json, dest);
    if !existing.exists() {
        gj::set_raw(&mut json, dest, &incoming.raw);
        return json;
    }
    if !existing.is_object() || !incoming.is_object() {
        return json;
    }
    incoming.each(|key, value| {
        let child = join_path(dest, &escape_key(&key.bytes()));
        json = merge_missing_schema(std::mem::take(&mut json), &child, &value);
        true
    });
    json
}

fn merge_description_raw(schema: &[u8], parent_desc: &[u8]) -> Vec<u8> {
    let child = gj::get(schema, "description").bytes().into_owned();
    let mut out = schema.to_vec();
    if child.is_empty() {
        gj::set_str(&mut out, "description", parent_desc);
    } else if child != parent_desc {
        gj::set_str(&mut out, "description", [parent_desc, b" (", &child, b")"].concat());
    }
    out
}

fn type_of(item: &Res<'_>) -> Vec<u8> {
    item.get("type").bytes().into_owned()
}

/// selectBest: objects beat arrays beat other types beat null; the first best wins.
fn select_best(items: &[Res<'_>]) -> (usize, Vec<Vec<u8>>) {
    let mut best = (0, -1);
    let mut types = vec![];
    for (i, item) in items.iter().enumerate() {
        let mut t = type_of(item);
        let score = if t == b"object" || item.get("properties").exists() {
            if t.is_empty() {
                t = b"object".to_vec();
            }
            3
        } else if t == b"array" || item.get("items").exists() {
            if t.is_empty() {
                t = b"array".to_vec();
            }
            2
        } else if !t.is_empty() && t != b"null" {
            1
        } else {
            0
        };
        if !t.is_empty() {
            types.push(t);
        }
        if score > best.1 {
            best = (i, score);
        }
    }
    (best.0, types)
}

fn is_required_only_union_branch(item: &Res<'_>) -> bool {
    item.is_object()
        && item.get("required").exists()
        && ["type", "properties", "items", "enum", "anyOf", "oneOf", "allOf"]
            .iter()
            .all(|k| !item.get(k).exists())
}

/// materializeRequiredOnlyBranch: a `{"required": [...]}` branch becomes an object branch
/// with the parent's definitions of those properties; `None` when the parent lacks one.
fn materialize_required_only_branch(
    item: &Res<'_>,
    parent_props: &Res<'_>,
    path: &[u8],
    allowance: &mut Allowance<'_>,
) -> Result<Option<Vec<u8>>, OverLimit> {
    if !parent_props.is_object() {
        return Ok(None);
    }
    let required = get_strings(&item.raw, b"required");
    if required.is_empty() {
        return Ok(None);
    }
    let mut raw = item.raw.to_vec();
    for name in &required {
        let escaped = escape_key(name);
        let prop = parent_props.get(&escaped);
        if !prop.exists() {
            return Ok(None);
        }
        allowance.copy(path, &escaped, &prop.raw)?;
        gj::set_raw(&mut raw, &[&b"properties."[..], &escaped].concat(), &prop.raw);
    }
    gj::set_str(&mut raw, "type", "object");
    Ok(Some(gj::parse(&raw).raw.to_vec()))
}

fn is_null_only_branch(item: &Res<'_>) -> bool {
    if item.get("properties").exists() || item.get("items").exists() {
        return false;
    }
    let t = item.get("type");
    if t.kind == Kind::String {
        return t.bytes().as_ref() == b"null";
    }
    t.is_array() && !t.array().is_empty() && t.array().iter().all(|e| e.bytes().as_ref() == b"null")
}

/// partitionUnionBranches of the union at `path`: the non-null branches (raw), whether a
/// null branch was seen, and whether any branch was dropped or rewritten.
fn partition_union_branches(
    items: &[Res<'_>],
    parent_props: &Res<'_>,
    path: &[u8],
    allowance: &mut Allowance<'_>,
) -> Result<(Vec<Vec<u8>>, bool, bool), OverLimit> {
    let (mut non_null, mut has_null, mut filtered) = (vec![], false, false);
    for item in items {
        if item.kind == Kind::True {
            non_null.push(b"{}".to_vec());
            filtered = true;
        } else if !item.is_object() {
            filtered = true;
        } else if is_null_only_branch(item) {
            has_null = true;
        } else if is_required_only_union_branch(item) {
            if let Some(materialized) = materialize_required_only_branch(item, parent_props, path, allowance)? {
                non_null.push(materialized);
            }
            filtered = true;
        } else {
            non_null.push(item.raw.to_vec());
        }
    }
    Ok((non_null, has_null, filtered))
}

/// Projects the branches' properties onto the parent that declares properties itself.
fn merge_branch_properties(
    mut json: Vec<u8>,
    parent_path: &[u8],
    branches: &[Vec<u8>],
    nullable: bool,
    untyped: bool,
) -> Vec<u8> {
    for raw in branches {
        let branch = gj::parse(raw);
        let branch_props = branch.get("properties");
        if branch_props.is_object() {
            branch_props.each(|prop_key, prop_value| {
                let dest = join_path(
                    parent_path,
                    &[&b"properties."[..], &escape_key(&prop_key.bytes())].concat(),
                );
                json = merge_missing_schema(std::mem::take(&mut json), &dest, &prop_value);
                true
            });
        }
    }
    if nullable {
        gj::set_bool(&mut json, &join_path(parent_path, b"nullable"), true);
    }
    if untyped {
        gj::set_str(&mut json, &join_path(parent_path, b"type"), "object");
    }
    json
}

/// flattenAnyOfOneOf: multi-branch unions are kept (oneOf becomes anyOf on native Schema
/// carriers) unless `flatten_multi_branch_unions`; other unions project onto the strongest branch.
pub(super) fn flatten_any_of_one_of(mut json: Vec<u8>, options: Options, allowance: &mut Allowance<'_>) -> Flattened {
    let preserve_one_of = options.preserve_standard_constraints;
    let flatten_multi_branch = options.flatten_multi_branch_unions;
    let mut by_field = find_paths_by_fields(&json, &[b"oneOf", b"anyOf"]);
    let mut paths = by_field.remove(&b"oneOf"[..]).unwrap_or_default();
    paths.extend(by_field.remove(&b"anyOf"[..]).unwrap_or_default());
    for p in depth_sorted(paths) {
        let key: &[u8] = if p == b"oneOf" || p.ends_with(b".oneOf") {
            b"oneOf"
        } else {
            b"anyOf"
        };
        let arr = gj::get(&json, &p).into_owned();
        if !arr.is_array() || arr.array().is_empty() {
            continue;
        }
        let parent_path = trim_suffix(&p, &[b".", key].concat()).to_vec();
        if is_property_definition(&parent_path) {
            continue;
        }
        let parent = if parent_path.is_empty() {
            gj::parse(&json).into_owned()
        } else {
            gj::get(&json, &parent_path).into_owned()
        };
        // A native Schema has a single anyOf: a sibling oneOf moves to a hint.
        if key == b"oneOf" && !flatten_multi_branch && !preserve_one_of && parent.get("anyOf").is_array() {
            if allowance.quote(arr.raw.len()) {
                json = append_hint(json, &parent_path, &[&b"oneOf: "[..], &arr.raw].concat());
            }
            json = delete(json, &p);
            continue;
        }
        let items = arr.array();
        let parent_props = parent.get("properties");
        let (non_null, has_null, filtered) = partition_union_branches(&items, &parent_props, &p, allowance)?;
        // An earlier pass may already have recorded the null branch as nullable:true.
        let nullable = has_null || parent.get("nullable").bool();

        if non_null.len() >= 2 && !flatten_multi_branch {
            let target_key: &[u8] = if key == b"oneOf" && !preserve_one_of {
                b"anyOf"
            } else {
                key
            };
            if target_key != key || has_null || filtered {
                // sjson.SetBytes with []json.RawMessage: Marshal compacts each branch.
                let mut list = b"[".to_vec();
                for (i, raw) in non_null.iter().enumerate() {
                    if i > 0 {
                        list.push(b',');
                    }
                    list.extend(gj::compact(raw, true));
                }
                list.push(b']');
                gj::set_raw(&mut json, &join_path(&parent_path, target_key), &list);
                if target_key != key {
                    json = delete(json, &p);
                }
            }
            if has_null {
                gj::set_bool(&mut json, &join_path(&parent_path, b"nullable"), true);
                json = append_hint(json, &parent_path, b"(nullable)");
            }
            continue;
        }

        if parent_props.is_object() {
            let untyped = parent.get("type").bytes().is_empty();
            json = merge_branch_properties(json, &parent_path, &non_null, nullable, untyped);
            json = delete(json, &p);
            continue;
        }

        if non_null.is_empty() {
            if !has_null {
                json = delete(json, &p);
                continue;
            }
            let mut selected = br#"{"type":"null"}"#.to_vec();
            let parent_desc = gj::get(&json, &description_path(&parent_path)).bytes().into_owned();
            if !parent_desc.is_empty() {
                selected = merge_description_raw(&selected, &parent_desc);
            }
            json = set_raw_at(json, &parent_path, &selected);
            continue;
        }

        let parsed: Vec<Res<'_>> = non_null.iter().map(|raw| gj::parse(raw)).collect();
        let all_types = if filtered || non_null.len() >= 2 {
            let mut candidates = parsed.clone();
            if has_null {
                candidates.push(gj::parse(br#"{"type":"null"}"#));
            }
            select_best(&candidates).1
        } else {
            select_best(&items).1
        };
        let parent_desc = gj::get(&json, &description_path(&parent_path)).bytes().into_owned();
        let mut selected = non_null[select_best(&parsed).0].clone();
        if nullable {
            gj::set_bool(&mut selected, "nullable", true);
        }
        if !parent_desc.is_empty() {
            selected = merge_description_raw(&selected, &parent_desc);
        }
        let hint = if all_types.len() > 1 {
            Some([&b"Accepts: "[..], &all_types.join(&b" | "[..])].concat())
        } else if nullable {
            Some(b"(nullable)".to_vec())
        } else {
            None
        };
        if let Some(hint) = hint.filter(|hint| allowance.quote(hint.len())) {
            let merged = merge_hint(&gj::get(&selected, "description").bytes(), &hint);
            gj::set_str(&mut selected, "description", merged);
        }
        json = set_raw_at(json, &parent_path, &selected);
    }
    Ok(json)
}

pub(super) fn flatten_type_arrays(
    mut json: Vec<u8>,
    preserve_native_nullable: bool,
    allowance: &mut Allowance<'_>,
) -> Vec<u8> {
    let mut nullable_fields: Vec<(Vec<u8>, Vec<Vec<u8>>)> = vec![];
    for p in depth_sorted(find_paths(&json, b"type")) {
        let res = gj::get(&json, &p);
        if !res.is_array() {
            continue;
        }
        let values = res.array();
        if values.is_empty() {
            continue;
        }
        let mut has_null = false;
        let mut non_null: Vec<Vec<u8>> = vec![];
        for item in &values {
            let s = item.bytes();
            if s.as_ref() == b"null" {
                has_null = true;
            } else if !s.is_empty() {
                non_null.push(s.into_owned());
            }
        }
        let parent = trim_suffix(&p, b".type").to_vec();
        let items_path = join_path(&parent, b"items");
        let first = if non_null.is_empty() {
            b"string".to_vec()
        } else if gj::get(&json, &items_path).exists() && non_null.iter().any(|t| t == b"array") {
            b"array".to_vec()
        } else if gj::get(&json, &join_path(&parent, b"properties")).exists() && non_null.iter().any(|t| t == b"object")
        {
            b"object".to_vec()
        } else {
            non_null[0].clone()
        };
        gj::set_str(&mut json, &p, &first);
        if first != b"array" && gj::get(&json, &items_path).exists() {
            gj::delete(&mut json, &items_path);
        }
        if non_null.len() > 1 && allowance.quote(non_null.iter().map(Vec::len).sum()) {
            json = append_hint(
                json,
                &parent,
                &[&b"Accepts: "[..], &non_null.join(&b" | "[..])].concat(),
            );
        }
        if has_null {
            if preserve_native_nullable {
                gj::set_bool(&mut json, &join_path(&parent, b"nullable"), true);
                json = append_hint(json, &parent, b"(nullable)");
                continue;
            }
            let parts = split_path(&p);
            if parts.len() >= 3 && parts[parts.len() - 3] == b"properties" {
                let escaped = parts[parts.len() - 2].to_vec();
                let object_path = parts[..parts.len() - 3].join(&b'.');
                let field = unescape_key(&escaped);
                match nullable_fields.iter_mut().find(|(o, _)| *o == object_path) {
                    Some((_, fields)) => fields.push(field),
                    None => nullable_fields.push((object_path.clone(), vec![field])),
                }
                let target = join_path(&object_path, &[&b"properties."[..], &escaped].concat());
                json = append_hint(json, &target, b"(nullable)");
            }
        }
    }
    drop_from_required(json, nullable_fields)
}

/// Takes the nullable properties of each object out of its `required`.
fn drop_from_required(mut json: Vec<u8>, nullable_fields: Vec<(Vec<u8>, Vec<Vec<u8>>)>) -> Vec<u8> {
    for (object_path, fields) in nullable_fields {
        let path = join_path(&object_path, b"required");
        let required = gj::get(&json, &path);
        if !required.is_array() {
            continue;
        }
        let kept: Vec<Vec<u8>> = required
            .array()
            .iter()
            .map(|r| r.bytes().into_owned())
            .filter(|r| !fields.contains(r))
            .collect();
        if kept.is_empty() {
            gj::delete(&mut json, &path);
        } else {
            gj::set_strs(&mut json, &path, &kept);
        }
    }
    json
}
