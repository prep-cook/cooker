//! Closing a step and building its completed output item.

use super::*;

impl ToResponses {
    /// responsesReasoningItem.
    fn reasoning_item(&self, index: i64) -> Vec<u8> {
        let mut item =
            br#"{"id":"","type":"reasoning","status":"completed","encrypted_content":"","summary":[]}"#.to_vec();
        gj::set_str(&mut item, "id", self.item_id(index));
        let signature = encrypted_content(&self.encrypted.get(&index).cloned().unwrap_or_default());
        if !signature.is_empty() {
            gj::set_str(&mut item, "encrypted_content", &signature);
        }
        gj::set_items(&mut item, "summary", &summary_parts(&[self.summary_text(index)]));
        item
    }

    /// The reasoning summary deltas of an item, joined.
    fn summary_text(&self, index: i64) -> Vec<u8> {
        self.summaries
            .get(&index)
            .map(|parts| parts.concat())
            .unwrap_or_default()
    }

    /// responsesCompletedOutputItem.
    pub(super) fn completed_item(&self, index: i64, kind: &[u8]) -> Option<Vec<u8>> {
        match kind {
            b"model_output" => {
                let mut item =
                    br#"{"id":"","type":"message","status":"completed","role":"assistant","content":[]}"#.to_vec();
                gj::set_str(&mut item, "id", self.item_id(index));
                if let Some(text) = self.texts.get(&index).filter(|t| !t.is_empty()) {
                    let mut part = br#"{"type":"output_text","text":""}"#.to_vec();
                    gj::set_str(&mut part, "text", text);
                    gj::set_items(&mut item, "content", &[part]);
                }
                Some(item)
            }
            b"thought" => Some(self.reasoning_item(index)),
            b"function_call" => {
                let item_id = self.item_id(index);
                let call = self.calls.get(&index);
                if let Some(call) = call.filter(|c| c.custom) {
                    let mut item = br#"{"id":"","type":"custom_tool_call","call_id":"","name":"","input":"","status":"completed"}"#.to_vec();
                    gj::set_str(&mut item, "id", &item_id);
                    gj::set_str(&mut item, "call_id", &call.call_id);
                    if !call.namespace.is_empty() {
                        gj::set_str(&mut item, "namespace", &call.namespace);
                    }
                    gj::set_str(&mut item, "name", &call.name);
                    let input = match &call.patch {
                        Some(patch) => patch.decoder.input().as_bytes().to_vec(),
                        None => unwrap_custom_tool_input(&call_arguments(call)),
                    };
                    gj::set_str(&mut item, "input", &input);
                    return Some(item);
                }
                let mut item =
                    br#"{"id":"","type":"function_call","call_id":"","name":"","arguments":"{}","status":"completed"}"#
                        .to_vec();
                gj::set_str(&mut item, "id", &item_id);
                gj::set_str(&mut item, "call_id", &item_id);
                if let Some(call) = call {
                    gj::set_str(&mut item, "call_id", &call.call_id);
                    if !call.namespace.is_empty() {
                        gj::set_str(&mut item, "namespace", &call.namespace);
                    }
                    gj::set_str(&mut item, "name", &call.name);
                    gj::set_str_no_html(&mut item, "arguments", call_arguments(call));
                }
                Some(item)
            }
            _ => None,
        }
    }

    /// interactionsStepStopToResponses.
    pub(super) fn step_stop(&mut self, root: &Res<'_>) -> Vec<Vec<u8>> {
        let Ok(index) = self.resolve_index(&root.get("index"), &root.get("step"), 0) else {
            return self.failure();
        };
        if let Some(call) = self.calls.get_mut(&index) {
            call.source_stopped = true;
            if call.raw_name.is_empty() {
                call.stop_pending = true;
            }
        }
        let mut updates = vec![];
        if self.item_type(index) == b"function_call" && root.get("step").is_object() {
            updates = self.update_call(index, &root.get("step"), false);
            if self.terminal {
                return updates;
            }
        }
        let item_id = self.item_id(index);
        match self.item_type(index).to_vec().as_slice() {
            b"model_output" => {
                let text = self.texts.get(&index).cloned().unwrap_or_default();
                let mut text_done = br#"{"type":"response.output_text.done","output_index":0,"content_index":0,"item_id":"","text":"","logprobs":[]}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut text_done, "sequence_number", seq);
                gj::set_int(&mut text_done, "output_index", index);
                gj::set_str(&mut text_done, "item_id", &item_id);
                gj::set_str(&mut text_done, "text", &text);
                let mut part = br#"{"type":"response.content_part.done","output_index":0,"content_index":0,"item_id":"","part":{"type":"output_text","text":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut part, "sequence_number", seq);
                gj::set_int(&mut part, "output_index", index);
                gj::set_str(&mut part, "item_id", &item_id);
                gj::set_str(&mut part, "part.text", &text);
                let mut done = br#"{"type":"response.output_item.done","output_index":0,"item":{"id":"","type":"message","status":"completed","role":"assistant","content":[]}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut done, "sequence_number", seq);
                gj::set_int(&mut done, "output_index", index);
                gj::set_str(&mut done, "item.id", &item_id);
                let mut output_text = br#"{"type":"output_text","text":""}"#.to_vec();
                gj::set_str(&mut output_text, "text", &text);
                gj::set_raw(&mut done, "item.content.-1", output_text);
                vec![
                    sse_event("response.output_text.done", &text_done),
                    sse_event("response.content_part.done", &part),
                    sse_event("response.output_item.done", &done),
                ]
            }
            b"function_call" => {
                let call = self.calls.entry(index).or_insert_with(|| Call {
                    id: item_id.clone(),
                    source_stopped: true,
                    ..Call::default()
                });
                if call.raw_name.is_empty() {
                    call.stop_pending = true;
                    return updates;
                }
                let patch_name = self.identities.get(&call.raw_name).is_some_and(|i| i.apply_patch);
                if patch_name && call.patch.is_none() {
                    call.stop_pending = true;
                    return updates;
                }
                if call.item_done {
                    return updates;
                }
                let mut events = updates;
                if let Some(patch) = &mut call.patch {
                    let args = if call.has_snapshot {
                        call.snapshot_arguments.clone()
                    } else {
                        call.arguments.clone()
                    };
                    if call.has_snapshot && gj::valid(&call.arguments) {
                        match CallState::default().finish_arguments(&call.arguments) {
                            Ok((_, input)) if input == call.snapshot_input => {}
                            _ => return self.failure(),
                        }
                    }
                    let finished = patch.finish_arguments(&args);
                    let Ok((tail, input)) = finished else {
                        return self.failure();
                    };
                    events.extend(self.patch_delta(index, &tail));
                    let seq = self.next_seq();
                    let input_done = self.calls[&index]
                        .patch
                        .as_ref()
                        .expect("patch")
                        .input_done(&input, seq);
                    events.push(sse_event("response.custom_tool_call_input.done", &input_done));
                    let item = self
                        .completed_item(index, b"function_call")
                        .expect("function call item");
                    let mut done = br#"{"type":"response.output_item.done"}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut done, "sequence_number", seq);
                    gj::set_int(&mut done, "output_index", index);
                    gj::set_raw(&mut done, "item", item);
                    let call = self.calls.get_mut(&index).expect("present");
                    call.item_done = true;
                    call.arguments_done = true;
                    events.push(sse_event("response.output_item.done", &done));
                    return events;
                }
                if call.custom {
                    let input = unwrap_custom_tool_input(&call.arguments);
                    let (call_id, namespace, name) = (call.call_id.clone(), call.namespace.clone(), call.name.clone());
                    if !call.arguments_done {
                        call.arguments_done = true;
                        let mut payload = br#"{"type":"response.custom_tool_call_input.done","output_index":0,"item_id":"","input":""}"#.to_vec();
                        let seq = self.next_seq();
                        gj::set_int(&mut payload, "sequence_number", seq);
                        gj::set_int(&mut payload, "output_index", index);
                        gj::set_str(&mut payload, "item_id", &item_id);
                        gj::set_str(&mut payload, "input", &input);
                        events.push(sse_event("response.custom_tool_call_input.done", &payload));
                    }
                    let mut done = br#"{"type":"response.output_item.done","output_index":0,"item":{"id":"","type":"custom_tool_call","call_id":"","name":"","input":"","status":"completed"}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut done, "sequence_number", seq);
                    gj::set_int(&mut done, "output_index", index);
                    gj::set_str(&mut done, "item.id", &item_id);
                    gj::set_str(&mut done, "item.call_id", &call_id);
                    if !namespace.is_empty() {
                        gj::set_str(&mut done, "item.namespace", &namespace);
                    }
                    gj::set_str(&mut done, "item.name", &name);
                    gj::set_str(&mut done, "item.input", &input);
                    self.calls.get_mut(&index).expect("present").item_done = true;
                    events.push(sse_event("response.output_item.done", &done));
                    return events;
                }
                let arguments = call_arguments(call);
                let (call_id, namespace, name) = (call.call_id.clone(), call.namespace.clone(), call.name.clone());
                if !call.arguments_done {
                    call.arguments_done = true;
                    let mut payload = br#"{"type":"response.function_call_arguments.done","output_index":0,"item_id":"","arguments":""}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut payload, "sequence_number", seq);
                    gj::set_int(&mut payload, "output_index", index);
                    gj::set_str(&mut payload, "item_id", &item_id);
                    gj::set_str_no_html(&mut payload, "arguments", &arguments);
                    events.push(sse_event("response.function_call_arguments.done", &payload));
                }
                let mut done = br#"{"type":"response.output_item.done","output_index":0,"item":{"id":"","type":"function_call","call_id":"","name":"","arguments":"","status":"completed"}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut done, "sequence_number", seq);
                gj::set_int(&mut done, "output_index", index);
                gj::set_str(&mut done, "item.id", &item_id);
                gj::set_str(&mut done, "item.call_id", &call_id);
                if !namespace.is_empty() {
                    gj::set_str(&mut done, "item.namespace", &namespace);
                }
                gj::set_str(&mut done, "item.name", &name);
                gj::set_str_no_html(&mut done, "item.arguments", &arguments);
                self.calls.get_mut(&index).expect("present").item_done = true;
                events.push(sse_event("response.output_item.done", &done));
                events
            }
            kind => {
                let mut events = vec![];
                if kind == b"thought" {
                    let text = self.summary_text(index);
                    let mut text_done = br#"{"type":"response.reasoning_summary_text.done","item_id":"","output_index":0,"summary_index":0,"text":""}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut text_done, "sequence_number", seq);
                    gj::set_str(&mut text_done, "item_id", &item_id);
                    gj::set_int(&mut text_done, "output_index", index);
                    gj::set_str(&mut text_done, "text", &text);
                    let mut part_done = br#"{"type":"response.reasoning_summary_part.done","item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut part_done, "sequence_number", seq);
                    gj::set_str(&mut part_done, "item_id", &item_id);
                    gj::set_int(&mut part_done, "output_index", index);
                    gj::set_str(&mut part_done, "part.text", &text);
                    events.push(sse_event("response.reasoning_summary_text.done", &text_done));
                    events.push(sse_event("response.reasoning_summary_part.done", &part_done));
                }
                let mut done = br#"{"type":"response.output_item.done","output_index":0,"item":{}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut done, "sequence_number", seq);
                gj::set_int(&mut done, "output_index", index);
                gj::set_raw(&mut done, "item", self.reasoning_item(index));
                events.push(sse_event("response.output_item.done", &done));
                events
            }
        }
    }
}
