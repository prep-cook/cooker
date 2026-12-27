//! Client `tool_search` items of Responses input as function calls and their outputs.

use super::*;

/// normalizeOpenAIResponsesToolSearchItems: replayed client tool_search calls and outputs
/// become the function_call / function_call_output pair the conversion already handles.
pub(super) fn normalize_tool_search_items<'a>(
    items: Vec<Res<'a>>,
    forward: &HashMap<Vec<u8>, Vec<u8>>,
) -> Vec<Res<'a>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.get("type").bytes().as_ref() {
            b"tool_search_call" => {
                if is_client_tool_search_item(&item) {
                    out.push(owned(&tool_search_call_as_function_call(&item, forward)));
                }
            }
            b"tool_search_output" => {
                if is_client_tool_search_item(&item) {
                    out.push(owned(&tool_search_output_as_function_call_output(&item, forward)));
                }
            }
            _ => out.push(item),
        }
    }
    out
}

fn tool_search_call_as_function_call(item: &Res<'_>, forward: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut call = br#"{"type":"function_call","name":"","call_id":"","arguments":"{}"}"#.to_vec();
    gj::set_str(&mut call, "name", client_tool_search_name(forward));
    gj::set_str(&mut call, "call_id", extract_call_id(item));
    for key in ["id", "status"] {
        let value = item.get(key);
        if value.exists() {
            gj::set_str(&mut call, key, value.bytes());
        }
    }
    let arguments = item.get("arguments");
    if arguments.kind == Kind::String {
        gj::set_str_no_html(&mut call, "arguments", &arguments.s);
    } else if arguments.is_object() || arguments.is_array() {
        gj::set_str_no_html(&mut call, "arguments", &arguments.raw);
    }
    call
}

fn tool_search_output_as_function_call_output(item: &Res<'_>, forward: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut output = br#"{"type":"function_call_output","name":"","call_id":"","output":""}"#.to_vec();
    gj::set_str(&mut output, "name", client_tool_search_name(forward));
    gj::set_str(&mut output, "call_id", extract_call_id(item));
    let id = item.get("id");
    if id.exists() {
        gj::set_str(&mut output, "id", id.bytes());
    }
    let mut summary = br#"{"status":"completed","tools":[]}"#.to_vec();
    let status = trimmed(item, "status");
    if !status.is_empty() {
        gj::set_str(&mut summary, "status", &status);
    }
    let error = item.get("error");
    if error.exists() && error.kind != Kind::Null {
        gj::set_raw(&mut summary, "error", &error.raw);
    }
    gj::set_strs(
        &mut summary,
        "tools",
        &discovered_tool_names(&item.get("tools"), forward),
    );
    gj::set_str_no_html(&mut output, "output", &summary);
    output
}

/// openAIResponsesDiscoveredToolNames: the Gemini names of the tools a search loaded, once each.
fn discovered_tool_names(tools: &Res<'_>, forward: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<Vec<u8>> {
    let mut names: Vec<Vec<u8>> = vec![];
    if !tools.is_array() {
        return names;
    }
    let mut seen: HashSet<Vec<u8>> = HashSet::new();
    let mut add = |name: &[u8]| {
        let name = trim_space(name);
        if name.is_empty() {
            return;
        }
        let mapped = map_sanitized_function_name(forward, name);
        if seen.insert(mapped.clone()) {
            names.push(mapped);
        }
    };
    let name_of = |tool: &Res<'_>| {
        let name = trimmed(tool, "name");
        if name.is_empty() {
            trimmed(tool, "function.name")
        } else {
            name
        }
    };
    tools.each(|_, tool| {
        match trimmed(&tool, "type").as_slice() {
            b"" | b"function" | b"custom" => add(&name_of(&tool)),
            b"namespace" => {
                let namespace = trimmed(&tool, "name");
                let mut children = tool.get("tools");
                if !children.is_array() {
                    children = tool.get("children");
                }
                children.each(|_, child| {
                    let child_name = name_of(&child);
                    if !child_name.is_empty() {
                        add(&qualify_namespace_name(&namespace, &child_name));
                    }
                    true
                });
            }
            _ => {}
        }
        true
    });
    names
}
