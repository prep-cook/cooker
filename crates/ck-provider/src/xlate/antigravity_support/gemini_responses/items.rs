//! The walk over Responses `input` items that builds Gemini contents.

use super::*;

/// The `input` loop of ConvertOpenAIResponsesRequestToGemini.
pub(super) fn convert_items(
    items: &[Res<'_>],
    native: bool,
    forward: &HashMap<Vec<u8>, Vec<u8>>,
    system_parts: &mut Vec<Vec<u8>>,
    drops: &mut UserTurnDrops,
    sources: &mut CallSources,
) -> Vec<Vec<u8>> {
    let mut contents: Vec<Vec<u8>> = vec![];
    let names_by_call = tool_names_by_call(items, forward);
    let normalized = walk_order(items, native);
    let mut pending: Vec<Vec<u8>> = vec![];
    let mut in_conversation = false;
    let mut pending_developer: Vec<Vec<u8>> = vec![];
    let mut i = 0;
    while i < normalized.len() {
        let item = &normalized[i];
        let (kind, role) = kind_and_role(item);
        match kind.as_slice() {
            b"message" if eq_fold(&role, "system") || eq_fold(&role, "developer") => {
                system_or_developer_message(
                    &item.get("content"),
                    in_conversation,
                    &mut pending,
                    &mut pending_developer,
                    system_parts,
                    &mut contents,
                );
            }
            b"message" => {
                in_conversation = true;
                if assistant_visible_text(item).is_none() {
                    close_turn(
                        &normalized[i..],
                        &names_by_call,
                        &mut pending,
                        &mut pending_developer,
                        &mut contents,
                    );
                }

                push_message(&role, &normalized, &mut i, &mut contents, drops);
            }
            b"function_call" | b"custom_tool_call" => {
                in_conversation = true;
                contents.push(replayed_call_content(item, native, forward, sources));
                let call_id = extract_call_id(item);
                if !call_id.is_empty() {
                    pending.push(call_id);
                }
            }
            b"function_call_output" | b"custom_tool_call_output" => {
                in_conversation = true;
                let end = output_run_end(&normalized, i);
                answer_outputs(
                    &normalized[i..end],
                    &normalized[end..],
                    &names_by_call,
                    &mut pending,
                    &mut contents,
                );
                place_reminders(&pending, &mut pending_developer, &mut contents);
                // The whole run is answered; go on after it.
                i = end - 1;
            }
            b"reasoning" => {
                in_conversation = true;
                i = reasoning_item(&normalized, i, native, forward, &mut pending, &mut contents);
            }
            _ => {}
        }
        i += 1;
    }
    if !pending_developer.is_empty() {
        contents.push(content("user", &pending_developer));
    }
    contents
}

/// The items in the order the walk takes them: native Gemini input moves detached
/// reasoning first.
fn walk_order<'a>(items: &[Res<'a>], native: bool) -> Vec<Res<'a>> {
    if native {
        reorder_detached_reasoning(items)
    } else {
        items.to_vec()
    }
}

/// The end of the run of tool outputs that starts at `i`.
fn output_run_end(items: &[Res<'_>], i: usize) -> usize {
    let mut end = i + 1;
    while end < items.len() && is_tool_output(&items[end]) {
        end += 1;
    }
    end
}

/// Places the held developer reminders once no call waits for its output.
fn place_reminders(pending: &[Vec<u8>], pending_developer: &mut Vec<Vec<u8>>, contents: &mut Vec<Vec<u8>>) {
    if pending.is_empty() && !pending_developer.is_empty() {
        contents.push(content("user", pending_developer));
        pending_developer.clear();
    }
}

/// The Gemini function name of each call ID; the first call of an ID names it.
fn tool_names_by_call(items: &[Res<'_>], forward: &HashMap<Vec<u8>, Vec<u8>>) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut names_by_call: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    for item in items.iter().filter(|i| is_tool_call(i)) {
        let call_id = extract_call_id(item);
        names_by_call.entry(call_id).or_insert_with(|| {
            let mut name = field(item, "name").into_owned();
            let namespace = field(item, "namespace");
            if !namespace.is_empty() {
                name = qualify_namespace_name(&namespace, &name);
            }
            map_tool_name(forward, &name)
        });
    }
    names_by_call
}

/// An item's type and role; an untyped item with a role, or a bare content part, is a message.
fn kind_and_role(item: &Res<'_>) -> (Vec<u8>, Vec<u8>) {
    let mut kind = item_type(item);
    let mut role = field(item, "role").into_owned();
    if kind.is_empty() && !role.is_empty() {
        kind = b"message".to_vec();
    } else if is_content_part_type(&kind) && role.is_empty() {
        kind = b"message".to_vec();
        role = b"user".to_vec();
    }
    (kind, role)
}

/// A system or developer message: system instruction before the conversation starts, a
/// system reminder afterwards, held back while calls wait for their outputs.
fn system_or_developer_message(
    content_value: &Res<'_>,
    in_conversation: bool,
    pending: &mut Vec<Vec<u8>>,
    pending_developer: &mut Vec<Vec<u8>>,
    system_parts: &mut Vec<Vec<u8>>,
    contents: &mut Vec<Vec<u8>>,
) {
    if !in_conversation {
        pending.clear();
        if content_value.is_array() {
            content_value.each(|_, c| {
                system_parts.push(text_part(&c.get("text").bytes()));
                true
            });
        } else if content_value.kind == Kind::String {
            system_parts.push(text_part(&content_value.s));
        }
        return;
    }
    let developer_parts = developer_reminder_parts(content_value);
    if !developer_parts.is_empty() {
        if pending.is_empty() {
            contents.push(content("user", &developer_parts));
        } else {
            pending_developer.extend(developer_parts);
        }
    }
}

fn developer_reminder_parts(content_value: &Res<'_>) -> Vec<Vec<u8>> {
    let mut developer_parts = vec![];
    if content_value.is_array() {
        let mut texts: Vec<Vec<u8>> = vec![];
        content_value.each(|_, c| {
            let mut text = c.get("text").bytes().into_owned();
            if text.is_empty() && c.kind == Kind::String {
                text = c.s.to_vec();
            }
            if !text.is_empty() {
                texts.push(text);
            }
            true
        });
        let joined = texts.join(&b'\n');
        if !texts.is_empty() && !trim_space(&joined).is_empty() {
            developer_parts.push(text_part(&crate::xlate::common::system_reminder_text(&joined)));
        }
    } else if content_value.kind == Kind::String && !trim_space(&content_value.s).is_empty() {
        developer_parts.push(text_part(&crate::xlate::common::system_reminder_text(&content_value.s)));
    }
    developer_parts
}

/// Before a message that is not visible assistant text: answers the calls that no item of
/// `rest` answers and places the held developer reminders.
fn close_turn(
    rest: &[Res<'_>],
    names_by_call: &HashMap<Vec<u8>, Vec<u8>>,
    pending: &mut Vec<Vec<u8>>,
    pending_developer: &mut Vec<Vec<u8>>,
    contents: &mut Vec<Vec<u8>>,
) {
    if !pending.is_empty() && !pending.iter().any(|id| has_matching_output(rest, id)) {
        let parts: Vec<Vec<u8>> = pending
            .iter()
            .map(|id| synthesized_function_response(id, names_by_call))
            .collect();
        contents.push(content("user", &parts));
        pending.clear();
    }
    if !pending_developer.is_empty() {
        contents.push(content("user", pending_developer));
        pending_developer.clear();
    }
}

/// The contents of the message at `i`, from its blocks or its string content.
fn push_message(role: &[u8], items: &[Res<'_>], i: &mut usize, contents: &mut Vec<Vec<u8>>, drops: &mut UserTurnDrops) {
    let content_value = items[*i].get("content");
    let parts_to_process = message_blocks(&content_value, items, i);
    if !parts_to_process.is_empty() {
        push_message_contents(role, &parts_to_process, contents, drops);
    } else if content_value.kind == Kind::String {
        contents.push(content(effective_role(role), &[text_part(&content_value.s)]));
    }
}

/// The content blocks of the message at `i`. Bare content part items that follow one are
/// taken with it, and `i` moves to the last of them.
fn message_blocks<'a>(content_value: &Res<'a>, items: &[Res<'a>], i: &mut usize) -> Vec<Res<'a>> {
    let item = &items[*i];
    let mut blocks: Vec<Res<'a>> = vec![];
    if content_value.is_array() {
        blocks = content_value.array();
    } else if is_content_part_type(&item_type(item)) {
        blocks.push(item.clone());
        while *i + 1 < items.len() {
            let next = &items[*i + 1];
            if field(next, "role").is_empty() && is_content_part_type(&item_type(next)) {
                blocks.push(next.clone());
                *i += 1;
            } else {
                break;
            }
        }
    }
    blocks
}

/// A message's blocks as contents, a new one wherever the role changes.
fn push_message_contents(role: &[u8], blocks: &[Res<'_>], contents: &mut Vec<Vec<u8>>, drops: &mut UserTurnDrops) {
    let mut current_role: Vec<u8> = vec![];
    let mut current_parts: Vec<Vec<u8>> = vec![];
    // Counts the user parts this item really sends; an empty text part does not.
    let mut user_sendable = 0;
    for part in blocks {
        let mut part_type = item_type(part);
        if part_type.is_empty() {
            part_type = b"input_text".to_vec();
        }
        let mut eff_role = effective_role(role);
        if part_type == b"output_text" || eff_role == b"assistant" {
            eff_role = b"model".to_vec();
        }
        if !current_role.is_empty() && eff_role != current_role {
            if !current_parts.is_empty() {
                contents.push(content(&current_role, &current_parts));
            }
            current_parts.clear();
            current_role.clear();
        }
        if current_role.is_empty() {
            current_role = eff_role.clone();
        }
        let (built, sends) = message_part(part, &part_type, &eff_role, drops);
        if sends && eff_role == b"user" {
            user_sendable += 1;
        }
        if let Some(built) = built.filter(|p| !p.is_empty()) {
            current_parts.push(built);
        }
    }
    if !current_role.is_empty() && !current_parts.is_empty() {
        contents.push(content(&current_role, &current_parts));
    }
    drops.end_turn(user_sendable);
}

/// One block's part, and whether it sends anything.
fn message_part(
    part: &Res<'_>,
    part_type: &[u8],
    eff_role: &[u8],
    drops: &mut UserTurnDrops,
) -> (Option<Vec<u8>>, bool) {
    match part_type {
        b"input_text" | b"output_text" | b"text" => {
            let text = part.get("text");
            (
                text.exists().then(|| text_part(&text.bytes())),
                !text.bytes().is_empty(),
            )
        }
        _ => {
            let built = part_from_block(part);
            if built.is_none() && eff_role == b"user" && is_attachment_part_type(part_type) {
                // Gemini has no field for a bare file id and no way to
                // fetch the bytes, so the attachment cannot be sent.
                drops.drop_part(&String::from_utf8_lossy(part_type));
            }
            let sends = built.is_some();
            (built, sends)
        }
    }
}

/// A replayed function call as a model turn, with its signature; records the proven
/// identity of the signature's item.
fn replayed_call_content(
    item: &Res<'_>,
    native: bool,
    forward: &HashMap<Vec<u8>, Vec<u8>>,
    sources: &mut CallSources,
) -> Vec<u8> {
    let raw_signature = trimmed(item, SIGNATURE_FIELD);
    let signature = if raw_signature.is_empty() {
        BYPASS_SIGNATURE.to_vec()
    } else {
        sig::gemini_replay_signature_or_bypass(&raw_signature, BlockKind::GeminiFunctionCall).into_bytes()
    };
    let proven = item.get(PROVEN);
    sources.push(proven.exists().then(|| proven.raw.to_vec()));
    let thought_text = field(item, SUMMARY_FIELD);
    if !thought_text.is_empty() {
        reasoning_function_call_content(&thought_text, item, &signature, forward)
    } else if !native && !raw_signature.is_empty() {
        empty_reasoning_function_call_content(item, &signature, forward)
    } else {
        model_content(&[function_call_part(item, &signature, forward)])
    }
}

/// A run of tool outputs: the responses of the waiting calls in one user turn, then the
/// standalone texts. `rest` is what follows the run.
fn answer_outputs(
    outputs: &[Res<'_>],
    rest: &[Res<'_>],
    names_by_call: &HashMap<Vec<u8>, Vec<u8>>,
    pending: &mut Vec<Vec<u8>>,
    contents: &mut Vec<Vec<u8>>,
) {
    let ordered = order_outputs(outputs, pending);
    let has_subsequent = has_subsequent_turn(rest);
    let mut by_call: HashMap<Vec<u8>, Res<'_>> = HashMap::new();
    let mut extra: Vec<Res<'_>> = vec![];
    for output in &ordered {
        let id = extract_call_id(output);
        if id.is_empty() {
            extra.push(output.clone());
        } else {
            by_call.insert(id, output.clone());
        }
    }
    let any_matched = pending.iter().any(|id| by_call.contains_key(id));
    let mut response_parts = vec![];
    let mut still_pending = vec![];
    for id in pending.iter() {
        if let Some(output) = by_call.remove(id) {
            response_parts.push(function_response_part(&output, names_by_call));
        } else if (has_subsequent || any_matched) && !has_matching_output(rest, id) {
            response_parts.push(synthesized_function_response(id, names_by_call));
        } else {
            still_pending.push(id.clone());
        }
    }
    let mut standalone = vec![];
    let mut append_standalone = |output: &Res<'_>| {
        let parts = standalone_output_text_parts(output);
        if !parts.is_empty() {
            standalone.push(content("user", &parts));
        }
    };
    for output in &ordered {
        let id = extract_call_id(output);
        if by_call.remove(&id).is_some() {
            append_standalone(output);
        }
    }
    for output in &extra {
        append_standalone(output);
    }
    *pending = still_pending;
    if !response_parts.is_empty() {
        contents.push(content("user", &response_parts));
    }
    contents.extend(standalone);
}

/// A reasoning item, with the visible text or the call it binds to. Returns the index of
/// the last item taken.
fn reasoning_item(
    items: &[Res<'_>],
    mut i: usize,
    native: bool,
    forward: &HashMap<Vec<u8>, Vec<u8>>,
    pending: &mut Vec<Vec<u8>>,
    contents: &mut Vec<Vec<u8>>,
) -> usize {
    let item = &items[i];
    let thought_text = field(item, "summary.0.text").into_owned();
    let (dir, tgt) = (direction(item), target(item));
    let signature = reasoning_signature(items, &mut i);
    let mut visible_text = vec![];
    if native && i + 1 < items.len() {
        let next = &items[i + 1];
        let binds_next = dir.is_empty() || is(&dir, NEXT);
        let can_bind_text = binds_next && (tgt.is_empty() || is(&tgt, TEXT) || is(&tgt, ANY));
        let can_bind_function = binds_next && (tgt.is_empty() || is(&tgt, FUNCTION) || is(&tgt, ANY));
        let visible = assistant_visible_text(next);
        if let Some(visible) = visible.filter(|_| can_bind_text) {
            visible_text = visible;
            i += 1;
        } else if is_tool_call(next) && can_bind_function && trimmed(next, SIGNATURE_FIELD).is_empty() {
            let function_signature = if signature.is_empty() {
                BYPASS_SIGNATURE.to_vec()
            } else {
                signature.clone()
            };
            contents.push(reasoning_function_call_content(
                &thought_text,
                next,
                &function_signature,
                forward,
            ));
            let call_id = extract_call_id(next);
            if !call_id.is_empty() {
                pending.push(call_id);
            }
            return i + 1;
        }
    }
    if let Some(content) = reasoning_model_content(&thought_text, &visible_text, &signature, native) {
        contents.push(content);
    }
    i
}

/// The thought signature of the reasoning item at `i`; an unsigned one takes a following
/// detached carrier's, and `i` moves past it.
fn reasoning_signature(items: &[Res<'_>], i: &mut usize) -> Vec<u8> {
    let mut raw_signature = field(&items[*i], "encrypted_content").into_owned();
    if trim_space(&raw_signature).is_empty() && *i + 1 < items.len() {
        let next = &items[*i + 1];
        if item_type(next) == b"reasoning"
            && contains(&field(next, "id"), b"_detached_after_")
            && trimmed(next, "summary.0.text").is_empty()
            && !trimmed(next, "encrypted_content").is_empty()
        {
            raw_signature = field(next, "encrypted_content").into_owned();
            *i += 1;
        }
    }
    if trim_space(&raw_signature).is_empty() {
        vec![]
    } else {
        gemini_thought_signature(&raw_signature)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn held_reminder_follows_the_call_output() {
        let raw = br#"{"input":[{"type":"function_call","call_id":"c1","name":"f","arguments":"{}"},{"type":"message","role":"developer","content":"held-reminder"},{"type":"function_call_output","call_id":"c1","output":"ok"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"assistant-done"}]},{"type":"message","role":"user","content":"next"}]}"#;
        let (out, _) =
            crate::xlate::antigravity_support::gemini_responses::convert_with_sources("gemini-3-flash", raw).unwrap();
        let out = String::from_utf8(out).unwrap();
        let at = |needle: &str| out.find(needle).unwrap();
        assert!(at("functionResponse") < at("held-reminder"), "{out}");
        assert!(at("held-reminder") < at("assistant-done"), "{out}");
    }
}
