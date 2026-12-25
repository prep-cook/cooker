//! Removing a tool type and its tool choice.

use super::*;

pub(super) fn remove_tool_type(payload: &[u8], tools_path: &str, tool_type: &str) -> Vec<u8> {
    let tools = json::get(payload, tools_path);
    if !tools.is_array() {
        return payload.to_vec();
    }
    let items = tools.array();
    if !items.iter().any(|t| *t.get("type").str() == *tool_type) {
        return payload.to_vec();
    }
    let kept: Vec<&[u8]> = items
        .iter()
        .filter(|t| *t.get("type").str() != *tool_type)
        .map(Res::raw)
        .collect();
    let mut joined = vec![b'['];
    joined.extend(kept.join(&b','));
    joined.push(b']');
    json::try_set_raw(payload, tools_path, joined).unwrap_or_else(|_| payload.to_vec())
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
