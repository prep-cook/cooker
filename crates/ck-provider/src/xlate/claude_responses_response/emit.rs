//! Output items as stream events.

use super::*;

impl State {
    pub(super) fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    pub(super) fn allocate(&mut self) -> i64 {
        let i = self.next_output_index;
        self.next_output_index += 1;
        i
    }

    pub(super) fn message_output_index(&mut self) -> i64 {
        if self.message_output_index < 0 {
            self.message_output_index = self.allocate();
        }
        self.message_output_index
    }

    pub(super) fn function_output_index(&mut self, idx: i64) -> i64 {
        if let Some(&i) = self.func_output_indices.get(&idx) {
            return i;
        }
        let i = self.allocate();
        self.func_output_indices.insert(idx, i);
        i
    }

    pub(super) fn call_id(&self, idx: i64) -> Vec<u8> {
        self.func_call_ids.get(&idx).cloned().unwrap_or_default()
    }

    pub(super) fn name(&self, idx: i64) -> Vec<u8> {
        self.func_names.get(&idx).cloned().unwrap_or_default()
    }

    pub(super) fn finalize_web_search(&mut self, i: usize, status: &'static str) -> Vec<Vec<u8>> {
        if self.web[i].emitted {
            return vec![];
        }
        self.web[i].emitted = true;
        self.web[i].status = status;
        let mut done =
            br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut done, "sequence_number", seq);
        gj::set_int(&mut done, "output_index", self.web[i].output_index);
        let mut rendered = self.web[i].render();
        gj::set_str(&mut rendered, "status", status);
        gj::set_raw(&mut done, "item", rendered);
        vec![event("response.output_item.done", &done)]
    }

    /// failToolInput: the first failure ends the response with `response.failed`.
    pub(super) fn fail_tool_input(&mut self) -> Vec<Vec<u8>> {
        if self.tool_error {
            return vec![];
        }
        self.tool_error = true;
        let seq = self.next_seq();
        vec![event(
            "response.failed",
            &crate::xlate::apply_patch::failure(&self.response_id, seq),
        )]
    }

    pub(super) fn emit_func_item(&mut self, idx: i64, force: bool) -> Result<Vec<Vec<u8>>, Error> {
        if self.func_item_added.contains(&idx) || self.tool_error {
            return Ok(vec![]);
        }
        let mut name = self.name(idx);
        let mut call_id = self.call_id(idx);
        if force && name.is_empty() && self.tools.winners.len() == 1 {
            let identities: Vec<Vec<u8>> = self.tools.winners.keys().cloned().collect();
            for identity in identities {
                if self.tools.is_apply_patch(&identity) {
                    name = self.tools.names.claude_name(&identity);
                    self.func_names.insert(idx, name.clone());
                }
            }
        }
        if self.tools.is_apply_patch(&name)
            && (self.func_identity_conflicts.contains(&idx) || self.func_snapshot_errors.contains(&idx))
        {
            return Ok(self.fail_tool_input());
        }
        if !force && (name.is_empty() || call_id.is_empty()) {
            return Ok(vec![]);
        }
        if call_id.is_empty() {
            call_id = format!("call_{}_{idx}", String::from_utf8_lossy(&self.response_id)).into_bytes();
            self.func_call_ids.insert(idx, call_id.clone());
        }
        let custom = self.tools.winner(&name).is_some_and(|w| w.custom);
        self.func_custom.insert(idx, custom);
        let output_index = self.function_output_index(idx);
        if self.tools.is_tool_search(&name) {
            self.func_item_added.insert(idx);
            let seq = self.next_seq();
            let item = tool_search_call_item(&call_id, "in_progress", b"");
            return Ok(vec![tool_search_call_event(
                "response.output_item.added",
                seq,
                output_index,
                &item,
            )]);
        }
        let (mut item, prefix): (Vec<u8>, &[u8]) = if custom {
            (br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"in_progress","input":"","call_id":"","name":""}}"#.to_vec(), b"ctc_")
        } else {
            (br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"in_progress","arguments":"","call_id":"","name":""}}"#.to_vec(), b"fc_")
        };
        let item_id = [prefix, &call_id].concat();
        if custom && self.tools.is_apply_patch(&name) {
            let winner = self.tools.winner(&name);
            let call = CallState {
                item_id: item_id.clone(),
                call_id: call_id.clone(),
                name: winner.map(|w| w.local_name.clone()).unwrap_or_default(),
                namespace: winner.map(|w| w.namespace.clone()).unwrap_or_default(),
                output_index,
                ..CallState::default()
            };
            self.patch_calls.insert(idx, call);
        }
        gj::set_str(&mut item, "item.id", &item_id);
        gj::set_str(&mut item, "item.call_id", &call_id);
        item = self.tools.identity(item, &self.request, &name, "item");
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", output_index);
        self.func_item_added.insert(idx);
        Ok(vec![event("response.output_item.added", &item)])
    }

    pub(super) fn emit_pending_args(&mut self, idx: i64) -> Vec<Vec<u8>> {
        if !self.func_item_added.contains(&idx) || self.tool_error || self.tools.is_tool_search(&self.name(idx)) {
            return vec![];
        }
        let sent = self.func_args_sent.get(&idx).copied().unwrap_or(0);
        let Some(buf) = self.func_args.get(&idx).filter(|b| b.len() > sent) else {
            return vec![];
        };
        let fragment = buf[sent..].to_vec();
        self.func_args_sent.insert(idx, buf.len());
        if self.func_custom.get(&idx).copied().unwrap_or(false) {
            let Some(call) = self.patch_calls.get_mut(&idx) else {
                return vec![];
            };
            return match call.push_arguments(&fragment) {
                Err(_) => self.fail_tool_input(),
                Ok(delta) if delta.is_empty() => vec![],
                Ok(delta) => {
                    let seq = self.next_seq();
                    let payload = self.patch_calls[&idx].input_delta(&delta, seq);
                    vec![event("response.custom_tool_call_input.delta", &payload)]
                }
            };
        }
        let mut msg = br#"{"type":"response.function_call_arguments.delta","sequence_number":0,"item_id":"","output_index":0,"delta":""}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut msg, "sequence_number", seq);
        gj::set_str(&mut msg, "item_id", [&b"fc_"[..], &self.call_id(idx)].concat());
        let output_index = self.function_output_index(idx);
        gj::set_int(&mut msg, "output_index", output_index);
        gj::set_str_no_html(&mut msg, "delta", fragment);
        vec![event("response.function_call_arguments.delta", &msg)]
    }

    pub(super) fn finalize_func_item(&mut self, idx: i64, status: &'static str) -> Result<Vec<Vec<u8>>, Error> {
        if self.func_item_done.contains(&idx) || self.tool_error {
            return Ok(vec![]);
        }
        let mut out = self.emit_func_item(idx, true)?;
        out.extend(self.emit_pending_args(idx));
        if self.tool_error {
            return Ok(out);
        }
        self.func_item_done.insert(idx);
        self.func_item_status.insert(idx, status);
        let output_index = self.function_output_index(idx);
        let custom = self.func_custom.get(&idx).copied().unwrap_or(false);
        let mut args = self.func_args.get(&idx).cloned().unwrap_or_default();
        let mut call_id = self.call_id(idx);
        if call_id.is_empty() {
            call_id = self.current_fc_id.clone();
        }
        let name = self.name(idx);
        if self.tools.is_tool_search(&name) {
            let status = tool_search_call_status(status, &args);
            self.func_item_status.insert(idx, status);
            let seq = self.next_seq();
            let item = tool_search_call_item(&call_id, status, &args);
            out.push(tool_search_call_event(
                "response.output_item.done",
                seq,
                output_index,
                &item,
            ));
            self.in_func_block = false;
            return Ok(out);
        }
        if !custom && args.is_empty() && status == "completed" {
            args = b"{}".to_vec();
        }
        let id = [&b"ctc_"[..], &call_id].concat();
        let mut input = vec![];
        if custom {
            let snapshot = self.func_input_snapshot.get(&idx).cloned().unwrap_or_default();
            if let Some(call) = self.patch_calls.get_mut(&idx) {
                let (tail, full) = match finish_patch_arguments(call, &args, &snapshot) {
                    Ok(done) => done,
                    Err(_) => {
                        out.extend(self.fail_tool_input());
                        return Ok(out);
                    }
                };
                input = full.into_bytes();
                if !tail.is_empty() {
                    let seq = self.next_seq();
                    let payload = self.patch_calls[&idx].input_delta(&tail, seq);
                    out.push(event("response.custom_tool_call_input.delta", &payload));
                }
            } else {
                input = unwrap_custom_tool_input(&args);
            }
        }
        let first_done = self.func_args_done.insert(idx);
        if custom {
            if first_done && self.patch_calls.contains_key(&idx) {
                let seq = self.next_seq();
                let payload = self.patch_calls[&idx].input_done(&String::from_utf8_lossy(&input), seq);
                out.push(event("response.custom_tool_call_input.done", &payload));
            } else if first_done {
                let mut done = br#"{"type":"response.custom_tool_call_input.done","sequence_number":0,"item_id":"","output_index":0,"input":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut done, "sequence_number", seq);
                gj::set_str(&mut done, "item_id", &id);
                gj::set_int(&mut done, "output_index", output_index);
                gj::set_str(&mut done, "input", &input);
                out.push(event("response.custom_tool_call_input.done", &done));
            }
            let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item, "sequence_number", seq);
            gj::set_int(&mut item, "output_index", output_index);
            gj::set_str(&mut item, "item.id", &id);
            gj::set_str(&mut item, "item.status", status);
            gj::set_str(&mut item, "item.input", &input);
            gj::set_str(&mut item, "item.call_id", &call_id);
            item = self.tools.identity(item, &self.request, &name, "item");
            out.push(event("response.output_item.done", &item));
        } else {
            let id = [&b"fc_"[..], &call_id].concat();
            if first_done {
                let mut done = br#"{"type":"response.function_call_arguments.done","sequence_number":0,"item_id":"","output_index":0,"arguments":""}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut done, "sequence_number", seq);
                gj::set_str(&mut done, "item_id", &id);
                gj::set_int(&mut done, "output_index", output_index);
                gj::set_str_no_html(&mut done, "arguments", &args);
                out.push(event("response.function_call_arguments.done", &done));
            }
            let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item, "sequence_number", seq);
            gj::set_int(&mut item, "output_index", output_index);
            gj::set_str(&mut item, "item.id", &id);
            gj::set_str(&mut item, "item.status", status);
            gj::set_str_no_html(&mut item, "item.arguments", &args);
            gj::set_str(&mut item, "item.call_id", &call_id);
            item = self.tools.identity(item, &self.request, &name, "item");
            out.push(event("response.output_item.done", &item));
        }
        self.in_func_block = false;
        Ok(out)
    }

    pub(super) fn finalize_reasoning_deltas(&mut self) -> Vec<Vec<u8>> {
        if !self.reasoning_active || self.reasoning_deltas_done {
            return vec![];
        }
        self.reasoning_deltas_done = true;
        let full = self.reasoning.clone();
        let mut text = br#"{"type":"response.reasoning_summary_text.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"text":""}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut text, "sequence_number", seq);
        gj::set_str(&mut text, "item_id", &self.reasoning_item_id);
        gj::set_int(&mut text, "output_index", self.reasoning_index);
        gj::set_str(&mut text, "text", &full);
        let mut part = br#"{"type":"response.reasoning_summary_part.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut part, "sequence_number", seq);
        gj::set_str(&mut part, "item_id", &self.reasoning_item_id);
        gj::set_int(&mut part, "output_index", self.reasoning_index);
        gj::set_str(&mut part, "part.text", &full);
        vec![
            event("response.reasoning_summary_text.done", &text),
            event("response.reasoning_summary_part.done", &part),
        ]
    }

    pub(super) fn finalize_reasoning_item(&mut self, status: &'static str) -> Vec<Vec<u8>> {
        if !self.reasoning_active && self.reasoning_item_id.is_empty() {
            return vec![];
        }
        let mut out = self.finalize_reasoning_deltas();
        let full = self.reasoning.clone();
        let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","status":"completed","encrypted_content":"","summary":[]}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", self.reasoning_index);
        gj::set_str(&mut item, "item.id", &self.reasoning_item_id);
        gj::set_str(&mut item, "item.status", status);
        gj::set_str(&mut item, "item.encrypted_content", &self.reasoning_signature);
        let mut summary = br#"{"type":"summary_text","text":""}"#.to_vec();
        gj::set_str(&mut summary, "text", &full);
        gj::set_items(&mut item, "item.summary", &[summary]);
        out.push(event("response.output_item.done", &item));
        self.reasoning_items.push(ReasoningItem {
            id: std::mem::take(&mut self.reasoning_item_id),
            output_index: self.reasoning_index,
            text: full,
            signature: std::mem::take(&mut self.reasoning_signature),
            status,
        });
        self.reasoning_active = false;
        self.reasoning.clear();
        self.reasoning_index = -1;
        out
    }

    pub(super) fn finalize_message(&mut self) -> Vec<Vec<u8>> {
        if !self.message_open {
            return vec![];
        }
        let full = self.text.clone();
        let output_index = self.message_output_index();
        let status = output_status(&self.stop_reason);
        let annotations = annotations_json(&self.annotations);
        let mut done = br#"{"type":"response.output_text.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"text":"","logprobs":[]}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut done, "sequence_number", seq);
        gj::set_str(&mut done, "item_id", &self.current_msg_id);
        gj::set_int(&mut done, "output_index", output_index);
        gj::set_str(&mut done, "text", &full);
        let mut part = br#"{"type":"response.content_part.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut part, "sequence_number", seq);
        gj::set_str(&mut part, "item_id", &self.current_msg_id);
        gj::set_int(&mut part, "output_index", output_index);
        gj::set_str(&mut part, "part.text", &full);
        if !self.annotations.is_empty() {
            gj::set_raw(&mut part, "part.annotations", &annotations);
        }
        let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", output_index);
        gj::set_str(&mut item, "item.id", &self.current_msg_id);
        gj::set_str(&mut item, "item.status", status);
        gj::set_str(&mut item, "item.content.0.text", &full);
        if !self.annotations.is_empty() {
            gj::set_raw(&mut item, "item.content.0.annotations", &annotations);
        }
        self.message_items.push(MessageItem {
            id: std::mem::take(&mut self.current_msg_id),
            output_index,
            text: full,
            annotations: std::mem::take(&mut self.annotations),
            status,
        });
        self.in_text_block = false;
        self.message_open = false;
        self.content_part_open = false;
        self.message_output_index = -1;
        self.text.clear();
        vec![
            event("response.output_text.done", &done),
            event("response.content_part.done", &part),
            event("response.output_item.done", &item),
        ]
    }

    pub(super) fn reset(&mut self) {
        self.text.clear();
        self.annotations.clear();
        self.message_items.clear();
        self.reasoning.clear();
        self.reasoning_active = false;
        self.reasoning_deltas_done = false;
        self.next_output_index = 0;
        self.in_text_block = false;
        self.in_func_block = false;
        self.message_open = false;
        self.content_part_open = false;
        self.current_msg_id.clear();
        self.current_fc_id.clear();
        self.message_output_index = -1;
        self.reasoning_item_id.clear();
        self.reasoning_signature.clear();
        self.reasoning_index = -1;
        self.reasoning_items.clear();
        self.stop_reason.clear();
        self.func_item_added.clear();
        self.func_args_sent.clear();
        self.func_block_stopped.clear();
        self.func_args.clear();
        self.func_args_done.clear();
        self.func_item_done.clear();
        self.func_item_status.clear();
        self.func_names.clear();
        self.func_call_ids.clear();
        self.func_custom.clear();
        self.func_output_indices.clear();
        self.patch_calls.clear();
        self.func_input_snapshot.clear();
        self.func_snapshot_errors.clear();
        self.func_identity_conflicts.clear();
        self.usage = Usage::default();
    }
}
