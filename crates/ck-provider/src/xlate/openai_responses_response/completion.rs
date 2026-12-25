//! Closing the open items and the completed event of the stream.

use super::*;

impl State {
    /// canFinalizeResponse: a finish reason, at least one message or tool item, every one
    /// of them done, and no open reasoning.
    pub(super) fn can_finalize_response(&self) -> bool {
        self.tool_error.is_none()
            && !self.finish_reason.is_empty()
            && !(self.msg_item_added.is_empty() && self.func_item_added.is_empty())
            && self.msg_item_added.iter().all(|i| self.msg_item_done.contains(i))
            && self.func_item_added.iter().all(|k| self.func_item_done.contains(k))
            && self.reasoning_id.is_empty()
    }

    /// finalizeOpenItems: messages, reasoning, then tool calls in output order.
    pub(super) fn finalize_open_items(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.tool_error.is_some() {
            return;
        }
        let mut messages: Vec<i64> = self.msg_item_added.iter().copied().collect();
        messages.sort_by_key(|i| self.msg_output_ix.get(i).copied().unwrap_or(0));
        for index in messages {
            self.message_done(index, out);
        }
        if !self.reasoning_id.is_empty() {
            self.stop_reasoning(out);
        }
        let mut keys: Vec<String> = self.func_args.keys().cloned().collect();
        keys.sort_by(|a, b| {
            let (l, r) = (self.func_output_ix[a], self.func_output_ix[b]);
            l.cmp(&r).then_with(|| a.cmp(b))
        });
        let incomplete = incomplete_details(&self.finish_reason).is_some();
        let explicit_finish = self.finish_reason == b"tool_calls" || self.finish_reason == b"stop";
        for key in keys {
            if self.func_item_done.contains(&key) {
                continue;
            }
            let buffer = self.func_args.get(&key).cloned().unwrap_or_default();
            let has_args = !buffer.is_empty();
            let mut name = self
                .index()
                .canonical_name(&self.func_names.get(&key).cloned().unwrap_or_default());
            if name.is_empty() {
                name = self.index().single_custom_name().0;
            }
            if !self.index().is_apply_patch(&name)
                && self.finish_reason.is_empty()
                && (!has_args || !gj::valid(&buffer))
            {
                continue;
            }
            self.emit_tool_item(&key, true, out);
            self.emit_pending_args(&key, out);
            if self.tool_error.is_some() {
                return;
            }
            let call_id = self.func_call_ids.get(&key).cloned().unwrap_or_default();
            if call_id.is_empty() || self.func_item_done.contains(&key) {
                continue;
            }
            let output_index = self.func_output_ix[&key];
            let args: Vec<u8> = if has_args {
                buffer
            } else if incomplete || !explicit_finish {
                vec![]
            } else {
                b"{}".to_vec()
            };
            let tool_status = if incomplete { "incomplete" } else { "completed" };
            let names = self.func_names.get(&key).cloned().unwrap_or_default();
            if self.func_item_custom.get(&key).copied().unwrap_or(false) {
                let input;
                if self.patch_calls.contains_key(&key) {
                    let result = self.patch_calls.get_mut(&key).unwrap().finish_arguments(&args);
                    let (tail, full) = match result {
                        Ok(r) => r,
                        Err(err) => {
                            self.fail(err, out);
                            return;
                        }
                    };
                    if !tail.is_empty() {
                        let seq = self.next_seq();
                        let payload = self.patch_calls[&key].input_delta(&tail, seq);
                        out.push(event("response.custom_tool_call_input.delta", &payload));
                    }
                    let seq = self.next_seq();
                    let payload = self.patch_calls[&key].input_done(&full, seq);
                    out.push(event("response.custom_tool_call_input.done", &payload));
                    input = full.into_bytes();
                } else {
                    input = unwrap_custom_tool_input(&args);
                    let mut payload = br#"{"type":"response.custom_tool_call_input.done","sequence_number":0,"item_id":"","output_index":0,"input":""}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut payload, "sequence_number", seq);
                    gj::set_str(&mut payload, "item_id", with_prefix(b"ctc_", &call_id));
                    gj::set_int(&mut payload, "output_index", output_index);
                    gj::set_str(&mut payload, "input", &input);
                    out.push(event("response.custom_tool_call_input.done", &payload));
                }
                let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut item, "sequence_number", seq);
                gj::set_int(&mut item, "output_index", output_index);
                gj::set_str(&mut item, "item.id", with_prefix(b"ctc_", &call_id));
                gj::set_str(&mut item, "item.status", tool_status);
                gj::set_str(&mut item, "item.input", &input);
                gj::set_str(&mut item, "item.call_id", &call_id);
                self.index().apply_identity(&mut item, &names, "item");
                out.push(event("response.output_item.done", &item));
                self.func_item_done.insert(key);
                continue;
            }
            let mut done = br#"{"type":"response.function_call_arguments.done","sequence_number":0,"item_id":"","output_index":0,"arguments":""}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut done, "sequence_number", seq);
            gj::set_str(&mut done, "item_id", with_prefix(b"fc_", &call_id));
            gj::set_int(&mut done, "output_index", output_index);
            gj::set_str_no_html(&mut done, "arguments", &args);
            out.push(event("response.function_call_arguments.done", &done));
            let mut item = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut item, "sequence_number", seq);
            gj::set_int(&mut item, "output_index", output_index);
            gj::set_str(&mut item, "item.id", with_prefix(b"fc_", &call_id));
            gj::set_str(&mut item, "item.status", tool_status);
            gj::set_str_no_html(&mut item, "item.arguments", &args);
            gj::set_str(&mut item, "item.call_id", &call_id);
            self.index().apply_identity(&mut item, &names, "item");
            out.push(event("response.output_item.done", &item));
            self.func_item_done.insert(key);
        }
    }

    /// buildResponsesCompletedEvent.
    pub(super) fn completed_event(&mut self) -> Vec<u8> {
        let incomplete = incomplete_details(&self.finish_reason);
        let event_type = if incomplete.is_some() {
            "response.incomplete"
        } else {
            "response.completed"
        };
        let mut completed = br#"{"type":"","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"","background":false,"error":null}}"#.to_vec();
        gj::set_str(&mut completed, "type", event_type);
        let seq = self.next_seq();
        gj::set_int(&mut completed, "sequence_number", seq);
        gj::set_str(&mut completed, "response.id", &self.response_id);
        gj::set_int(&mut completed, "response.created_at", self.created);
        gj::set_str(&mut completed, "response.status", status(&self.finish_reason));
        if let Some(details) = incomplete {
            gj::set_raw(&mut completed, "response.incomplete_details", details);
        }
        copy_request_fields(&mut completed, &self.request, "response.", Echo::default());

        let item_status = status(&self.finish_reason);
        let mut items: Vec<(i64, Vec<u8>)> = vec![];
        for (id, text, index) in &self.reasonings {
            let mut item = br#"{"id":"","type":"reasoning","summary":[{"type":"summary_text","text":""}]}"#.to_vec();
            gj::set_str(&mut item, "id", id);
            gj::set_str(&mut item, "summary.0.text", text);
            items.push((*index, item));
        }
        for &index in &self.msg_item_added {
            let mut item = br#"{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}"#.to_vec();
            gj::set_str(&mut item, "id", self.message_id(index));
            gj::set_str(&mut item, "status", item_status);
            gj::set_str(
                &mut item,
                "content.0.text",
                self.msg_text.get(&index).cloned().unwrap_or_default(),
            );
            items.push((self.msg_output_ix.get(&index).copied().unwrap_or(0), item));
        }
        for (key, args) in &self.func_args {
            if !self.func_item_done.contains(key) {
                continue;
            }
            let call_id = self.func_call_ids.get(key).cloned().unwrap_or_default();
            let name = self.func_names.get(key).cloned().unwrap_or_default();
            let mut item;
            if self.func_item_custom.get(key).copied().unwrap_or(false) {
                item = br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#
                    .to_vec();
                gj::set_str(&mut item, "id", with_prefix(b"ctc_", &call_id));
                gj::set_str(&mut item, "status", item_status);
                let input = match self.patch_calls.get(key) {
                    Some(call) => call.decoder.input().as_bytes().to_vec(),
                    None => unwrap_custom_tool_input(args),
                };
                gj::set_str(&mut item, "input", &input);
            } else {
                item =
                    br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", with_prefix(b"fc_", &call_id));
                gj::set_str(&mut item, "status", item_status);
                gj::set_str_no_html(&mut item, "arguments", args);
            }
            gj::set_str(&mut item, "call_id", &call_id);
            self.index().apply_identity(&mut item, &name, "");
            items.push((self.func_output_ix[key], item));
        }
        items.sort_by_key(|(index, _)| *index);
        if !items.is_empty() {
            let raws: Vec<Vec<u8>> = items.into_iter().map(|(_, raw)| raw).collect();
            gj::set_raw(&mut completed, "response.output", gj::join(&raws));
        }
        if self.usage_seen {
            gj::set_int(&mut completed, "response.usage.input_tokens", self.prompt_tokens);
            gj::set_int(
                &mut completed,
                "response.usage.input_tokens_details.cached_tokens",
                self.cached_tokens,
            );
            gj::set_int(&mut completed, "response.usage.output_tokens", self.completion_tokens);
            if self.reasoning_tokens > 0 {
                gj::set_int(
                    &mut completed,
                    "response.usage.output_tokens_details.reasoning_tokens",
                    self.reasoning_tokens,
                );
            }
            let total = if self.total_tokens == 0 {
                self.prompt_tokens.wrapping_add(self.completion_tokens)
            } else {
                self.total_tokens
            };
            gj::set_int(&mut completed, "response.usage.total_tokens", total);
        }
        event(event_type, &completed)
    }

    pub(super) fn usage(&mut self, usage: &Res<'_>) {
        let mut take = |paths: &[&str], slot: &mut i64| {
            if let Some(v) = paths.iter().map(|p| usage.get(*p)).find(Res::exists) {
                *slot = v.int();
                self.usage_seen = true;
            }
        };
        let mut values = (
            self.prompt_tokens,
            self.cached_tokens,
            self.completion_tokens,
            self.reasoning_tokens,
            self.total_tokens,
        );
        take(&["prompt_tokens"], &mut values.0);
        take(&["prompt_tokens_details.cached_tokens"], &mut values.1);
        take(&["completion_tokens", "output_tokens"], &mut values.2);
        take(
            &[
                "output_tokens_details.reasoning_tokens",
                "completion_tokens_details.reasoning_tokens",
            ],
            &mut values.3,
        );
        take(&["total_tokens"], &mut values.4);
        (
            self.prompt_tokens,
            self.cached_tokens,
            self.completion_tokens,
            self.reasoning_tokens,
            self.total_tokens,
        ) = values;
    }
}
