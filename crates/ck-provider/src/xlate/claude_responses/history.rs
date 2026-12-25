//! The Responses `input` history as Claude messages.

use super::*;

/// The messages of `input`, and the user turns it emptied.
pub(super) fn replay_history<'a>(
    input_items: &Res<'a>,
    names: &ToolNames,
    descriptors: &[Descriptor<'a>],
    winners: &HashMap<Vec<u8>, usize>,
    native: bool,
    tool_search: bool,
    preserve_thinking: bool,
) -> (Vec<Vec<u8>>, common::UserTurnDrops) {
    let mut drops = common::UserTurnDrops::default();
    let mut pending = Pending::default();
    let items = history_items(input_items, &mut pending);
    let last_result = last_results(&items);
    let mut emitted_results: HashSet<Vec<u8>> = HashSet::new();
    let mut emitted_uses: HashSet<Vec<u8>> = HashSet::new();
    for item in &items {
        if is_system_role(&item.get("role")) {
            continue;
        }
        let mut kind = item.get("type").bytes().into_owned();
        if kind.is_empty() && !item.get("role").bytes().is_empty() {
            kind = b"message".to_vec();
        }
        match kind.as_slice() {
            b"message" => push_message(item, &mut pending, &mut drops),
            b"web_search_call" => {
                let blocks = web_search_call_to_claude(item);
                if !blocks.is_empty() {
                    pending.parts(b"assistant", blocks);
                }
            }
            b"reasoning" => {
                if let Some(part) = reasoning_to_thinking(item, preserve_thinking) {
                    pending.reasoning(part);
                }
            }
            b"function_call" | b"custom_tool_call" => {
                let (tool_use, raw_id) = history_tool_use(item, &kind, names);
                if !raw_id.is_empty() {
                    emitted_uses.insert(raw_id);
                }
                pending.tool_use(tool_use);
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                let raw_id = extract_call_id(item);
                if !raw_id.is_empty() && !emitted_results.insert(raw_id.clone()) {
                    continue;
                }
                let output_item = last_result.get(&raw_id).unwrap_or(item);
                if raw_id.is_empty() || !emitted_uses.contains(&raw_id) {
                    pending.parts(b"user", standalone_tool_output(&output_item.get("output")));
                    continue;
                }
                pending.parts(b"user", vec![history_tool_result(&raw_id, output_item)]);
            }
            b"tool_search_call" if tool_search => {
                let Some((tool_use, raw_id)) = tool_search_call_to_claude(item, &names.claude_name(TOOL_SEARCH)) else {
                    continue;
                };
                emitted_uses.insert(raw_id);
                pending.tool_use(tool_use);
            }
            b"tool_search_output" if tool_search => {
                let raw_id = trim_space(&item.get("call_id").bytes()).to_vec();
                if !raw_id.is_empty() && !emitted_results.insert(raw_id.clone()) {
                    continue;
                }
                if raw_id.is_empty() || !emitted_uses.contains(&raw_id) {
                    pending.parts(b"user", vec![orphan_search_output(item, names)]);
                    continue;
                }
                let result = tool_search_result(item, &raw_id, names, descriptors, winners, native);
                pending.parts(b"user", vec![result]);
            }
            _ => {}
        }
    }
    (pending.finish(), drops)
}

/// The items to replay; a string `input` goes to `pending` as one user turn.
fn history_items<'a>(input_items: &Res<'a>, pending: &mut Pending) -> Vec<Res<'a>> {
    let mut items: Vec<Res<'a>> = vec![];
    if input_items.exists() {
        if input_items.is_array() {
            items = normalize_tool_call_outputs(input_items.array());
        } else if input_items.kind == Kind::String {
            pending.parts(b"user", vec![text_part(&input_items.s)]);
        }
    }
    items
}

/// The last output item of each call id.
fn last_results<'a>(items: &[Res<'a>]) -> HashMap<Vec<u8>, Res<'a>> {
    let mut last_result: HashMap<Vec<u8>, Res<'_>> = HashMap::new();
    for item in items {
        if matches!(
            &*item.get("type").bytes(),
            b"function_call_output" | b"custom_tool_call_output"
        ) {
            let id = extract_call_id(item);
            if !id.is_empty() {
                last_result.insert(id, item.clone());
            }
        }
    }
    last_result
}

fn push_message(item: &Res<'_>, pending: &mut Pending, drops: &mut common::UserTurnDrops) {
    let (role, parts, dropped) = message_parts(item);
    if role == b"user" {
        if let Some(dropped) = dropped {
            drops.drop_part(dropped);
        }
        drops.end_turn(parts.len());
    }
    if !parts.is_empty() {
        pending.parts(&role, parts);
    }
}

/// A function or custom tool call as a `tool_use`, with the client's call id.
fn history_tool_use(item: &Res<'_>, kind: &[u8], names: &ToolNames) -> (Vec<u8>, Vec<u8>) {
    let raw_id = extract_call_id(item);
    let mut id = raw_id.clone();
    if id.is_empty() {
        id = common::generate_claude_tool_call_id();
    }
    let id = common::sanitize_claude_tool_id(&id);
    let mut name = item.get("name").bytes().into_owned();
    let namespace = trim_space(&item.get("namespace").bytes()).to_vec();
    if !namespace.is_empty() {
        name = qualify_namespace_name(&namespace, &name);
    }
    let mut tool_use = br#"{"type":"tool_use","id":"","name":"","input":{}}"#.to_vec();
    gj::set_str(&mut tool_use, "id", &id);
    gj::set_str(&mut tool_use, "name", names.claude_name(&name));
    if kind == b"custom_tool_call" {
        gj::set_str(&mut tool_use, "input.input", item.get("input").bytes());
    } else {
        let args = item.get("arguments").bytes();
        if !args.is_empty() && gj::valid(&args) {
            let parsed = gj::parse(&args);
            if parsed.is_object() {
                gj::set_raw(&mut tool_use, "input", &parsed.raw);
            }
        }
    }
    (tool_use, raw_id)
}

/// The `tool_result` answering an earlier `tool_use`.
fn history_tool_result(raw_id: &[u8], output_item: &Res<'_>) -> Vec<u8> {
    let mut result = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
    gj::set_str(&mut result, "tool_use_id", common::sanitize_claude_tool_id(raw_id));
    // Responses reports an unfinished tool output as status
    // "incomplete"; is_error is Claude's only in-band equivalent.
    if trim_space(&output_item.get("status").bytes()).eq_ignore_ascii_case(b"incomplete") {
        gj::set_bool(&mut result, "is_error", true);
    }
    tool_result_content(result, &output_item.get("output"))
}

fn tool_search_result<'a>(
    item: &Res<'a>,
    raw_id: &[u8],
    names: &ToolNames,
    descriptors: &[Descriptor<'a>],
    winners: &HashMap<Vec<u8>, usize>,
    native: bool,
) -> Vec<u8> {
    let mut result = br#"{"type":"tool_result","tool_use_id":"","content":""}"#.to_vec();
    gj::set_str(&mut result, "tool_use_id", common::sanitize_claude_tool_id(raw_id));
    let content = tool_search_output_content(item, names, descriptors, winners, native);
    gj::set_raw(&mut result, "content", content);
    result
}

/// A search result without its call, as user text.
fn orphan_search_output(item: &Res<'_>, names: &ToolNames) -> Vec<u8> {
    let mut text = br#"{"type":"text","text":""}"#.to_vec();
    gj::set_str(&mut text, "text", tool_search_output_text(item, names));
    text
}
