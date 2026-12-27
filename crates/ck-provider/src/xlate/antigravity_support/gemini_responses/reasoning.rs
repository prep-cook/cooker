//! Replay text signatures and the pairing of reasoning with calls.

use super::*;

fn sha256_hex(text: &[u8]) -> String {
    crate::xlate::common::hex(&Sha256::digest(text))
}

fn replay_model(model: &str) -> String {
    crate::thinking::parse_suffix(model).model_name
}

fn replay_session(message_id: &[u8]) -> String {
    format!("gemini-responses-text:{}", String::from_utf8_lossy(message_id))
}

/// cacheGeminiResponsesTextSignatures: remembers signatures that trailed a visible message
/// so the next request can restore them; false when any is not a usable text signature.
pub(crate) fn cache_text_signatures(model: &str, message_id: &[u8], text: &[u8], signatures: &[Vec<u8>]) -> bool {
    if message_id.is_empty() || text.is_empty() {
        return false;
    }
    let hash = sha256_hex(text);
    let mut items = vec![];
    for signature in signatures {
        if compatible_carrier_signature(signature, TEXT.as_bytes()).is_none() {
            return false;
        }
        let mut item = br#"{"type":"thought_signature","targetKind":"text"}"#.to_vec();
        gj::set_str(&mut item, "thoughtSignature", signature);
        gj::set_str(&mut item, "targetHash", &hash);
        items.push(item);
    }
    crate::xlate::replay_cache::put(&replay_model(model), &replay_session(message_id), &items)
}

/// restoreGeminiResponsesTextSignatures: re-inserts cached signatures as `previous`
/// carriers after the assistant message whose text they were cached for.
pub(super) fn restore_text_signatures<'a>(model: &str, items: &[Res<'a>]) -> Vec<Res<'a>> {
    let mut restored = Vec::with_capacity(items.len());
    let mut skip: HashSet<usize> = HashSet::new();
    for (index, item) in items.iter().enumerate() {
        if skip.contains(&index) {
            continue;
        }
        restored.push(item.clone());
        let message_id = trimmed(item, "id");
        let Some(text) = assistant_visible_text(item) else {
            continue;
        };
        if message_id.is_empty() {
            continue;
        }
        let Some(cached) = crate::xlate::replay_cache::get(&replay_model(model), &replay_session(&message_id)) else {
            continue;
        };
        let mut replayed: HashSet<Vec<u8>> = HashSet::new();
        let hash = sha256_hex(&text);
        for raw in cached {
            let entry = gj::parse(&raw);
            let signature = entry.get("thoughtSignature").bytes().into_owned();
            if entry.get("targetHash").bytes().as_ref() != hash.as_bytes() {
                continue;
            }
            let mut carrier = br#"{"type":"reasoning","summary":[]}"#.to_vec();
            gj::set_str(
                &mut carrier,
                "encrypted_content",
                encode_carrier(&signature, PREVIOUS, TEXT),
            );
            restored.push(owned(&carrier));
            replayed.insert(signature);
        }
        let mut adjacent = index + 1;
        while adjacent < items.len() && is_detached_carrier(&items[adjacent]) {
            let d = decode_carrier(&field(&items[adjacent], "encrypted_content"));
            if d.ok && is(&d.direction, PREVIOUS) && is(&d.target, TEXT) && replayed.contains(&d.signature) {
                skip.insert(adjacent);
            }
            adjacent += 1;
        }
    }
    restored
}

/// openAIResponsesAssistantVisibleText: the model-visible text of a message (string
/// content of an assistant/model message, or its `output_text` parts joined).
pub(crate) fn assistant_visible_text(item: &Res<'_>) -> Option<Vec<u8>> {
    let mut kind = item_type(item);
    let role = field(item, "role");
    if kind.is_empty() && !role.is_empty() {
        kind = b"message".to_vec();
    }
    if kind != b"message" {
        return None;
    }
    let content = item.get("content");
    if !content.exists() {
        return None;
    }
    if content.kind == Kind::String {
        return matches!(go_lower(trim_space(&role)).as_slice(), b"assistant" | b"model").then(|| content.s.to_vec());
    }
    if !content.is_array() {
        return None;
    }
    let mut texts: Vec<Vec<u8>> = vec![];
    let mut has_output_text = false;
    content.each(|_, part| {
        let kind = part.get("type").bytes();
        if kind.as_ref() == b"output_text" {
            has_output_text = true;
            texts.push(part.get("text").bytes().into_owned());
        }
        true
    });
    has_output_text.then(|| texts.join(&b'\n'))
}

pub(super) fn is_content_part_type(kind: &[u8]) -> bool {
    matches!(
        go_lower(trim_space(kind)).as_slice(),
        b"input_text"
            | b"output_text"
            | b"text"
            | b"input_image"
            | b"image_url"
            | b"image"
            | b"input_audio"
            | b"audio"
            | b"input_video"
            | b"video_url"
            | b"video"
            | b"input_file"
            | b"file"
    )
}

fn with_field(item: &Res<'_>, path: &str, value: &[u8]) -> Res<'static> {
    let mut raw = item.raw.to_vec();
    gj::set_str(&mut raw, path, value);
    owned(&raw)
}

/// `call` with the `_ck_proven` identity of `reasoning`, the item its signature comes from.
fn with_source(mut call: Vec<u8>, reasoning: &Res<'_>) -> Vec<u8> {
    let proven = reasoning.get(PROVEN);
    if proven.exists() {
        gj::set_raw(&mut call, PROVEN, &proven.raw);
    }
    call
}

/// The signatures that follow their calls, in a group of calls and carriers that outputs
/// answer.
struct PostCall {
    /// A call's index, to the index of the carrier after it whose signature it takes.
    signature: HashMap<usize, usize>,
    /// Every carrier after such a call, taken or not.
    carriers: HashSet<usize>,
}

fn post_call_signatures(items: &[Res<'_>]) -> PostCall {
    let mut found = PostCall {
        signature: HashMap::new(),
        carriers: HashSet::new(),
    };
    let mut group_start = 0;
    while group_start < items.len() {
        if !is_tool_call(&items[group_start]) && !is_detached_carrier(&items[group_start]) {
            group_start += 1;
            continue;
        }
        let mut group_end = group_start;
        let mut has_call = false;
        while group_end < items.len() && (is_tool_call(&items[group_end]) || is_detached_carrier(&items[group_end])) {
            has_call |= is_tool_call(&items[group_end]);
            group_end += 1;
        }
        if !has_call || group_end >= items.len() || !is_tool_output(&items[group_end]) {
            group_start = group_end;
            continue;
        }
        let mut output_end = group_end;
        while output_end < items.len() && is_tool_output(&items[output_end]) {
            output_end += 1;
        }
        if is_tool_call(&items[group_start]) {
            let answered: HashSet<Vec<u8>> = items[group_end..output_end].iter().map(extract_call_id).collect();
            for call_index in group_start..group_end {
                let item = &items[call_index];
                if !is_tool_call(item)
                    || !trimmed(item, SIGNATURE_FIELD).is_empty()
                    || call_index + 1 >= group_end
                    || !is_detached_carrier(&items[call_index + 1])
                {
                    continue;
                }
                let (dir, tgt) = (direction(&items[call_index + 1]), target(&items[call_index + 1]));
                if !dir.is_empty() && (!is(&dir, PREVIOUS) || (!is(&tgt, FUNCTION) && !is(&tgt, ANY))) {
                    continue;
                }
                let mut carrier_end = call_index + 1;
                while carrier_end < group_end && is_detached_carrier(&items[carrier_end]) {
                    found.carriers.insert(carrier_end);
                    carrier_end += 1;
                }
                let call_id = extract_call_id(item);
                if !call_id.is_empty() && answered.contains(&call_id) {
                    found.signature.insert(call_index, call_index + 1);
                }
            }
        }
        group_start = output_end;
    }
    found
}

/// pairOpenAIResponsesReasoningWithFunctionCalls: moves reasoning signatures onto the
/// function calls they belong to (`_cpa_reasoning_signature`, `_cpa_reasoning_summary`).
pub(super) fn pair_reasoning_with_function_calls<'a>(items: &[Res<'a>]) -> Vec<Res<'a>> {
    let post_call = post_call_signatures(items);
    let consumed: HashSet<usize> = post_call.signature.values().copied().collect();

    let mut paired = Vec::with_capacity(items.len());
    let mut index = 0;
    while index < items.len() {
        let item = &items[index];
        if let Some(carrier) = post_call.signature.get(&index).map(|&c| &items[c]) {
            let signature = trimmed(carrier, "encrypted_content");
            if !signature.is_empty() {
                let mut call = item.raw.to_vec();
                gj::set_str(&mut call, SIGNATURE_FIELD, &signature);
                paired.push(owned(&with_source(call, carrier)));
                index += 1;
                continue;
            }
        }
        if consumed.contains(&index) {
            index += 1;
            continue;
        }
        let (dir, tgt) = (direction(item), target(item));
        let can_bind_following = dir.is_empty() || (is(&dir, NEXT) && (is(&tgt, FUNCTION) || is(&tgt, ANY)));
        if item_type(item) == b"reasoning"
            && !post_call.carriers.contains(&index)
            && can_bind_following
            && !contains(&field(item, "id"), b"_detached_after_")
            && index + 1 < items.len()
            && is_tool_call(&items[index + 1])
        {
            let raw_signature = trimmed(item, "encrypted_content");
            if !raw_signature.is_empty() {
                let mut call = items[index + 1].raw.to_vec();
                gj::set_str(&mut call, SIGNATURE_FIELD, &raw_signature);
                let summary = field(item, "summary.0.text");
                if !summary.is_empty() {
                    gj::set_str(&mut call, SUMMARY_FIELD, &summary);
                }
                paired.push(owned(&with_source(call, item)));
                index += 2;
                continue;
            }
        }
        paired.push(item.clone());
        index += 1;
    }
    paired
}

pub(super) fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn message_kind(item: &Res<'_>) -> Vec<u8> {
    let kind = item_type(item);
    if kind.is_empty() && !item.get("role").bytes().is_empty() {
        b"message".to_vec()
    } else {
        kind
    }
}

/// What a carrier asks of the item before it.
struct Previous {
    assistant_message: bool,
    unsigned_call: bool,
}

impl Previous {
    fn read(item: &Res<'_>) -> Self {
        let kind = message_kind(item);
        let call = matches!(kind.as_slice(), b"function_call" | b"custom_tool_call");
        Self {
            assistant_message: kind == b"message" && assistant_visible_text(item).is_some(),
            unsigned_call: call && trimmed(item, SIGNATURE_FIELD).is_empty(),
        }
    }
}

/// reorderOpenAIResponsesDetachedReasoning: in the native Gemini layout a carrier goes
/// before the text or call it signs.
pub(super) fn reorder_detached_reasoning<'a>(items: &[Res<'a>]) -> Vec<Res<'a>> {
    let mut reordered: Vec<Res<'a>> = Vec::with_capacity(items.len());
    // The last item, read once: any number of carriers may move in before it.
    let mut last: Option<Previous> = None;
    for (item_index, item) in items.iter().enumerate() {
        let is_carrier = is_detached_carrier(item);
        let marked_detached = contains(&field(item, "id"), b"_detached_after_");
        if is_carrier && let Some(end) = reordered.len().checked_sub(1) {
            let previous = last.take().unwrap_or_else(|| Previous::read(&reordered[end]));
            let (dir, tgt) = (direction(item), target(item));
            if !dir.is_empty() {
                let (mut paired_text, mut paired_function) = (false, false);
                if end > 0 {
                    let prior = &reordered[end - 1];
                    let (pd, pt) = (direction(prior), target(prior));
                    let binds = is_detached_carrier(prior) && (is(&pd, NEXT) || is(&pd, PREVIOUS));
                    paired_text = binds && (is(&pt, TEXT) || is(&pt, ANY));
                    paired_function = binds && (is(&pt, FUNCTION) || is(&pt, ANY));
                }
                let bind_message = is(&dir, PREVIOUS)
                    && (is(&tgt, TEXT) || is(&tgt, ANY))
                    && previous.assistant_message
                    && !paired_text;
                let bind_function = is(&dir, PREVIOUS)
                    && (is(&tgt, FUNCTION) || is(&tgt, ANY))
                    && previous.unsigned_call
                    && !paired_function;
                if bind_message || bind_function {
                    reordered.insert(end, with_field(item, DIRECTION_FIELD, NEXT.as_bytes()));
                    last = Some(previous);
                    continue;
                }
                reordered.push(item.clone());
                continue;
            }
            let mut is_assistant_message = previous.assistant_message;
            if is_assistant_message && !marked_detached && item_index + 1 < items.len() {
                is_assistant_message = assistant_visible_text(&items[item_index + 1]).is_none();
            }
            let already_paired = end > 0 && {
                let prior = &reordered[end - 1];
                is_detached_carrier(prior) && contains(&field(prior, "id"), b"_detached_after_")
            };
            if !already_paired && (is_assistant_message || (marked_detached && previous.unsigned_call)) {
                reordered.insert(end, item.clone());
                last = Some(previous);
                continue;
            }
        }
        last = None;
        reordered.push(item.clone());
    }
    reordered
}

/// buildOpenAIResponsesFunctionCallPart.
pub(super) fn function_call_part(item: &Res<'_>, signature: &[u8], forward: &HashMap<Vec<u8>, Vec<u8>>) -> Vec<u8> {
    let mut name = field(item, "name").into_owned();
    let namespace = field(item, "namespace");
    if !namespace.is_empty() {
        name = qualify_namespace_name(&namespace, &name);
    }
    let name = map_sanitized_function_name(forward, &name);
    let mut part = br#"{"functionCall":{"name":"","args":{}}}"#.to_vec();
    gj::set_str(&mut part, "functionCall.name", &name);
    gj::set_str(&mut part, "thoughtSignature", signature);
    gj::set_str(&mut part, "functionCall.id", extract_call_id(item));
    if item_type(item) == b"custom_tool_call" {
        let input = item.get("input");
        if !input.exists() {
            gj::set_str(&mut part, "functionCall.args.input", "");
        } else if input.kind == Kind::String {
            gj::set_str(&mut part, "functionCall.args.input", &input.s);
        } else {
            gj::set_raw(&mut part, "functionCall.args.input", &input.raw);
        }
    } else {
        let arguments = field(item, "arguments");
        if !arguments.is_empty() {
            let args = gj::parse(&arguments);
            if args.is_object() || args.is_array() {
                gj::set_raw(&mut part, "functionCall.args", &args.raw);
            } else {
                gj::set_str(&mut part, "functionCall.args.arguments", &arguments);
            }
        }
    }
    part
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_carriers_move_in_before_one_long_message() {
        const CARRIERS: usize = 20_000;
        let message = format!(
            r#"{{"type":"message","role":"assistant","content":"{}"}}"#,
            "x".repeat(1 << 20)
        );
        let carrier = r#"{"type":"reasoning","summary":[],"encrypted_content":"s"}"#;
        let mut raws = vec![message.as_str()];
        raws.extend(vec![carrier; CARRIERS]);
        let items: Vec<Res<'_>> = raws.iter().map(|raw| gj::parse(raw.as_bytes())).collect();
        let reordered = reorder_detached_reasoning(&items);
        assert_eq!(reordered.len(), CARRIERS + 1);
        assert_eq!(item_type(&reordered[CARRIERS]), b"message");
    }

    #[test]
    fn many_calls_take_their_trailing_signatures() {
        const CALLS: usize = 20_000;
        let mut raws: Vec<String> = vec![];
        for i in 0..CALLS {
            raws.push(format!(r#"{{"type":"function_call","call_id":"c{i}","name":"f"}}"#));
            raws.push(r#"{"type":"reasoning","summary":[],"encrypted_content":"s"}"#.to_owned());
        }
        raws.extend((0..CALLS).map(|i| format!(r#"{{"type":"function_call_output","call_id":"c{i}"}}"#)));
        let items: Vec<Res<'_>> = raws.iter().map(|raw| gj::parse(raw.as_bytes())).collect();
        let paired = pair_reasoning_with_function_calls(&items);
        assert_eq!(paired.len(), 2 * CALLS);
        assert_eq!(trimmed(&paired[CALLS - 1], SIGNATURE_FIELD), b"s");
        assert!(is_tool_output(&paired[CALLS]));
    }
}
