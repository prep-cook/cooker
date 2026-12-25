//! Web search and hosted tool choice.

use super::*;

/// `ensureXAINativeXSearchTool`.
pub(super) fn ensure_native_x_search_tool(mut body: Vec<u8>) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    if !response::request_has_native_x_search(&body) {
        if gj::get(&body, "tools").is_array() {
            gj::set_raw(&mut body, "tools.-1", X_SEARCH_TOOL);
        } else {
            gj::set_raw(&mut body, "tools", format!("[{X_SEARCH_TOOL}]"));
        }
    }
    let choice = gj::get(&body, "tool_choice");
    if !choice.is_object() || &*choice.get("type").bytes() != b"allowed_tools" {
        return body;
    }
    let allowed = choice.get("tools");
    if !allowed.is_array() {
        gj::set_raw(&mut body, "tool_choice.tools", format!("[{X_SEARCH_TOOL}]"));
        return body;
    }
    if allowed.array().iter().any(|t| text(&t.get("type")) == X_SEARCH) {
        return body;
    }
    gj::set_raw(&mut body, "tool_choice.tools.-1", X_SEARCH_TOOL);
    body
}

/// `xaiHasClientWebSearchFunction`.
pub(super) fn has_client_web_search_function(body: &[u8], refs: &NamespaceRefs) -> bool {
    if !gj::valid(body) {
        return false;
    }
    gj::get(body, "tools").array().iter().any(|tool| {
        let t = text(&tool.get("type"));
        (t == FUNCTION || t == CUSTOM) && text(&tool.get("name")) == WEB_SEARCH && !refs.contains_key(WEB_SEARCH)
    }) && gj::get(body, "tools").is_array()
}

/// `xaiBodyHasToolNamed`.
fn body_has_tool_named(body: &[u8], name: &str) -> bool {
    let tools = gj::get(body, "tools");
    if tools.is_array() {
        for tool in tools.array() {
            if text(&tool.get("name")) == name {
                return true;
            }
            let nested = tool.get("tools");
            if nested.is_array() && nested.array().iter().any(|c| text(&c.get("name")) == name) {
                return true;
            }
        }
    }
    let input = gj::get(body, "input");
    input.is_array() && input.array().iter().any(|i| text(&i.get("name")) == name)
}

/// `xaiResolveClientWebSearchAlias`.
pub(super) fn resolve_web_search_alias(body: &[u8]) -> String {
    if !body_has_tool_named(body, CLIENT_WEB_SEARCH_ALIAS) {
        return CLIENT_WEB_SEARCH_ALIAS.into();
    }
    (1..)
        .map(|i| format!("{CLIENT_WEB_SEARCH_ALIAS}_{i}"))
        .find(|candidate| !body_has_tool_named(body, candidate))
        .expect("an unused alias")
}

/// `aliasXAIClientWebSearchInput`.
pub(super) fn alias_web_search_input(mut body: Vec<u8>, alias: &str, refs: &NamespaceRefs) -> Vec<u8> {
    if !gj::valid(&body) || alias.is_empty() || refs.contains_key(WEB_SEARCH) {
        return body;
    }
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let targets: Vec<usize> = input
        .array()
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            matches!(
                text(&item.get("type")).as_str(),
                "function_call" | "custom_tool_call" | "function_call_output"
            ) && text(&item.get("name")) == WEB_SEARCH
                && text(&item.get("namespace")).is_empty()
        })
        .map(|(i, _)| i)
        .collect();
    for i in targets {
        gj::set_str(&mut body, &format!("input.{i}.name"), alias);
    }
    body
}

/// `aliasXAIClientWebSearchFunction`: a client function named `web_search` is renamed
/// so xAI does not run its hosted search instead.
pub(super) fn alias_web_search_function(mut body: Vec<u8>, alias: &str, refs: &NamespaceRefs) -> Vec<u8> {
    if !gj::valid(&body) || alias.is_empty() {
        return body;
    }
    let namespace_web_search = refs.contains_key(WEB_SEARCH);
    let tools = gj::get(&body, "tools");
    if tools.is_array() {
        let targets: Vec<usize> = tools
            .array()
            .iter()
            .enumerate()
            .filter(|(_, tool)| {
                let t = text(&tool.get("type"));
                (t == FUNCTION || t == CUSTOM) && text(&tool.get("name")) == WEB_SEARCH && !namespace_web_search
            })
            .map(|(i, _)| i)
            .collect();
        for i in targets {
            gj::set_str(&mut body, &format!("tools.{i}.name"), alias);
        }
    }
    let choice = gj::get(&body, "tool_choice").into_owned();
    if choice.is_object() {
        let function_name = choice.get("function.name");
        if function_name.exists()
            && text(&function_name) == WEB_SEARCH
            && text(&choice.get("function.namespace")).is_empty()
            && !namespace_web_search
        {
            gj::set_str(&mut body, "tool_choice.function.name", alias);
        }
        let name = choice.get("name");
        if name.exists() && text(&name) == WEB_SEARCH && text(&choice.get("namespace")).is_empty() {
            let t = text(&choice.get("type"));
            if (t == FUNCTION || t == "tool") && !namespace_web_search {
                gj::set_str(&mut body, "tool_choice.name", alias);
            }
        }
        let allowed = choice.get("tools");
        if allowed.is_array() {
            for (i, tool) in allowed.array().iter().enumerate() {
                if !text(&tool.get("namespace")).is_empty() || namespace_web_search {
                    continue;
                }
                let (t, n) = (text(&tool.get("type")), text(&tool.get("name")));
                if n == WEB_SEARCH && ((t == FUNCTION || t == "tool") || t != WEB_SEARCH) {
                    gj::set_str(&mut body, &format!("tool_choice.tools.{i}.name"), alias);
                }
            }
        }
    }
    alias_web_search_input(body, alias, refs)
}

/// `normalizeXAIForcedHostedToolChoice`: a forced hosted tool (web_search or
/// image_generation) becomes `"required"` with only that tool left.
pub(super) fn normalize_forced_hosted_tool_choice(body: Vec<u8>, tool_type: &str) -> Vec<u8> {
    let choice = gj::get(&body, "tool_choice").into_owned();
    if !choice.is_object() {
        return body;
    }
    let choice_type = text(&choice.get("type"));
    if choice_type == tool_type {
        let body = keep_only_hosted_tools(body, tool_type);
        return set_tool_choice_string(body, "required");
    }
    if choice_type != "allowed_tools" {
        return body;
    }
    let allowed = choice.get("tools");
    if !allowed.is_array() {
        return body;
    }
    let all = allowed.array();
    let filtered: Vec<Vec<u8>> = all
        .iter()
        .filter(|t| text(&t.get("type")) != tool_type)
        .map(|t| t.raw().to_vec())
        .collect();
    if filtered.len() == all.len() {
        return body;
    }
    if filtered.is_empty() {
        let mode = text(&choice.get("mode"));
        let mode = if mode == "auto" { "auto" } else { "required" };
        let body = keep_only_hosted_tools(body, tool_type);
        return set_tool_choice_string(body, mode);
    }
    gj::try_set_raw(&body, "tool_choice.tools", gj::join(&filtered)).unwrap_or(body)
}

fn keep_only_hosted_tools(body: Vec<u8>, tool_type: &str) -> Vec<u8> {
    let tools = gj::get(&body, "tools");
    if !tools.is_array() {
        return body;
    }
    let all = tools.array();
    let kept: Vec<Vec<u8>> = all
        .iter()
        .filter(|t| text(&t.get("type")) == tool_type)
        .map(|t| t.raw().to_vec())
        .collect();
    if kept.is_empty() || kept.len() == all.len() {
        return body;
    }
    gj::try_set_raw(&body, "tools", gj::join(&kept)).unwrap_or(body)
}

fn set_tool_choice_string(body: Vec<u8>, value: &str) -> Vec<u8> {
    gj::try_set_str(&body, "tool_choice", value).unwrap_or(body)
}

/// `xaiToolChoiceRequiresHostedToolOnly`.
fn requires_hosted_tool_only(body: &[u8], tool_type: &str) -> bool {
    let choice = gj::get(body, "tool_choice");
    if choice.kind != Kind::String || !matches!(&*choice.str(), "required" | "auto") {
        return false;
    }
    let tools = gj::get(body, "tools");
    let all = tools.array();
    tools.is_array() && !all.is_empty() && all.iter().all(|t| text(&t.get("type")) == tool_type)
}

pub(super) fn requires_hosted_tool_only_any(body: &[u8]) -> bool {
    requires_hosted_tool_only(body, IMAGE_GENERATION) || requires_hosted_tool_only(body, WEB_SEARCH)
}

/// `xaiToolChoiceKey`: host tools by type, function tools by type and name.
type ChoiceKey = (String, String);

fn choice_key(r: &Res<'_>) -> Option<ChoiceKey> {
    let t = text(&r.get("type"));
    if t.is_empty() {
        return None;
    }
    let name = if t == FUNCTION || t == CUSTOM {
        let n = text(&r.get("name"));
        if n.is_empty() {
            return None;
        }
        n
    } else {
        String::new()
    };
    Some((t, name))
}

fn available_choice_keys(body: &[u8]) -> HashSet<ChoiceKey> {
    let mut keys = HashSet::new();
    let mut collect = |tools: &Res<'_>| {
        if tools.is_array() {
            keys.extend(tools.array().iter().filter_map(choice_key));
        }
    };
    collect(&gj::get(body, "tools"));
    let input = gj::get(body, "input");
    if input.is_array() {
        for item in input.array() {
            if &*item.get("type").bytes() == b"additional_tools" {
                collect(&item.get("tools"));
            }
        }
    }
    keys
}

/// `pruneXAIOrphanedToolChoice`: choices naming tools that normalization removed.
pub(super) fn prune_orphaned_tool_choice(mut body: Vec<u8>) -> Vec<u8> {
    if !gj::valid(&body) {
        return body;
    }
    let choice = gj::get(&body, "tool_choice").into_owned();
    if !choice.exists() {
        return body;
    }
    let available = available_choice_keys(&body);
    if choice.kind == Kind::String || !choice.is_object() {
        return body;
    }
    match text(&choice.get("type")).as_str() {
        "allowed_tools" => {
            let allowed = gj::get(&body, "tool_choice.tools").into_owned();
            if !allowed.is_array() {
                gj::delete(&mut body, "tool_choice");
                return body;
            }
            let all = allowed.array();
            let kept: Vec<Vec<u8>> = all
                .iter()
                .filter(|t| choice_key(t).is_some_and(|k| available.contains(&k)))
                .map(|t| t.raw().to_vec())
                .collect();
            if kept.len() == all.len() {
                return body;
            }
            if kept.is_empty() {
                gj::delete(&mut body, "tool_choice");
            } else {
                gj::set_raw(&mut body, "tool_choice.tools", gj::join(&kept));
            }
            body
        }
        "" => body,
        _ => {
            if !choice_key(&choice).is_some_and(|k| available.contains(&k)) {
                gj::delete(&mut body, "tool_choice");
            }
            body
        }
    }
}
