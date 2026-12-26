//! Merging cached turns into the request input.

use super::*;

#[derive(Default)]
struct Turn {
    marked: bool,
    assistant_fingerprint: String,
    request_fingerprint: String,
    call_ids: Vec<String>,
    items: Vec<Vec<u8>>,
}

/// `splitCodexReasoningReplayTurns`.
fn split_turns(items: &[Vec<u8>]) -> Vec<Turn> {
    let mut turns = Vec::new();
    let mut current = Turn::default();
    for item in items {
        let r = gj::parse(item);
        if field(&r, "type") == TURN_TYPE {
            if !current.items.is_empty() {
                turns.push(std::mem::take(&mut current));
            }
            current = Turn {
                marked: true,
                assistant_fingerprint: field(&r, "assistant_fingerprint"),
                request_fingerprint: field(&r, "request_fingerprint"),
                ..Turn::default()
            };
            let ids = r.get("call_ids");
            if ids.is_array() {
                current.call_ids = ids.array().iter().map(text).filter(|s| !s.is_empty()).collect();
            }
            continue;
        }
        current.items.push(item.clone());
    }
    if !current.items.is_empty() {
        turns.push(current);
    }
    turns
}

/// `insertCodexReasoningReplayTurns`.
pub(super) fn insert_turns(body: &[u8], replay: &[Vec<u8>]) -> Option<Vec<u8>> {
    let input = gj::get(body, "input");
    if !input.is_array() || replay.is_empty() {
        return None;
    }
    let inputs = input.array();
    let mut insertions: HashMap<usize, Vec<Vec<u8>>> = HashMap::new();
    let mut used: HashSet<usize> = HashSet::new();
    let mut prefixes = Prefixes::new(&inputs);
    let mut fallback_end = inputs.len() as isize - 1;
    let mut inserted = false;
    for turn in split_turns(replay).iter().rev() {
        if turn.items.is_empty() {
            continue;
        }
        let (index, items) = if turn.marked {
            let Some(anchor) = anchor_index(&inputs, turn, fallback_end, &used, &mut prefixes) else {
                continue;
            };
            used.insert(anchor);
            if turn.request_fingerprint.is_empty() {
                fallback_end = anchor as isize - 1;
            }
            (anchor, filter_turn_items(&inputs, &turn.items))
        } else {
            let items = filter_items_for_input(&inputs, &turn.items);
            if items.is_empty() {
                continue;
            }
            (insert_index(&inputs, &items), items)
        };
        if items.is_empty() {
            continue;
        }
        let mut items = align_call_ids(&inputs, items);
        let slot = insertions.entry(index).or_default();
        items.append(slot);
        *slot = items;
        inserted = true;
    }
    if !inserted {
        return None;
    }
    let mut out: Vec<&[u8]> = Vec::with_capacity(inputs.len() + replay.len());
    for (index, item) in inputs.iter().enumerate() {
        out.extend(insertions.get(&index).into_iter().flatten().map(Vec::as_slice));
        out.push(item.raw());
    }
    out.extend(insertions.get(&inputs.len()).into_iter().flatten().map(Vec::as_slice));
    let mut array = b"[".to_vec();
    array.extend(out.join(&b","[..]));
    array.push(b']');
    gj::try_set_raw(body, "input", array).ok()
}

fn is_tool_call(kind: &str) -> bool {
    matches!(kind, "function_call" | "custom_tool_call")
}

fn is_tool_output(kind: &str) -> bool {
    matches!(kind, "function_call_output" | "custom_tool_call_output")
}

/// `codexReasoningReplayTurnAnchorIndex`.
fn anchor_index(
    inputs: &[Res<'_>],
    turn: &Turn,
    fallback_end: isize,
    used: &HashSet<usize>,
    prefixes: &mut Prefixes<'_, '_>,
) -> Option<usize> {
    let mut search_end = if turn.request_fingerprint.is_empty() {
        fallback_end
    } else {
        inputs.len() as isize - 1
    };
    search_end = search_end.min(inputs.len() as isize - 1);
    let candidates = || (0..=search_end).rev().map(|i| i as usize);
    let matches_prefix = |index: usize, prefixes: &mut Prefixes<'_, '_>| {
        turn.request_fingerprint.is_empty() || prefixes.at(index) == turn.request_fingerprint
    };
    if !turn.call_ids.is_empty() {
        let ids: HashSet<String> = turn.call_ids.iter().flat_map(|id| comparable_call_ids(id)).collect();
        for index in candidates() {
            if used.contains(&index) || !matches_prefix(index, prefixes) {
                continue;
            }
            let kind = field(&inputs[index], "type");
            if !is_tool_call(&kind) && !is_tool_output(&kind) {
                continue;
            }
            if comparable_call_ids(&inputs[index].get("call_id").str())
                .iter()
                .any(|c| ids.contains(c))
            {
                return Some(index);
            }
        }
    }
    if !turn.assistant_fingerprint.is_empty() {
        for index in candidates() {
            if used.contains(&index) || !matches_prefix(index, prefixes) {
                continue;
            }
            if assistant_fingerprint(&inputs[index]) == turn.assistant_fingerprint {
                return Some(index);
            }
        }
    }
    if turn.call_ids.is_empty() && turn.assistant_fingerprint.is_empty() {
        return Some(insert_index(inputs, &turn.items));
    }
    None
}

/// `filterCodexReasoningReplayTurnItems`: skips reasoning already in the input and
/// tool calls the input already has or never answers.
fn filter_turn_items(inputs: &[Res<'_>], items: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let mut reasoning = HashSet::new();
    let mut calls = HashSet::new();
    let mut outputs = HashSet::new();
    for input in inputs {
        let kind = field(input, "type");
        if kind == "reasoning" {
            let encrypted = field(input, "encrypted_content");
            if !encrypted.is_empty() {
                reasoning.insert(encrypted);
            }
        } else if is_tool_output(&kind) {
            outputs.extend(comparable_call_ids(&input.get("call_id").str()));
        }
        calls.extend(tool_call_keys(input));
    }
    let mut filtered = Vec::new();
    for item in items {
        let r = gj::parse(item);
        match field(&r, "type").as_str() {
            "reasoning" if reasoning.contains(&field(&r, "encrypted_content")) => continue,
            "reasoning" => {}
            kind if is_tool_call(kind) => {
                if !keep_call(&r, &mut calls, &outputs) {
                    continue;
                }
            }
            _ => continue,
        }
        filtered.push(item.clone());
    }
    filtered
}

/// A replayed tool call is kept when it is new and the input holds its output.
fn keep_call(call: &Res<'_>, calls: &mut HashSet<String>, outputs: &HashSet<String>) -> bool {
    let keys = tool_call_keys(call);
    if keys.is_empty() || keys.iter().any(|k| calls.contains(k)) {
        return false;
    }
    if !comparable_call_ids(&call.get("call_id").str())
        .iter()
        .any(|c| outputs.contains(c))
    {
        return false;
    }
    calls.extend(keys);
    true
}

/// `filterCodexReasoningReplayItemsForInput` for unmarked (legacy) entries.
fn filter_items_for_input(inputs: &[Res<'_>], items: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let has_reasoning = inputs.iter().any(|item| {
        let encrypted = item.get("encrypted_content");
        field(item, "type") == "reasoning"
            && encrypted.kind == Kind::String
            && crate::signature::is_valid_gpt_reasoning_signature(&encrypted.bytes()[..])
    });
    let mut calls = HashSet::new();
    let mut outputs = HashSet::new();
    for input in inputs {
        if is_tool_output(&field(input, "type")) {
            let id = field(input, "call_id");
            if !id.is_empty() {
                outputs.extend(comparable_call_ids(&id));
            }
        }
        calls.extend(tool_call_keys(input));
    }
    let mut filtered = Vec::new();
    for item in items {
        let r = gj::parse(item);
        match field(&r, "type").as_str() {
            "reasoning" if has_reasoning => continue,
            "reasoning" => {}
            kind if is_tool_call(kind) => {
                if !keep_call(&r, &mut calls, &outputs) {
                    continue;
                }
            }
            _ => continue,
        }
        filtered.push(item.clone());
    }
    filtered
}

/// `codexReplayAssistantMessageFingerprint`: the SHA-256 of an assistant message's text.
pub(crate) fn assistant_fingerprint(item: &Res<'_>) -> String {
    let kind = field(item, "type");
    if !kind.is_empty() && kind != "message" {
        return String::new();
    }
    if !field(item, "role").eq_ignore_ascii_case("assistant") {
        return String::new();
    }
    let content = item.get("content");
    let mut text_bytes = Vec::new();
    if content.kind == Kind::String {
        text_bytes.extend_from_slice(&content.bytes());
    } else if content.is_array() {
        for part in content.array() {
            match field(&part, "type").as_str() {
                "input_text" | "output_text" => text_bytes.extend_from_slice(&part.get("text").bytes()),
                "refusal" => {
                    text_bytes.extend_from_slice(b"\0refusal\0");
                    text_bytes.extend_from_slice(&part.get("refusal").bytes());
                }
                _ => return String::new(),
            }
        }
    } else {
        return String::new();
    }
    if text_bytes.is_empty() {
        return String::new();
    }
    hex(&Sha256::digest(&text_bytes))
}

/// `codexReasoningReplayInsertIndex`: before the output answering a replayed call, else
/// at the last assistant message, else before the first non-instruction item.
fn insert_index(inputs: &[Res<'_>], replay: &[Vec<u8>]) -> usize {
    let mut ids = HashSet::new();
    for item in replay {
        let r = gj::parse(item);
        if is_tool_call(&field(&r, "type")) {
            ids.extend(comparable_call_ids(&r.get("call_id").str()));
        }
    }
    if !ids.is_empty() {
        for (index, input) in inputs.iter().enumerate() {
            if !is_tool_output(&field(input, "type")) {
                continue;
            }
            let id = field(input, "call_id");
            if id.is_empty() || ids.contains(&id) {
                return index;
            }
        }
    }
    if let Some(index) = inputs
        .iter()
        .rposition(|i| message_role(i).as_deref() == Some("assistant"))
    {
        return index;
    }
    inputs
        .iter()
        .position(|i| !matches!(message_role(i).as_deref(), Some("developer" | "system")))
        .unwrap_or(inputs.len())
}

/// `codexAlignReasoningReplayToolCallIDs`: replayed calls take the call id the input's
/// output uses.
fn align_call_ids(inputs: &[Res<'_>], items: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut output_ids: HashMap<String, String> = HashMap::new();
    for input in inputs {
        if !is_tool_output(&field(input, "type")) {
            continue;
        }
        let id = field(input, "call_id");
        if id.is_empty() {
            continue;
        }
        for candidate in comparable_call_ids(&id) {
            output_ids.insert(candidate, id.clone());
        }
    }
    if output_ids.is_empty() {
        return items;
    }
    items
        .into_iter()
        .map(|item| {
            if !is_tool_call(&item_type(&item)) {
                return item;
            }
            let id = text(&gj::get(&item, "call_id"));
            let output = comparable_call_ids(&id)
                .into_iter()
                .find_map(|c| output_ids.get(&c).filter(|v| !v.is_empty()).cloned());
            match output {
                Some(output) if output != id => gj::try_set_str(&item, "call_id", &output).unwrap_or(item),
                _ => item,
            }
        })
        .collect()
}

/// `codexReplayMessageRole`.
fn message_role(item: &Res<'_>) -> Option<String> {
    let kind = field(item, "type");
    let role = field(item, "role").go_lower();
    (!role.is_empty() && (kind.is_empty() || kind == "message")).then_some(role)
}

/// `codexReplayToolCallKeys`.
fn tool_call_keys(item: &Res<'_>) -> Vec<String> {
    let kind = field(item, "type");
    if !is_tool_call(&kind) {
        return Vec::new();
    }
    comparable_call_ids(&item.get("call_id").str())
        .into_iter()
        .map(|id| format!("{kind}:{id}"))
        .collect()
}

/// `codexReplayComparableCallIDs`: the id, plus the form Claude clients see
/// (`SanitizeClaudeToolID`, shortened to 64 bytes) when it differs.
fn comparable_call_ids(id: &str) -> Vec<String> {
    let id = id.trim();
    if id.is_empty() {
        return Vec::new();
    }
    let sanitized: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let visible = shorten(sanitized);
    if visible.is_empty() || visible == id {
        vec![id.to_owned()]
    } else {
        vec![id.to_owned(), visible]
    }
}
