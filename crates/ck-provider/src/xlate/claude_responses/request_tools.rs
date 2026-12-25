//! The request's `tools` and `tool_choice`.

use super::*;

/// The Claude `tools`, and the names a `tool_choice` may select.
pub(super) fn claude_tools(
    descriptors: &[Descriptor<'_>],
    winners: &HashMap<Vec<u8>, usize>,
    names: &ToolNames,
    native: bool,
) -> (Vec<Vec<u8>>, HashSet<Vec<u8>>) {
    let mut included: HashSet<Vec<u8>> = HashSet::new();
    let mut tools = vec![];
    // The deferred anchor goes between declared and discovered tools, so each
    // discovery only appends to tools[].
    let mut anchor_index = None;
    for d in descriptors {
        if winners.get(&d.name) != Some(&d.order) {
            continue;
        }
        let Some(mut tool) = descriptor_to_claude(d, &names.claude_name(&d.name)) else {
            continue;
        };
        if native && d.priority == DISCOVERED {
            anchor_index.get_or_insert(tools.len());
            // Anthropic rejects cache_control on deferred tools.
            gj::delete(&mut tool, "cache_control");
            gj::set_bool(&mut tool, "defer_loading", true);
        }
        let name = gj::get(&tool, "name").bytes().into_owned();
        if !name.is_empty() {
            included.insert(d.name.clone());
            included.insert(name);
        }
        tools.push(tool);
    }
    if native && !tools.iter().any(|t| gj::get(t, "name").str() == DEFERRED_ANCHOR_NAME) {
        let at = anchor_index.unwrap_or(tools.len());
        tools.insert(at, DEFERRED_ANCHOR.to_vec());
    }
    (tools, included)
}

pub(super) fn set_tool_choice(
    out: &mut Vec<u8>,
    choice: &Res<'_>,
    names: &ToolNames,
    name_map: &HashMap<Vec<u8>, Vec<u8>>,
    included: &HashSet<Vec<u8>>,
) {
    match choice.kind {
        Kind::String => match &*choice.s {
            b"auto" => {
                gj::set_raw(out, "tool_choice", r#"{"type":"auto"}"#);
            }
            b"required" if !included.is_empty() => {
                gj::set_raw(out, "tool_choice", r#"{"type":"any"}"#);
            }
            _ => {}
        },
        Kind::Json if matches!(&*choice.get("type").bytes(), b"function" | b"custom") => {
            let first = |paths: &[&str]| {
                paths
                    .iter()
                    .map(|p| choice.get(p).bytes().into_owned())
                    .find(|v| !v.is_empty())
                    .unwrap_or_default()
            };
            let mut name = first(&["function.name", "custom.name", "name"]);
            let namespace = first(&["namespace", "function.namespace", "custom.namespace"]);
            if !namespace.is_empty() {
                name = qualify_namespace_name(&namespace, &name);
            }
            if let Some(mapped) = name_map.get(&name).filter(|m| !m.is_empty()) {
                name = mapped.clone();
            }
            if included.contains(&name) {
                let mut c = br#"{"name":"","type":"tool"}"#.to_vec();
                gj::set_str(&mut c, "name", names.claude_name(&name));
                gj::set_raw(out, "tool_choice", c);
            }
        }
        _ => {}
    }
}
