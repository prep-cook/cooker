//! The `tools`, `tool_choice` and `parallel_tool_calls` of a Chat Completions request.

use super::*;
use crate::gemini_schema::{SchemaWork, for_gemini_json_schema};
use std::collections::HashSet;

const MODE: &str = "toolConfig.functionCallingConfig.mode";
const ALLOWED: &str = "toolConfig.functionCallingConfig.allowedFunctionNames";

pub(super) fn apply_tools(out: &mut Vec<u8>, raw: &[u8]) {
    let choice = gj::get(raw, "tool_choice");
    let allowed = allowed_tools(&choice);

    let mut declared: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut sanitized_counts: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut declarations: Vec<Vec<u8>> = vec![];
    let mut has_strict = false;
    let mut work = SchemaWork::default();
    let tools = gj::get(raw, "tools");
    let tool_list = tools.array();
    if tools.is_array() && !tool_list.is_empty() {
        let mut search = vec![];
        let mut code = vec![];
        let mut url = vec![];
        for t in &tool_list {
            if t.get("type").bytes().as_ref() == b"function" {
                let f = t.get("function");
                if f.is_object() {
                    let name = f.get("name");
                    let original = name.bytes().into_owned();
                    if allowed.as_ref().is_some_and(|(names, _)| !names.contains(&original)) {
                        continue;
                    }
                    let sanitized = sanitize_function_name(&original);
                    *sanitized_counts.entry(sanitized.clone()).or_default() += 1;
                    declared.insert(original.clone(), sanitized.clone());
                    let Some((decl, strict)) = tool_declaration(t, &f, &original, &sanitized, &mut work) else {
                        continue;
                    };
                    has_strict |= strict;
                    declarations.push(decl);
                }
            }
            builtin_tools(t, &mut search, &mut code, &mut url);
        }
        set_tool_list(out, &declarations, [search, code, url]);
    }

    if sanitized_counts.values().any(|&c| c > 1) {
        gj::set_str(out, MODE, "NONE");
    } else if let Some((_, mode)) = &allowed {
        set_allowed_mode(out, mode, &declarations, has_strict);
    } else if choice.exists() && choice.kind != Kind::Null {
        set_choice_mode(out, &choice, &declared, &sanitized_counts, has_strict);
    } else if has_strict && !declarations.is_empty() {
        gj::set_str(out, MODE, "VALIDATED");
    }

    if gj::get(raw, "parallel_tool_calls").kind == Kind::False {
        gj::set_str(out, MODE, "NONE");
        gj::delete(out, ALLOWED);
    }
}

/// The names and mode of an `allowed_tools` choice; `None` for any other choice.
fn allowed_tools(choice: &Res<'_>) -> Option<(HashSet<Vec<u8>>, Vec<u8>)> {
    if !choice.is_object() || choice.get("type").bytes().as_ref() != b"allowed_tools" {
        return None;
    }
    let mut allowed: HashSet<Vec<u8>> = HashSet::new();
    let mut allowed_mode = b"auto".to_vec();
    let mut list = choice.get("allowed_tools.tools").array();
    if list.is_empty() {
        list = choice.get("tools").array();
    }
    for t in list {
        let mut name = trim_space(&t.get("function.name").bytes()).to_vec();
        if name.is_empty() {
            name = trim_space(&t.get("name").bytes()).to_vec();
        }
        if !name.is_empty() {
            allowed.insert(name);
        }
    }
    let mut mode = go_lower(trim_space(&choice.get("allowed_tools.mode").bytes()));
    if mode.is_empty() {
        mode = go_lower(trim_space(&choice.get("mode").bytes()));
    }
    if !mode.is_empty() {
        allowed_mode = mode;
    }
    Some((allowed, allowed_mode))
}

/// A function tool as a declaration and whether it is `strict`; `None` when the function
/// gives no declaration.
fn tool_declaration(
    t: &Res<'_>,
    f: &Res<'_>,
    original: &[u8],
    sanitized: &[u8],
    work: &mut SchemaWork,
) -> Option<(Vec<u8>, bool)> {
    let mut decl = function_declaration(f)?;
    if f.get("name").kind != Kind::String || sanitized != original {
        gj::set_str(&mut decl, "name", sanitized);
    }
    let params = gj::get(&decl, "parametersJsonSchema").into_owned();
    if params.exists() {
        let cleaned = for_gemini_json_schema(&params.raw, work);
        if cleaned != *params.raw {
            gj::set_raw(&mut decl, "parametersJsonSchema", cleaned);
        }
    }
    let mut strict = gj::get(&decl, "strict").into_owned();
    let decl_has_strict = strict.exists();
    if !strict.exists() {
        strict = f.get("strict").into_owned();
        if !strict.exists() {
            strict = t.get("strict").into_owned();
        }
    }
    if strict.exists() && decl_has_strict {
        gj::delete(&mut decl, "strict");
    }
    Some((decl, strict.exists() && strict.kind == Kind::True))
}

fn builtin_tools(t: &Res<'_>, search: &mut Vec<Vec<u8>>, code: &mut Vec<Vec<u8>>, url: &mut Vec<Vec<u8>>) {
    for (key, wrapper, nodes) in [
        ("google_search", "googleSearch", search),
        ("code_execution", "codeExecution", code),
        ("url_context", "urlContext", url),
    ] {
        let v = t.get(key);
        if v.exists() {
            let mut node = b"{}".to_vec();
            gj::set_raw(&mut node, wrapper, &v.raw);
            nodes.push(node);
        }
    }
}

/// `tools`: the function declarations first, then the built-in tools by kind.
fn set_tool_list(out: &mut Vec<u8>, declarations: &[Vec<u8>], builtin: [Vec<Vec<u8>>; 3]) {
    if !declarations.is_empty() || builtin.iter().any(|nodes| !nodes.is_empty()) {
        let mut items = vec![];
        if !declarations.is_empty() {
            let mut node = br#"{"functionDeclarations":[]}"#.to_vec();
            gj::set_raw(&mut node, "functionDeclarations", gj::join(declarations));
            items.push(node);
        }
        items.extend(builtin.into_iter().flatten());
        gj::set_raw(out, "tools", gj::join(&items));
    }
}

fn set_allowed_mode(out: &mut Vec<u8>, allowed_mode: &[u8], declarations: &[Vec<u8>], has_strict: bool) {
    if declarations.is_empty() {
        gj::set_str(out, MODE, "NONE");
    } else if allowed_mode == b"required" || allowed_mode == b"any" {
        gj::set_str(out, MODE, "ANY");
        let names: Vec<Vec<u8>> = declarations
            .iter()
            .map(|d| gj::get(d, "name").bytes().into_owned())
            .collect();
        gj::set_strs(out, ALLOWED, &names);
    } else {
        gj::set_str(out, MODE, if has_strict { "VALIDATED" } else { "AUTO" });
    }
}

fn set_choice_mode(
    out: &mut Vec<u8>,
    choice: &Res<'_>,
    declared: &HashMap<Vec<u8>, Vec<u8>>,
    sanitized_counts: &HashMap<Vec<u8>, usize>,
    has_strict: bool,
) {
    let kind = if choice.kind == Kind::String {
        go_lower(trim_space(&choice.s))
    } else if choice.is_object() {
        go_lower(trim_space(&choice.get("type").bytes()))
    } else {
        vec![]
    };
    match kind.as_slice() {
        b"auto" => gj::set_str(out, MODE, if has_strict { "VALIDATED" } else { "AUTO" }),
        b"none" => gj::set_str(out, MODE, "NONE"),
        b"required" | b"any" => gj::set_str(out, MODE, "ANY"),
        b"function" | b"tool" => {
            let mut name = trim_space(&choice.get("function.name").bytes()).to_vec();
            if name.is_empty() {
                name = trim_space(&choice.get("name").bytes()).to_vec();
            }
            match declared.get(&name) {
                Some(sanitized) if sanitized_counts.get(sanitized) == Some(&1) => {
                    gj::set_str(out, MODE, "ANY");
                    gj::set_strs(out, ALLOWED, std::slice::from_ref(sanitized))
                }
                _ => gj::set_str(out, MODE, "NONE"),
            }
        }
        _ => gj::set_str(out, MODE, "NONE"),
    };
}
