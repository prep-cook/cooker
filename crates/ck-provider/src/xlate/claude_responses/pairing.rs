//! Repair of the pairing between tool calls and their results.

use super::*;

pub(super) fn strip_trailing_thinking(messages: &mut Vec<Vec<u8>>) {
    let Some(last) = messages.last() else {
        return;
    };
    if !is_role(last, "assistant") {
        return;
    }
    let content = gj::get(last, "content");
    if !content.is_array() {
        return;
    }
    let parts = content.array();
    let mut end = parts.len();
    while end > 0
        && matches!(
            trim_space(&parts[end - 1].get("type").bytes()),
            b"thinking" | b"redacted_thinking"
        )
    {
        end -= 1;
    }
    if end == parts.len() {
        return;
    }
    if end == 0 {
        messages.pop();
        return;
    }
    let kept: Vec<Vec<u8>> = parts[..end].iter().map(|p| p.raw.to_vec()).collect();
    let mut msg = last.clone();
    set_content(&mut msg, &kept);
    *messages.last_mut().unwrap() = msg;
}

fn block_ids(content: &Res<'_>, kind: &str, key: &str) -> Vec<Vec<u8>> {
    let mut ids = vec![];
    content.each(|_, block| {
        if block.get("type").str() == kind {
            ids.push(block.get(key).bytes().into_owned());
        }
        true
    });
    ids
}

/// repairClaudeToolPairing: every tool_use gets a tool_result in the next user message
/// (synthesized as interrupted when missing), and tool_results without a matching
/// tool_use become text.
pub(super) fn repair_tool_pairing(mut messages: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut previous: HashSet<Vec<u8>> = HashSet::new();
    let mut out = Vec::with_capacity(messages.len() + 1);
    for i in 0..messages.len() {
        let mut msg = messages[i].clone();
        let role = gj::get(&msg, "role").bytes().into_owned();
        if role == b"user"
            && let Some(rebuilt) = normalize_tool_result_message(&msg, &previous)
        {
            msg = rebuilt;
            messages[i] = msg.clone();
        }
        out.push(msg.clone());
        previous.clear();
        if role != b"assistant" {
            continue;
        }
        let ids: Vec<Vec<u8>> = block_ids(&gj::get(&msg, "content"), "tool_use", "id")
            .into_iter()
            .filter(|id| !id.is_empty())
            .collect();
        previous.extend(ids.iter().cloned());
        if ids.is_empty() {
            continue;
        }
        let next_user = i + 1 < messages.len() && &*gj::get(&messages[i + 1], "role").bytes() == b"user";
        let answered: HashSet<Vec<u8>> = if next_user {
            block_ids(&gj::get(&messages[i + 1], "content"), "tool_result", "tool_use_id")
                .into_iter()
                .collect()
        } else {
            HashSet::new()
        };
        let mut synthesized: Vec<Vec<u8>> = vec![];
        for id in &ids {
            if answered.contains(id) {
                continue;
            }
            let mut part = br#"{"type":"tool_result","tool_use_id":"","is_error":true,"content":"Tool call was interrupted before any output was recorded."}"#.to_vec();
            gj::set_str(&mut part, "tool_use_id", id);
            synthesized.push(part);
        }
        if synthesized.is_empty() {
            continue;
        }
        let mut user = br#"{"role":"user","content":[]}"#.to_vec();
        if next_user {
            let next = gj::get(&messages[i + 1], "content");
            if next.is_array() {
                next.each(|_, block| {
                    synthesized.push(block.raw.to_vec());
                    true
                });
            } else if next.kind == Kind::String {
                synthesized.push(text_part(&next.s));
            }
            gj::set_raw(&mut user, "content", gj::join(&synthesized));
            messages[i + 1] = user;
        } else {
            gj::set_raw(&mut user, "content", gj::join(&synthesized));
            out.push(user);
        }
    }
    out
}

fn normalize_tool_result_message(msg: &[u8], answered: &HashSet<Vec<u8>>) -> Option<Vec<u8>> {
    let content = gj::get(msg, "content");
    if !content.is_array() {
        return None;
    }
    let (mut results, mut others) = (vec![], vec![]);
    let (mut seen_other, mut changed) = (false, false);
    content.each(|_, block| {
        if block.get("type").str() == "tool_result" {
            if !answered.contains(&*block.get("tool_use_id").bytes()) {
                changed = true;
                seen_other = true;
                let text = tool_result_text_parts(&block);
                if text.is_empty() {
                    others.push(EMPTY_RESULT.to_vec());
                } else {
                    others.extend(text);
                }
                return true;
            }
            results.push(block.raw.to_vec());
            changed |= seen_other;
            return true;
        }
        seen_other = true;
        others.push(block.raw.to_vec());
        true
    });
    if !changed {
        return None;
    }
    results.extend(others);
    let mut user = br#"{"role":"user","content":[]}"#.to_vec();
    gj::set_raw(&mut user, "content", gj::join(&results));
    Some(user)
}

fn tool_result_text_parts(block: &Res<'_>) -> Vec<Vec<u8>> {
    let content = block.get("content");
    if content.is_array() {
        let mut parts = vec![];
        content.each(|_, part| {
            let mut raw = part.raw.to_vec();
            if part.get("type").bytes().is_empty() {
                gj::set_str(&mut raw, "type", "text");
            }
            if visible(&raw) {
                parts.push(raw);
            }
            true
        });
        return parts;
    }
    let text = content.bytes();
    if trim_space(&text).is_empty() {
        return vec![];
    }
    vec![text_part(&text)]
}

// ---------------------------------------------------------------------------------------
// Responses input helpers (common/responses.go)

/// normalizeCodexAgentMessages: Codex `agent_message` items become user messages, with
/// encrypted parts turned into input text.
pub(super) fn normalize_codex_agent_messages(payload: &[u8]) -> Vec<u8> {
    let input = gj::get(payload, "input");
    if !input.is_array() {
        return payload.to_vec();
    }
    let mut updated = payload.to_vec();
    let mut changed = false;
    for (index, item) in input.array().iter().enumerate() {
        if trim_space(&item.get("type").bytes()) != b"agent_message" {
            continue;
        }
        let item_path = format!("input.{index}");
        let content = item.get("content");
        if content.is_array() {
            for (part_index, part) in content.array().iter().enumerate() {
                if trim_space(&part.get("type").bytes()) != b"encrypted_content" {
                    continue;
                }
                let enc = part.get("encrypted_content");
                if enc.kind != Kind::String {
                    continue;
                }
                let path = format!("{item_path}.content.{part_index}");
                if !gj::set_str(&mut updated, &format!("{path}.type"), "input_text")
                    || !gj::set_str(&mut updated, &format!("{path}.text"), &enc.s)
                    || !gj::delete(&mut updated, &format!("{path}.encrypted_content"))
                {
                    return payload.to_vec();
                }
            }
        }
        if !gj::set_str(&mut updated, &format!("{item_path}.role"), "user")
            || !gj::set_str(&mut updated, &format!("{item_path}.type"), "message")
        {
            return payload.to_vec();
        }
        changed = true;
    }
    if changed { updated } else { payload.to_vec() }
}
