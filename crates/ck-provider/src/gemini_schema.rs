//! JSON Schema cleaning for Gemini and Antigravity tool and response schemas
//! (internal/util/gemini_schema.go).
//!
//! Like Go, this works on the schema text: it walks gjson paths, edits with sjson, and
//! re-marshals through Go's `any` model only where Go does (malformed-object repair and
//! local `$ref` inlining). Pass a single schema, never a whole request document.

use crate::json::{AnyValue, GoValue, Kind, Res};
use std::collections::{BTreeMap, HashMap};

mod gj;
mod limits;
pub use limits::SchemaWork;
use limits::*;
mod paths;
pub use paths::walk;
use paths::*;
mod repair;
use repair::*;
mod refs;
use refs::*;
mod hints;
use hints::*;
mod unions;
use unions::*;
mod cleanup;
use cleanup::*;

const PLACEHOLDER_REASON_DESCRIPTION: &[u8] = b"Brief explanation of why you are calling this tool";

#[derive(Clone, Copy, Default)]
struct Options {
    add_placeholder: bool,
    add_missing_array_items: bool,
    antigravity_semantics: bool,
    remove_tool_title: bool,
    remove_gemini_metadata: bool,
    flatten_unions: bool,
    /// Flatten multi-branch anyOf/oneOf unions to one branch instead of preserving them.
    flatten_multi_branch_unions: bool,
    force_enum_string_type: bool,
    drop_all_enums: bool,
    drop_boolean_enums: bool,
    preserve_additional_properties_false: bool,
    preserve_all_additional_properties: bool,
    preserve_standard_constraints: bool,
}

/// CleanJSONSchemaForAntigravity.
pub fn for_antigravity(schema: &[u8], work: &mut SchemaWork) -> Vec<u8> {
    for_antigravity_tool(schema, true, work)
}

/// CleanJSONSchemaForAntigravityTool.
pub fn for_antigravity_tool(schema: &[u8], require_placeholder: bool, work: &mut SchemaWork) -> Vec<u8> {
    antigravity_tool(schema, require_placeholder, false, work)
}

/// CleanJSONSchemaForAntigravityClaudeTool: the Antigravity tool cleaner for Claude models,
/// which flattens multi-branch unions because that backend rejects them.
pub fn for_antigravity_claude_tool(schema: &[u8], require_placeholder: bool, work: &mut SchemaWork) -> Vec<u8> {
    antigravity_tool(schema, require_placeholder, true, work)
}

fn antigravity_tool(
    schema: &[u8],
    require_placeholder: bool,
    flatten_multi_branch_unions: bool,
    work: &mut SchemaWork,
) -> Vec<u8> {
    clean(
        schema,
        Options {
            add_placeholder: require_placeholder,
            add_missing_array_items: true,
            antigravity_semantics: true,
            remove_tool_title: !require_placeholder,
            flatten_unions: true,
            flatten_multi_branch_unions,
            drop_all_enums: true,
            ..Options::default()
        },
        work,
    )
}

/// CleanJSONSchemaForAntigravityResponse.
pub fn for_antigravity_response(schema: &[u8], work: &mut SchemaWork) -> Vec<u8> {
    clean(
        schema,
        Options {
            antigravity_semantics: true,
            flatten_unions: true,
            drop_boolean_enums: true,
            preserve_additional_properties_false: true,
            ..Options::default()
        },
        work,
    )
}

/// CleanJSONSchemaForGemini.
pub fn for_gemini(schema: &[u8], work: &mut SchemaWork) -> Vec<u8> {
    clean(
        schema,
        Options {
            add_missing_array_items: true,
            remove_gemini_metadata: true,
            flatten_unions: true,
            force_enum_string_type: true,
            ..Options::default()
        },
        work,
    )
}

/// CleanJSONSchemaForGeminiJSONSchema: for the `parametersJsonSchema` carrier, keeping
/// standard constraints and every `additionalProperties`.
pub fn for_gemini_json_schema(schema: &[u8], work: &mut SchemaWork) -> Vec<u8> {
    clean(
        schema,
        Options {
            add_missing_array_items: true,
            remove_gemini_metadata: true,
            flatten_unions: true,
            force_enum_string_type: true,
            preserve_all_additional_properties: true,
            preserve_standard_constraints: true,
            ..Options::default()
        },
        work,
    )
}

/// InlineLocalRefs.
pub fn inline_local_refs(schema: &[u8]) -> Vec<u8> {
    let depth = nesting_depth(schema);
    if depth > MAX_SCHEMA_DEPTH {
        return degraded(schema);
    }
    on_deep_stack(schema, depth, || inline_refs(schema.to_vec()))
}

/// cleanJSONSchema.
///
/// ponytail: the passes keep Go's algorithmic shape, which re-reads the document by path
/// for each match. `SchemaWork` caps that for one request, and the caller's thread does the
/// work. The upgrade path is a linear rewrite of the cleaner, or moving it off the tokio
/// workers.
fn clean(schema: &[u8], options: Options, work: &mut SchemaWork) -> Vec<u8> {
    let depth = nesting_depth(schema);
    if depth > MAX_SCHEMA_DEPTH {
        return clean_inner(&degraded(schema), options, work);
    }
    on_deep_stack(schema, depth, || clean_inner(schema, options, work))
}

fn clean_inner(schema: &[u8], options: Options, work: &mut SchemaWork) -> Vec<u8> {
    let mut s = normalize_malformed_schema_objects(schema.to_vec(), options.add_missing_array_items);
    // Every cleaner removes $defs/definitions later, so local references expand on every
    // route. Per request this costs one decode and re-encode of each schema with a
    // `"$ref"` (none without one), and up to the 256 KiB budget of copies.
    s = inline_refs_for_clean(s);
    run_passes(&s, options, work).unwrap_or_else(|OverLimit| {
        // A bare type costs next to nothing, also when the request has nothing left.
        run_passes(&degraded(&s), options, &mut SchemaWork::default()).expect("a bare type is within the limits")
    })
}

fn run_passes(schema: &[u8], options: Options, work: &mut SchemaWork) -> Result<Vec<u8>, OverLimit> {
    let mut allowance = Allowance::new(schema, work)?;
    let mut s = convert_refs_to_hints(schema.to_vec(), options.antigravity_semantics);
    s = convert_const_to_enum(s);
    s = convert_enum_values_to_strings(s, options.force_enum_string_type);
    s = add_enum_hints(s);
    s = drop_ignored_enums_to_hints(s, options);
    if !options.preserve_additional_properties_false && !options.preserve_all_additional_properties {
        s = add_additional_properties_hints(s);
    }
    s = move_constraints_to_description(s, options, &mut allowance);
    if options.antigravity_semantics {
        s = move_not_to_description(s, &mut allowance);
    }
    s = merge_conditionals(s, &mut allowance)?;
    s = merge_all_of(s);
    if options.flatten_unions {
        s = flatten_any_of_one_of(s, options, &mut allowance)?;
    }
    s = flatten_type_arrays(s, options.antigravity_semantics, &mut allowance);
    s = remove_unsupported_keywords(s, options);
    if options.remove_gemini_metadata {
        s = remove_keywords(s, &[b"nullable", b"title"]);
        s = remove_placeholder_fields(s);
    } else if options.remove_tool_title {
        s = remove_keywords(s, &[b"title"]);
    }
    s = cleanup_required_fields(s);
    s = sanitize_object_properties(s);
    s = sanitize_array_items(s, options.add_missing_array_items);
    if options.add_placeholder {
        s = add_empty_schema_placeholder(s);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleaner_edits_literal_property_paths_and_keeps_required_names() {
        let keys = ["@id", "@odata.type", "a#b", "a|b", r"a\b"];
        let props: serde_json::Map<_, _> = keys
            .iter()
            .map(|key| {
                (
                    (*key).into(),
                    serde_json::json!({"items":{"type":"string"},"$comment":"drop"}),
                )
            })
            .collect();
        let schema =
            serde_json::json!({"properties":props, "required":[keys[0],keys[1],keys[2],keys[3],keys[4],"missing"]});
        let got = for_gemini(schema.to_string().as_bytes(), &mut SchemaWork::default());
        let got: serde_json::Value = serde_json::from_slice(&got).unwrap();
        assert_eq!(got["required"], serde_json::json!(keys));
        for key in keys {
            let prop = &got["properties"][key];
            assert_eq!(prop["type"], "array", "{key}");
            assert!(prop.get("$comment").is_none(), "{key}");
        }
    }

    /// Go's TestIssue6732_CleanInliningStripsDefinitionsFromIntermediate: the cleaning
    /// inliner drops definition containers, so a large unused definition is never copied
    /// into the intermediate document, and both references still expand.
    #[test]
    fn clean_inlining_strips_definitions_from_intermediate() {
        let person = format!(
            r#"{{"type":"object","properties":{{"name":{{"type":"string"}}}},"$defs":{{"Unused":{{"type":"string","description":"{}"}}}}}}"#,
            "x".repeat(280 * 1024)
        );
        let input = format!(
            r##"{{"type":"object","properties":{{"p0":{{"$ref":"#/$defs/Person"}},"p1":{{"$ref":"#/$defs/Person"}}}},"$defs":{{"Person":{person}}}}}"##
        );
        let got = inline_refs_for_clean(input.into_bytes());
        assert!(got.len() < 64 * 1024, "intermediate is {} bytes", got.len());
        assert!(!gj::get(&got, "$defs").exists());
        assert!(!gj::get(&got, "properties.p0.$defs").exists());
        assert_eq!(
            gj::get(&got, "properties.p1.properties.name.type").bytes().as_ref(),
            b"string"
        );
    }

    /// Definitions that fit the inlining budget stop expanding at the depth limit, so the
    /// passes that follow never recurse without bound.
    #[test]
    fn a_definition_chain_past_the_depth_limit_ends_as_a_hint() {
        let defs: String = (0..3000)
            .map(|i| {
                format!(
                    r##""D{i}":{{"type":"object","properties":{{"a":{{"$ref":"#/$defs/D{}"}}}}}},"##,
                    i + 1
                )
            })
            .collect();
        let schema = format!(r##"{{"$ref":"#/$defs/D0","$defs":{{{defs}"D3000":{{"type":"string"}}}}}}"##).into_bytes();
        let got = on_deep_stack(&schema, 0, || inline_refs_for_clean(schema.clone()));
        assert!(nesting_depth(&got) <= MAX_SCHEMA_DEPTH + 4, "{}", nesting_depth(&got));
        assert!(contains_seq(&got, b"See: D2048"));
    }
}
