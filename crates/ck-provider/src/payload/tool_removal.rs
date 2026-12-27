//! Removing a tool type and its tool choice.

use super::*;

/// Removes `tool_type` from the request's `tools` and from the `tools` of every
/// `additional_tools` item of its `input`.
pub(super) fn remove_tool_type(mut payload: Vec<u8>, root: &str, tool_type: &str) -> Vec<u8> {
    let path = build_path(root, "tools");
    let tools = without_type(&json::get(&payload, &path), tool_type);
    if let Some(tools) = tools
        && let Ok(next) = json::try_set_raw(&payload, &path, tools)
    {
        payload = next;
    }
    let path = build_path(root, "input");
    let updated = rewrite_elements(&json::get(&payload, &path), |item| {
        if *item.get("type").str() != *"additional_tools" {
            return None;
        }
        let tools = without_type(&item.get("tools"), tool_type)?;
        json::try_set_raw(item.raw(), "tools", tools).ok()
    });
    match updated {
        Some(input) => json::try_set_raw(&payload, &path, input).unwrap_or(payload),
        None => payload,
    }
}

/// The tool array without `tool_type`, or `None` when it holds none.
fn without_type(tools: &Res<'_>, tool_type: &str) -> Option<Vec<u8>> {
    if !tools.is_array() {
        return None;
    }
    let items = tools.array();
    if !items.iter().any(|t| *t.get("type").str() == *tool_type) {
        return None;
    }
    let kept: Vec<&[u8]> = items
        .iter()
        .filter(|t| *t.get("type").str() != *tool_type)
        .map(Res::raw)
        .collect();
    let mut joined = vec![b'['];
    joined.extend(kept.join(&b','));
    joined.push(b']');
    Some(joined)
}

pub(super) fn remove_tool_choice(payload: &[u8], path: &str, tool_type: &str) -> Vec<u8> {
    let choice = json::get(payload, path);
    let delete = match choice.kind {
        Kind::String => choice.str().trim().go_eq_fold(tool_type),
        Kind::Json => {
            let kind = choice.get("type").str().trim().to_owned();
            kind.go_eq_fold(tool_type)
                || (kind.go_eq_fold("tool") && choice.get("name").str().trim().go_eq_fold(tool_type))
        }
        _ => false,
    };
    if delete {
        json::try_delete(payload, path).unwrap_or_else(|_| payload.to_vec())
    } else {
        payload.to_vec()
    }
}
