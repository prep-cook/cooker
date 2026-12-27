//! Sanitizing tool and response schemas.

use super::*;
use crate::gemini_schema::{SchemaWork, for_antigravity_claude_tool, for_antigravity_response, for_antigravity_tool};

// ---------------------------------------------------------------------------------------
// Schema cleaning

const DECLARATION_SCHEMA_KEYS: [&str; 6] = [
    "parameters",
    "parametersJsonSchema",
    "parameters_json_schema",
    "response",
    "responseJsonSchema",
    "response_json_schema",
];

const GENERATION_CONTAINERS: [&str; 2] = ["request.generationConfig", "request.generation_config"];

const GENERATION_SCHEMA_KEYS: [&str; 4] = [
    "responseSchema",
    "responseJsonSchema",
    "response_schema",
    "response_json_schema",
];

/// `antigravityRequestNeedsSchemaSanitization`.
pub(super) fn needs_schema_sanitization(body: &[u8]) -> bool {
    gj::get(body, "request.tools.0").exists()
        || GENERATION_CONTAINERS.iter().any(|container| {
            GENERATION_SCHEMA_KEYS
                .iter()
                .any(|key| gj::get(body, &format!("{container}.{key}")).exists())
        })
}

/// `sanitizeAntigravityRequestSchemasForModel`: declaration schemas, then generation
/// schemas. For a Claude model, parameter schemas flatten multi-branch unions, which the
/// Antigravity Claude backend rejects. All of them share the work one request may cost.
pub(crate) fn sanitize_request_schemas(body: Vec<u8>, antigravity_schema: bool, claude: bool) -> Vec<u8> {
    let mut work = SchemaWork::default();
    let body = sanitize_tool_schemas(body, antigravity_schema, claude, &mut work);
    sanitize_generation_schemas(body, &mut work)
}

/// `sanitizeAntigravityToolSchemas`: the rewrites run on a document holding only
/// `request.tools`, which then replaces the request's tools once when changed.
fn sanitize_tool_schemas(body: Vec<u8>, antigravity_schema: bool, claude: bool, work: &mut SchemaWork) -> Vec<u8> {
    let tools = gj::get(&body, "request.tools");
    if !tools.is_array() {
        return body;
    }
    let original = tools.raw().to_vec();
    let document = [&b"{\"request\":{\"tools\":"[..], &original, b"}}"].concat();
    let document = sanitize_tool_schema_document(document, antigravity_schema, claude, work);
    let cleaned = gj::get(&document, "request.tools");
    if !cleaned.is_array() || cleaned.raw() == original.as_slice() {
        return body;
    }
    let cleaned = cleaned.raw().to_vec();
    gj::try_set_raw(&body, "request.tools", cleaned).unwrap_or(body)
}

/// `sanitizeAntigravityToolSchemaDocumentForModel` (Go b8d4e14a): in each declaration,
/// `parametersJsonSchema` renamed onto `parameters`, then every declaration schema
/// cleaned nested one level down, each declaration on its own bytes and the results
/// spliced back in one pass. A repeated declarations key is cleaned at its first
/// occurrence only, as Go's `Get` and `SetRawBytes` on the tool find it.
fn sanitize_tool_schema_document(
    document: Vec<u8>,
    antigravity_schema: bool,
    claude: bool,
    work: &mut SchemaWork,
) -> Vec<u8> {
    let tools = gj::get(&document, "request.tools");
    if !tools.is_array() {
        return document;
    }
    let mut edits = Vec::new();
    for (i, tool) in tools.array().iter().enumerate() {
        // A tool can carry both spellings; their edits are spliced in document order.
        let mut lists: Vec<_> = ["functionDeclarations", "function_declarations"]
            .into_iter()
            .map(|key| (key, tool.get(key)))
            .filter(|(_, declarations)| declarations.is_array())
            .collect();
        lists.sort_by_key(|(_, declarations)| declarations.index);
        for (key, declarations) in &lists {
            for (j, declaration) in declarations.array().iter().enumerate() {
                let cleaned = sanitize_declaration(declaration.raw(), antigravity_schema, claude, work);
                if cleaned != declaration.raw() {
                    edits.push(Replace::new(
                        &document,
                        declaration,
                        format!("request.tools.{i}.{key}.{j}"),
                        cleaned,
                    ));
                }
            }
        }
    }
    drop(tools);
    replace_values(document, edits)
}

/// The edits [`sanitize_tool_schema_document`] makes to one declaration, in Go's order.
fn sanitize_declaration(declaration: &[u8], antigravity_schema: bool, claude: bool, work: &mut SchemaWork) -> Vec<u8> {
    #[cfg(test)]
    SCHEMA_WORK.update(|(visits, splices, rescans)| (visits + 1, splices, rescans));
    let mut declaration = declaration.to_vec();
    let value = gj::get(&declaration, "parametersJsonSchema");
    if value.exists() {
        // util.RenameKey: set the new key, then delete the old one.
        let raw = value.raw().to_vec();
        if let Ok(renamed) = gj::try_set_raw(&declaration, "parameters", raw)
            && let Ok(renamed) = gj::try_delete(&renamed, "parametersJsonSchema")
        {
            declaration = renamed;
        }
    }
    for key in DECLARATION_SCHEMA_KEYS {
        let schema = gj::get(&declaration, key);
        if !schema.is_object() {
            continue;
        }
        // Only parameter schemas become Claude's custom.input_schema upstream.
        let cleaned = nested_clean(schema.raw(), |s| {
            if claude && key.starts_with("parameters") {
                for_antigravity_claude_tool(s, antigravity_schema, work)
            } else {
                for_antigravity_tool(s, antigravity_schema, work)
            }
        });
        if cleaned == schema.raw() {
            continue;
        }
        if let Ok(updated) = gj::try_set_raw(&declaration, key, cleaned) {
            declaration = updated;
        }
    }
    declaration
}

/// `sanitizeAntigravityGenerationSchemas`: all schema edits of one generation config,
/// then one write of that config.
fn sanitize_generation_schemas(mut body: Vec<u8>, work: &mut SchemaWork) -> Vec<u8> {
    for container in GENERATION_CONTAINERS {
        let config = gj::get(&body, container);
        if !config.is_object() {
            continue;
        }
        let original = config.raw().to_vec();
        let mut cleaned = original.clone();
        for key in GENERATION_SCHEMA_KEYS {
            let schema = gj::get(&cleaned, key);
            if !schema.is_object() {
                continue;
            }
            let fixed = for_antigravity_response(schema.raw(), work);
            if fixed == schema.raw() {
                continue;
            }
            if let Ok(updated) = gj::try_set_raw(&cleaned, key, fixed) {
                cleaned = updated;
            }
        }
        if cleaned == original {
            continue;
        }
        if let Ok(updated) = gj::try_set_raw(&body, container, cleaned) {
            body = updated;
        }
    }
    body
}

/// `cleanNestedSchema`: the cleaner sees the schema under a `schema` key, as
/// whole-payload cleaning saw tool schemas, so its nested-only rules apply.
fn nested_clean(schema: &[u8], mut clean: impl FnMut(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let Ok(wrapped) = gj::try_set_raw(b"{}", "schema", schema) else {
        return clean(schema);
    };
    let cleaned = clean(&wrapped);
    let unwrapped = gj::get(&cleaned, "schema");
    if unwrapped.exists() {
        unwrapped.raw().to_vec()
    } else {
        clean(schema)
    }
}

// ---------------------------------------------------------------------------------------
