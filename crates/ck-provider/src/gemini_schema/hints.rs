//! Turning unsupported constraints into description hints.

use super::*;

/// The paths where `keyword` is a keyword, not an author's name in a map such as
/// `properties`.
fn keyword_paths(json: &[u8], keyword: &[u8]) -> Vec<Vec<u8>> {
    let suffix = [b".", keyword].concat();
    let mut paths = find_paths(json, keyword);
    paths.retain(|p| !is_property_definition(trim_suffix(p, &suffix)));
    paths
}

pub(super) fn convert_const_to_enum(mut json: Vec<u8>) -> Vec<u8> {
    for p in keyword_paths(&json, b"const") {
        let value = gj::get(&json, &p).into_owned();
        if !value.exists() {
            continue;
        }
        let enum_path = [trim_suffix(&p, b".const"), b".enum"].concat();
        if !gj::get(&json, &enum_path).exists() {
            AnyValue::Array(vec![AnyValue::from_res(&value)]).set(&mut json, &*gj::member_path(&enum_path));
        }
    }
    json
}

pub(super) fn convert_enum_values_to_strings(mut json: Vec<u8>, force_string_type: bool) -> Vec<u8> {
    for p in keyword_paths(&json, b"enum") {
        let arr = gj::get(&json, &p);
        if !arr.is_array() {
            continue;
        }
        let values: Vec<Vec<u8>> = arr.array().iter().map(|i| i.bytes().into_owned()).collect();
        set_strings(&mut json, &p, &values);
        if force_string_type {
            let parent = trim_suffix(&p, b".enum").to_vec();
            gj::set_str(&mut json, &join_path(&parent, b"type"), "string");
        }
    }
    json
}

pub(super) fn add_enum_hints(mut json: Vec<u8>) -> Vec<u8> {
    for p in keyword_paths(&json, b"enum") {
        let arr = gj::get(&json, &p);
        if !arr.is_array() {
            continue;
        }
        let items = arr.array();
        if items.len() <= 1 || items.len() > 10 {
            continue;
        }
        let values: Vec<Vec<u8>> = items.iter().map(|i| i.bytes().into_owned()).collect();
        let hint = [&b"Allowed: "[..], &values.join(&b", "[..])].concat();
        json = append_hint(json, trim_suffix(&p, b".enum"), &hint);
    }
    json
}

pub(super) fn drop_ignored_enums_to_hints(mut json: Vec<u8>, options: Options) -> Vec<u8> {
    for p in keyword_paths(&json, b"enum") {
        let parent = trim_suffix(&p, b".enum").to_vec();
        let drop = options.drop_all_enums
            || (options.drop_boolean_enums
                && gj::get(&json, &join_path(&parent, b"type")).bytes().as_ref() == b"boolean");
        if !drop {
            continue;
        }
        let values = gj::get(&json, &p);
        if values.is_array() {
            let items = values.array();
            if items.len() == 1 {
                let hint = [&b"Allowed: "[..], &items[0].bytes()].concat();
                json = append_hint(json, &parent, &hint);
            }
        }
        json = delete(json, &p);
    }
    json
}

pub(super) fn add_additional_properties_hints(mut json: Vec<u8>) -> Vec<u8> {
    for p in keyword_paths(&json, b"additionalProperties") {
        if gj::get(&json, &p).kind == Kind::False {
            json = append_hint(
                json,
                trim_suffix(&p, b".additionalProperties"),
                b"No extra properties allowed",
            );
        }
    }
    json
}

const UNSUPPORTED_CONSTRAINTS: [&[u8]; 12] = [
    b"minLength",
    b"maxLength",
    b"exclusiveMinimum",
    b"exclusiveMaximum",
    b"pattern",
    b"minItems",
    b"maxItems",
    b"uniqueItems",
    b"contains",
    b"format",
    b"default",
    b"examples",
];

pub(super) fn constraint_keywords(options: Options) -> Vec<&'static [u8]> {
    if options.preserve_standard_constraints {
        return vec![];
    }
    let mut keywords = UNSUPPORTED_CONSTRAINTS.to_vec();
    if options.antigravity_semantics {
        keywords.extend([&b"minimum"[..], b"maximum", b"multipleOf"]);
    }
    keywords
}

pub(super) fn move_constraints_to_description(
    mut json: Vec<u8>,
    options: Options,
    allowance: &mut Allowance<'_>,
) -> Vec<u8> {
    let constraints = constraint_keywords(options);
    if constraints.is_empty() {
        return json;
    }
    let by_field = find_paths_by_fields(&json, &constraints);
    for key in &constraints {
        for p in by_field.get(*key).into_iter().flatten() {
            let value = gj::get(&json, p).into_owned();
            if !value.exists() {
                continue;
            }
            let parent = trim_suffix(p, &[b".", *key].concat()).to_vec();
            if is_property_definition(&parent) {
                continue;
            }
            let shown = if value.is_object() || value.is_array() {
                // A container quotes everything below it, so nested ones add up.
                if !allowance.quote(value.raw.len()) {
                    continue;
                }
                value.raw.to_vec()
            } else {
                value.bytes().into_owned()
            };
            json = append_hint(json, &parent, &[*key, b": ", &shown].concat());
        }
    }
    json
}

pub(super) fn move_not_to_description(mut json: Vec<u8>, allowance: &mut Allowance<'_>) -> Vec<u8> {
    for p in find_paths(&json, b"not") {
        let value = gj::get(&json, &p).into_owned();
        let parent = trim_suffix(&p, b".not").to_vec();
        if !value.exists() || is_property_definition(&parent) || !allowance.quote(value.raw.len()) {
            continue;
        }
        json = append_hint(json, &parent, &[&b"not: "[..], &value.raw].concat());
    }
    json
}
