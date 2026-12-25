//! Tool call and image items of a Codex response.

use super::*;

pub(super) fn tool_arguments(item: &Res<'_>) -> Vec<u8> {
    if item.get("type").bytes().as_ref() == b"custom_tool_call" {
        return item.get("input").bytes().into_owned();
    }
    item.get("arguments").bytes().into_owned()
}

pub(super) fn is_tool_call(kind: &[u8]) -> bool {
    kind == b"function_call" || kind == b"custom_tool_call"
}

pub(super) fn has_x_search(body: &[u8]) -> bool {
    gj::get(body, "tools")
        .array()
        .iter()
        .any(|tool| tool.get("type").str() == "x_search")
        || gj::get(body, "search_parameters").exists()
}

pub(super) fn x_search_call(item: &Res<'_>, original: &[u8]) -> bool {
    item.get("namespace").str().is_empty()
        && matches!(
            item.get("name").str().as_ref(),
            "x_keyword_search" | "x_semantic_search" | "x_user_search" | "x_thread_fetch"
        )
        && (item.get("call_id").str().starts_with("xs_call")
            || (item.get("type").str() == "custom_tool_call" && !client_declared_tool(original, &item.get("name"))))
}

fn client_declared_tool(original: &[u8], name: &Res<'_>) -> bool {
    let mut declared = false;
    gj::get(original, "tools").each(|_, tool| {
        declared = ["name", "function.name", "custom.name"]
            .iter()
            .any(|field| tool.get(field).str() == name.str());
        !declared
    });
    declared
}

/// isOriginalCustomPatch: a custom call whose winning declaration is the apply_patch
/// custom tool, unless an ordinary function shares its name.
pub(super) fn is_custom_patch(original: &[u8], item: &Res<'_>) -> bool {
    if item.get("type").bytes().as_ref() != b"custom_tool_call" {
        return false;
    }
    let name = qualify_namespace_name(&item.get("namespace").bytes(), &item.get("name").bytes());
    let tools = gj::get(original, "tools");
    if tools.array().iter().any(|t| {
        t.get("type").bytes().as_ref() == b"function" && t.get("function.name").bytes().as_ref() == name.as_slice()
    }) {
        return false;
    }
    let root = gj::parse(original);
    let descriptors = tool_descriptors(&root, false);
    tool_winners(&descriptors)
        .get(&name)
        .is_some_and(|&w| apply_patch::is_custom_tool(&descriptors[w].tool))
}

pub(super) fn image_payload(index: usize, url: &[u8]) -> Vec<u8> {
    let mut payload = br#"{"type":"image_url","image_url":{"url":""}}"#.to_vec();
    gj::set_int(&mut payload, "index", index as i64);
    gj::set_str(&mut payload, "image_url.url", url);
    payload
}
