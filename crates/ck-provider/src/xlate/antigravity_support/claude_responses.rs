// Source: moved from crates/ck-provider/src/xlate/claude_responses.rs (prep-cook/cooker 546ca49d crates/ck-translate/src/claude_responses.rs)
//! The items of `claude_responses` the Antigravity pairs reach (owner ruling 68-70: Antigravity keeps
//! its pair conversions as adapter internals; the other pair files go in step 2b).

use crate::json::{self as gj, Res};
use crate::xlate::common::trim_space;
use std::collections::HashMap;

/// common.ExtractResponsesCallID.
pub(crate) fn extract_call_id(node: &Res<'_>) -> Vec<u8> {
    for key in ["call_id", "tool_call_id", "callId"] {
        let id = trim_space(&node.get(key).bytes()).to_vec();
        if !id.is_empty() {
            return id;
        }
    }
    let id = trim_space(&node.get("id").bytes()).to_vec();
    if id.starts_with(b"fco_") { vec![] } else { id }
}

fn is_output_type(item: &Res<'_>) -> bool {
    matches!(
        &*item.get("type").bytes(),
        b"function_call_output" | b"custom_tool_call_output"
    )
}

/// common.NormalizeResponsesToolCallOutputs: assigns call IDs to outputs that lack one,
/// matching pending calls by explicit ID, then by name, then in order.
pub(crate) fn normalize_tool_call_outputs<'a>(items: Vec<Res<'a>>) -> Vec<Res<'a>> {
    let mut normalized = items.clone();
    let mut explicit: HashMap<Vec<u8>, i64> = HashMap::new();
    for item in &items {
        if is_output_type(item) {
            let id = extract_call_id(item);
            if !id.is_empty() {
                *explicit.entry(id).or_default() += 1;
            }
        }
    }
    let mut pending: Vec<Vec<u8>> = vec![];
    let mut pending_names: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    let mut i = 0;
    while i < normalized.len() {
        let item = normalized[i].clone();
        match &*item.get("type").bytes() {
            b"function_call" | b"custom_tool_call" => {
                let id = extract_call_id(&item);
                if !id.is_empty() {
                    pending_names.insert(id.clone(), item.get("name").bytes().into_owned());
                    pending.push(id);
                }
                i += 1;
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                let start = i;
                while i < normalized.len() && is_output_type(&normalized[i]) {
                    i += 1;
                }
                if pending.is_empty() {
                    continue;
                }
                let outputs: Vec<Res<'a>> = normalized[start..i].to_vec();
                let mut used = vec![false; outputs.len()];
                let mut matched: Vec<Option<usize>> = vec![None; pending.len()];
                for (p, id) in pending.iter().enumerate() {
                    if let Some(o) = (0..outputs.len()).find(|&o| !used[o] && extract_call_id(&outputs[o]) == *id) {
                        used[o] = true;
                        matched[p] = Some(o);
                        *explicit.entry(id.clone()).or_default() -= 1;
                    }
                }
                let unmatched_name = |o: &Res<'a>| trim_space(&o.get("name").bytes()).to_vec();
                for (p, id) in pending.iter().enumerate() {
                    if matched[p].is_some() || explicit.get(id).copied().unwrap_or(0) > 0 {
                        continue;
                    }
                    let expected = pending_names.get(id).cloned().unwrap_or_default();
                    if expected.is_empty() {
                        continue;
                    }
                    if let Some(o) = (0..outputs.len()).find(|&o| {
                        !used[o] && extract_call_id(&outputs[o]).is_empty() && {
                            let name = unmatched_name(&outputs[o]);
                            !name.is_empty() && name == expected
                        }
                    }) {
                        used[o] = true;
                        matched[p] = Some(o);
                    }
                }
                for (p, id) in pending.iter().enumerate() {
                    if matched[p].is_some() || explicit.get(id).copied().unwrap_or(0) > 0 {
                        continue;
                    }
                    let expected = pending_names.get(id).cloned().unwrap_or_default();
                    if let Some(o) = (0..outputs.len()).find(|&o| {
                        !used[o] && extract_call_id(&outputs[o]).is_empty() && {
                            let name = unmatched_name(&outputs[o]);
                            name.is_empty() || expected.is_empty() || name == expected
                        }
                    }) {
                        used[o] = true;
                        matched[p] = Some(o);
                    }
                }
                let mut remaining = vec![];
                for (p, id) in pending.iter().enumerate() {
                    let Some(o) = matched[p] else {
                        remaining.push(id.clone());
                        continue;
                    };
                    if *outputs[o].get("call_id").bytes() != **id {
                        let mut raw = outputs[o].raw.to_vec();
                        gj::set_str(&mut raw, "call_id", id);
                        normalized[start + o] = gj::parse(&raw).into_owned();
                    }
                }
                pending = remaining;
            }
            _ => i += 1,
        }
    }
    normalized
}

/// util.QualifyResponsesNamespaceToolName.
pub(crate) fn qualify_namespace_name(namespace: &[u8], child: &[u8]) -> Vec<u8> {
    let child = trim_space(child);
    let namespace = trim_space(namespace);
    if child.is_empty() || namespace.is_empty() || child.starts_with(b"mcp__") {
        return child.to_vec();
    }
    let mut prefixed = namespace.to_vec();
    prefixed.extend_from_slice(b"__");
    if child == namespace || child.starts_with(&prefixed) {
        return child.to_vec();
    }
    if namespace.ends_with(b"__") {
        return [namespace, child].concat();
    }
    [&prefixed[..], child].concat()
}
