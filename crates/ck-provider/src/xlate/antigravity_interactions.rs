// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/antigravity_interactions.rs
//! Interactions client, Antigravity upstream (internal/translator/antigravity/interactions):
//! ConvertInteractionsRequestToAntigravity, ConvertAntigravityResponseToInteractions and
//! its NonStream. The input steps convert exactly as for a Gemini upstream.

use std::collections::HashMap;

use crate::json::{self as gj, Kind, Res};
use crate::xlate::antigravity_gemini::rewrite_function_names;
use crate::xlate::antigravity_interactions_response::{go_stream, non_stream};
use crate::xlate::common::{go_lower, trim_space};
use crate::xlate::gemini_gemini::attach_default_safety_settings;
use crate::xlate::gemini_interactions::{
    copy_generation_config, copy_response_modalities, copy_system_instruction, first_existing, input_contents,
};
use crate::xlate::responses_tools::{map_sanitized_function_name, sanitized_function_name_map};
use crate::xlate::{Error, Registered};

pub static PAIR: Registered = registered!(
    Interactions -> Antigravity,
    request: |ctx, body| convert(ctx.model, body, ctx.stream),
    non_stream: non_stream,
    go_stream: go_stream,
    token_count: None,
);

pub(crate) const NAME_FIELDS: [&str; 2] = ["functionCall", "functionResponse"];

// ---------------------------------------------------------------------------------------
// Request

/// ConvertInteractionsRequestToAntigravity. Every edit Go makes lands under `request`, so
/// the request object is built on its own and spliced into the envelope: sjson edits of a
/// nested object produce the same bytes as edits of a standalone one. A user turn left
/// empty by an attachment Antigravity cannot carry is refused (f51624aa), as for Gemini.
fn convert(model: &str, raw: &[u8], stream: bool) -> Result<Vec<u8>, Error> {
    let root = gj::parse(raw);
    let names = sanitized_function_name_map(raw);
    let mut req = br#"{"contents":[]}"#.to_vec();
    if stream || root.get("stream").bool() {
        gj::set_bool(&mut req, "stream", true);
    }
    copy_system_instruction(&mut req, &root);
    copy_generation_config(&mut req, &root);
    copy_reasoning(&mut req, &root);
    copy_response_modalities(&mut req, &root);
    copy_tool_choice(&mut req, &root);
    let (items, refused) = input_contents(&root.get("input"));
    refused?;
    gj::set_items(&mut req, "contents", &items);
    copy_tools(&mut req, &root, &names);
    if gj::get(&req, "toolConfig.functionCallingConfig.mode").bytes().as_ref() == b"NONE" {
        gj::delete(&mut req, "tools");
    }
    rewrite_function_names(
        &mut req,
        &names,
        "contents",
        &NAME_FIELDS,
        &["toolConfig.functionCallingConfig.allowedFunctionNames"],
    );
    let req = attach_default_safety_settings(req, "safetySettings");
    let mut out = br#"{"project":"","request":{"contents":[]},"model":""}"#.to_vec();
    gj::set_str(&mut out, "model", model);
    gj::set_raw(&mut out, "request", req);
    Ok(out)
}

/// antigravityThinkingSummariesIncludeThoughts.
fn summary_includes_thoughts(summary: &Res<'_>) -> Option<bool> {
    if summary.kind != Kind::String {
        return None;
    }
    match go_lower(trim_space(&summary.s)).as_slice() {
        b"auto" => Some(true),
        b"none" => Some(false),
        _ => None,
    }
}

/// copyInteractionsReasoningToAntigravity: the effort (or thinking level) sets the
/// thinking amount; only an explicit summary selector sets includeThoughts.
fn copy_reasoning(req: &mut Vec<u8>, root: &Res<'_>) {
    let reasoning = root.get("reasoning");
    if !reasoning.exists() {
        return;
    }
    let mut effort = go_lower(trim_space(&reasoning.get("effort").bytes()));
    if effort.is_empty() {
        effort = go_lower(trim_space(&reasoning.get("thinking_level").bytes()));
    }
    if effort == b"auto" {
        gj::set_int(req, "generationConfig.thinkingConfig.thinkingBudget", -1);
    } else if !effort.is_empty() {
        gj::set_str(req, "generationConfig.thinkingConfig.thinkingLevel", &effort);
    }
    let summary = reasoning.get("summary");
    if summary.exists()
        && let Some(include) = summary_includes_thoughts(&summary)
    {
        gj::set_bool(req, "generationConfig.thinkingConfig.includeThoughts", include);
    }
}

/// copyInteractionsToolChoiceToAntigravity (allowed names are kept untrimmed).
fn copy_tool_choice(req: &mut Vec<u8>, root: &Res<'_>) {
    let choice = first_existing(
        root,
        &[
            "tool_choice",
            "generation_config.tool_choice",
            "generationConfig.toolChoice",
        ],
    );
    if !choice.exists() {
        return;
    }
    let mut allowed: Vec<Vec<u8>> = vec![];
    let mode = if choice.kind == Kind::String {
        match go_lower(trim_space(&choice.bytes())).as_slice() {
            b"none" => "NONE",
            b"auto" => "AUTO",
            b"required" | b"any" => "ANY",
            _ => "",
        }
    } else if choice.is_object() {
        let mut name_at = |path: &str| {
            let name = choice.get(path).bytes().into_owned();
            if !trim_space(&name).is_empty() {
                allowed.push(name);
            }
        };
        match go_lower(trim_space(&choice.get("type").bytes())).as_slice() {
            b"none" => "NONE",
            b"auto" => "AUTO",
            b"required" | b"any" => "ANY",
            b"function" => {
                name_at("function.name");
                "ANY"
            }
            b"tool" => {
                name_at("name");
                "ANY"
            }
            _ => "",
        }
    } else {
        ""
    };
    if mode.is_empty() {
        return;
    }
    gj::set_str(req, "toolConfig.functionCallingConfig.mode", mode);
    if !allowed.is_empty() {
        gj::set_strs(req, "toolConfig.functionCallingConfig.allowedFunctionNames", &allowed);
    }
}

/// antigravityFunctionDeclarationJSON: a named declaration (or its nested `function`)
/// with its request-specific name and a default object schema.
fn function_declaration(decl: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>) -> Option<Vec<u8>> {
    let nested = decl.get("function");
    let f = if nested.is_object() { nested } else { decl.clone() };
    let name = f.get("name").bytes();
    if trim_space(&name).is_empty() {
        return None;
    }
    let mut out = br#"{"name":"","parametersJsonSchema":{"type":"object","properties":{}}}"#.to_vec();
    gj::set_str(&mut out, "name", map_sanitized_function_name(names, &name));
    let description = f.get("description");
    if description.exists() {
        gj::set_str(&mut out, "description", description.bytes());
    }
    let params = first_existing(&f, &["parametersJsonSchema", "parameters"]);
    if params.exists() {
        gj::set_raw(&mut out, "parametersJsonSchema", &params.raw);
    }
    for key in ["response", "responseJsonSchema"] {
        let value = f.get(key);
        if value.exists() {
            gj::set_raw(&mut out, key, &value.raw);
        }
    }
    Some(out)
}

/// A built-in tool node: `{"<camel>":{}}` filled from the first object-valued spelling.
fn builtin_node(tool: &Res<'_>, camel: &str, spellings: [&str; 2]) -> Vec<u8> {
    let mut node = format!(r#"{{"{camel}":{{}}}}"#).into_bytes();
    if let Some(value) = spellings.iter().map(|k| tool.get(*k)).find(Res::is_object) {
        gj::set_raw(&mut node, camel, &value.raw);
    }
    node
}

/// copyInteractionsToolsToAntigravity: declarations (deduplicated, in one tool) followed
/// by built-in tools; other entries pass through with snake-case built-in keys renamed.
fn copy_tools(req: &mut Vec<u8>, root: &Res<'_>, names: &HashMap<Vec<u8>, Vec<u8>>) {
    if gj::get(req, "toolConfig.functionCallingConfig.mode").bytes().as_ref() == b"NONE" {
        gj::delete(req, "tools");
        return;
    }
    let tools = root.get("tools");
    if !tools.exists() {
        return;
    }
    if !tools.is_array() {
        gj::set_raw(req, "tools", &tools.raw);
        return;
    }
    let mut declarations = vec![];
    let mut others = vec![];
    tools.each(|_, tool| {
        for key in ["functionDeclarations", "function_declarations"] {
            let decls = tool.get(key);
            if decls.is_array() {
                decls.each(|_, decl| {
                    declarations.extend(function_declaration(&decl, names));
                    true
                });
                return true;
            }
        }
        if tool.get("type").bytes().as_ref() == b"function" || tool.get("name").exists() {
            declarations.extend(function_declaration(&tool, names));
            return true;
        }
        let kind = tool.get("type").bytes().into_owned();
        match kind.as_slice() {
            b"url_context" => others.push(builtin_node(&tool, "urlContext", ["url_context", "urlContext"])),
            b"code_execution" => others.push(builtin_node(
                &tool,
                "codeExecution",
                ["code_execution", "codeExecution"],
            )),
            b"google_search" | b"web_search" => {
                others.push(builtin_node(&tool, "googleSearch", ["google_search", "googleSearch"]))
            }
            _ => {
                let mut raw = tool.raw.to_vec();
                if kind.is_empty() {
                    for (from, to) in [
                        ("url_context", "urlContext"),
                        ("code_execution", "codeExecution"),
                        ("google_search", "googleSearch"),
                        ("web_search", "googleSearch"),
                    ] {
                        let value = tool.get(from);
                        if value.exists() {
                            gj::set_raw(&mut raw, to, &value.raw);
                            gj::delete(&mut raw, from);
                        }
                    }
                }
                others.push(raw);
            }
        }
        true
    });
    let deduplicated = crate::xlate::antigravity_chat::deduplicate_declarations(&gj::join(&declarations));
    let has_function = deduplicated.len() > 2;
    if has_function || !others.is_empty() {
        let mut items = vec![];
        if has_function {
            let mut node = br#"{"functionDeclarations":[]}"#.to_vec();
            gj::set_raw(&mut node, "functionDeclarations", &deduplicated);
            items.push(node);
        }
        items.extend(others);
        gj::set_raw(req, "tools", gj::join(&items));
    }
}
