//! JSON Schema cleaning for Gemini and Antigravity tool and response schemas
//! (internal/util/gemini_schema.go).
//!
//! Like Go, this works on the schema text: it walks gjson paths, edits with sjson, and
//! re-marshals through Go's `any` model only where Go does (malformed-object repair and
//! local `$ref` inlining). Pass a single schema, never a whole request document.

use crate::json::{self as gj, AnyValue, GoValue, Kind, Res};
use std::collections::{BTreeMap, HashMap};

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
pub fn for_antigravity(schema: &[u8]) -> Vec<u8> {
    for_antigravity_tool(schema, true)
}

/// CleanJSONSchemaForAntigravityTool.
pub fn for_antigravity_tool(schema: &[u8], require_placeholder: bool) -> Vec<u8> {
    antigravity_tool(schema, require_placeholder, false)
}

/// CleanJSONSchemaForAntigravityClaudeTool: the Antigravity tool cleaner for Claude models,
/// which flattens multi-branch unions because that backend rejects them.
pub fn for_antigravity_claude_tool(schema: &[u8], require_placeholder: bool) -> Vec<u8> {
    antigravity_tool(schema, require_placeholder, true)
}

fn antigravity_tool(schema: &[u8], require_placeholder: bool, flatten_multi_branch_unions: bool) -> Vec<u8> {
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
    )
}

/// CleanJSONSchemaForAntigravityResponse.
pub fn for_antigravity_response(schema: &[u8]) -> Vec<u8> {
    clean(
        schema,
        Options {
            antigravity_semantics: true,
            flatten_unions: true,
            drop_boolean_enums: true,
            preserve_additional_properties_false: true,
            ..Options::default()
        },
    )
}

/// CleanJSONSchemaForGemini.
pub fn for_gemini(schema: &[u8]) -> Vec<u8> {
    clean(
        schema,
        Options {
            add_missing_array_items: true,
            remove_gemini_metadata: true,
            flatten_unions: true,
            force_enum_string_type: true,
            ..Options::default()
        },
    )
}

/// CleanJSONSchemaForGeminiJSONSchema: for the `parametersJsonSchema` carrier, keeping
/// standard constraints and every `additionalProperties`.
pub fn for_gemini_json_schema(schema: &[u8]) -> Vec<u8> {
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
    )
}

/// InlineLocalRefs.
pub fn inline_local_refs(schema: &[u8]) -> Vec<u8> {
    on_ref_stack(schema, || inline_refs(schema.to_vec()))
}

/// Runs `f` on a scoped thread with Go's maximum goroutine stack (1 GiB, reserved, not
/// committed) when `schema` holds a `"$ref"`. Inlining nests each expansion inside its
/// reference, so a chain of definitions in a small input expands to thousands of levels
/// (about 6,000 within the budget), and the passes recurse per level like Go's, whose
/// stacks grow. Input-depth guards cannot see that. Cost: one thread spawn per schema with
/// a reference, on the request path of every Gemini, Vertex, AI Studio, Antigravity, xAI
/// and Kimi request whose tool schemas carry one.
fn on_ref_stack<T: Send>(schema: &[u8], f: impl FnOnce() -> T + Send) -> T {
    if !contains_seq(schema, br#""$ref""#) {
        return f();
    }
    std::thread::scope(|scope| {
        let handle = std::thread::Builder::new()
            .name("schema-refs".into())
            .stack_size(1 << 30)
            .spawn_scoped(scope, f)
            .expect("spawn the schema inlining thread");
        handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}

/// cleanJSONSchema.
///
/// ponytail: the passes keep Go's algorithmic shape, which is superlinear: each pass walks
/// the schema and re-reads it by path, and a budget-filling schema takes about 10 s per
/// tool schema in Go (the uncharged type and nullable fallback copies grow roughly
/// cubically). The ceiling is Go's own; the upgrade path is a linear rewrite of the
/// cleaner, with the work moved off the tokio workers.
fn clean(schema: &[u8], options: Options) -> Vec<u8> {
    on_ref_stack(schema, || clean_inner(schema, options))
}

fn clean_inner(schema: &[u8], options: Options) -> Vec<u8> {
    let mut s = normalize_malformed_schema_objects(schema.to_vec(), options.add_missing_array_items);
    // Every cleaner removes $defs/definitions later, so local references expand on every
    // route. Per request this costs one decode and re-encode of each schema with a
    // `"$ref"` (none without one), and up to the 256 KiB budget of copies.
    s = inline_refs_for_clean(s);
    s = convert_refs_to_hints(s, options.antigravity_semantics);
    s = convert_const_to_enum(s);
    s = convert_enum_values_to_strings(s, options.force_enum_string_type);
    s = add_enum_hints(s);
    s = drop_ignored_enums_to_hints(s, options);
    if !options.preserve_additional_properties_false && !options.preserve_all_additional_properties {
        s = add_additional_properties_hints(s);
    }
    s = move_constraints_to_description(s, options);
    if options.antigravity_semantics {
        s = move_not_to_description(s);
    }
    s = merge_conditionals(s);
    s = merge_all_of(s);
    if options.flatten_unions {
        s = flatten_any_of_one_of(
            s,
            options.preserve_standard_constraints,
            options.flatten_multi_branch_unions,
        );
    }
    s = flatten_type_arrays(s, options.antigravity_semantics);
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
    s
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
