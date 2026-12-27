//! Alignment of tool results with their calls.

use super::*;
use std::collections::VecDeque;

/// common.AlignClaudeToolResults: when a user turn answers exactly the pending tool uses,
/// its tool_result parts are reordered (in their own slots) to follow the tool_use order.
pub fn align_claude_tool_results<'a>(parts: Vec<Res<'a>>, tool_use_ids: &[Vec<u8>]) -> Vec<Res<'a>> {
    if tool_use_ids.is_empty() {
        return parts;
    }
    let slots: Vec<usize> = (0..parts.len())
        .filter(|&i| parts[i].get("type").bytes().as_ref() == b"tool_result")
        .collect();
    if slots.len() != tool_use_ids.len() {
        return parts;
    }
    // The slots of each ID in part order; repeated IDs take them in turn.
    let mut by_id: HashMap<_, VecDeque<usize>> = HashMap::new();
    for &slot in &slots {
        let id = parts[slot].get("tool_use_id").bytes();
        by_id.entry(id).or_default().push_back(slot);
    }
    let mut order = Vec::with_capacity(slots.len());
    for id in tool_use_ids {
        let found = by_id.get_mut(id.as_slice()).and_then(VecDeque::pop_front);
        let Some(slot) = found.filter(|_| !id.is_empty()) else {
            return parts;
        };
        order.push(slot);
    }
    let mut out = parts.clone();
    for (slot, from) in slots.iter().zip(order) {
        out[*slot] = parts[from].clone();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_results_follow_their_calls() {
        const CALLS: usize = 40_000;
        let ids: Vec<Vec<u8>> = (0..CALLS).map(|i| format!("t{i}").into_bytes()).collect();
        let results: Vec<String> = (0..CALLS)
            .rev()
            .map(|i| format!(r#"{{"type":"tool_result","tool_use_id":"t{i}"}}"#))
            .collect();
        let raw = format!("[{}]", results.join(","));
        let aligned = align_claude_tool_results(gj::parse(raw.as_bytes()).array(), &ids);
        assert_eq!(aligned.len(), CALLS);
        let follows = |(part, id): (&Res<'_>, &Vec<u8>)| part.get("tool_use_id").bytes().as_ref() == id.as_slice();
        assert!(aligned.iter().zip(&ids).all(follows));
    }
}
