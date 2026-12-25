//! Function call items of the Chat to Responses stream.

use super::*;

impl State {
    /// emitToolItem: output_item.added once the call has an ID and a name (or `force`).
    pub(super) fn emit_tool_item(&mut self, key: &str, force: bool, out: &mut Vec<Vec<u8>>) {
        if self.func_item_added.contains(key) {
            return;
        }
        let mut call_id = self.func_call_ids.get(key).cloned().unwrap_or_default();
        let mut name = self
            .index()
            .canonical_name(&self.func_names.get(key).cloned().unwrap_or_default());
        self.func_names.insert(key.to_owned(), name.clone());
        if !force && (call_id.is_empty() || name.is_empty()) {
            return;
        }
        if name.is_empty() {
            let (custom, ok) = self.index().single_custom_name();
            if ok {
                name = custom;
                self.func_names.insert(key.to_owned(), name.clone());
            }
        }
        if self.index().is_apply_patch(&name) && self.func_conflicts.contains(key) {
            self.fail("conflicting apply_patch call identity".into(), out);
            return;
        }
        if call_id.is_empty() {
            call_id = format!(
                "call_{}_{}",
                String::from_utf8_lossy(&self.response_id),
                key.replace(':', "_")
            )
            .into_bytes();
            self.func_call_ids.insert(key.to_owned(), call_id.clone());
        }
        let output_index = self.func_output_ix.get(key).copied().unwrap_or(0);
        let custom = self.index().custom.contains(&name);
        self.func_item_custom.insert(key.to_owned(), custom);
        let (template, id): (&[u8], Vec<u8>) = if custom {
            if self.index().is_apply_patch(&name) {
                let d = &self.index().by_chat[&name];
                let call = CallState {
                    item_id: with_prefix(b"ctc_", &call_id),
                    call_id: call_id.clone(),
                    name: d.local_name.clone(),
                    namespace: d.namespace.clone(),
                    output_index,
                    ..Default::default()
                };
                self.patch_calls.insert(key.to_owned(), call);
            }
            (
                br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"custom_tool_call","status":"in_progress","input":"","call_id":"","name":""}}"#,
                with_prefix(b"ctc_", &call_id),
            )
        } else {
            (
                br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"function_call","status":"in_progress","arguments":"","call_id":"","name":""}}"#,
                with_prefix(b"fc_", &call_id),
            )
        };
        let mut payload = template.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_int(&mut payload, "output_index", output_index);
        gj::set_str(&mut payload, "item.id", &id);
        gj::set_str(&mut payload, "item.call_id", &call_id);
        self.index().apply_identity(&mut payload, &name, "item");
        out.push(event("response.output_item.added", &payload));
        self.func_item_added.insert(key.to_owned());
    }

    /// emitPendingFunctionArgs.
    pub(super) fn emit_pending_args(&mut self, key: &str, out: &mut Vec<Vec<u8>>) {
        if !self.func_item_added.contains(key) || self.tool_error.is_some() {
            return;
        }
        let sent = self.func_args_sent.get(key).copied().unwrap_or(0);
        let Some(args) = self.func_args.get(key).filter(|a| a.len() > sent).cloned() else {
            return;
        };
        let delta = &args[sent..];
        if self.func_item_custom.get(key).copied().unwrap_or(false) {
            if self.patch_calls.contains_key(key) {
                let result = self.patch_calls.get_mut(key).unwrap().push_arguments(delta);
                match result {
                    Err(err) => self.fail(err, out),
                    Ok(patch_delta) if !patch_delta.is_empty() => {
                        let seq = self.next_seq();
                        let payload = self.patch_calls[key].input_delta(&patch_delta, seq);
                        out.push(event("response.custom_tool_call_input.delta", &payload));
                    }
                    Ok(_) => {}
                }
                self.func_args_sent.insert(key.to_owned(), args.len());
            }
            return;
        }
        let call_id = self.func_call_ids.get(key).cloned().unwrap_or_default();
        let mut payload = br#"{"type":"response.function_call_arguments.delta","sequence_number":0,"item_id":"","output_index":0,"delta":""}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_str(&mut payload, "item_id", with_prefix(b"fc_", &call_id));
        gj::set_int(
            &mut payload,
            "output_index",
            self.func_output_ix.get(key).copied().unwrap_or(0),
        );
        gj::set_str_no_html(&mut payload, "delta", delta);
        out.push(event("response.function_call_arguments.delta", &payload));
        self.func_args_sent.insert(key.to_owned(), args.len());
    }

    pub(super) fn tool_call(&mut self, choice_index: i64, call: &Res<'_>, out: &mut Vec<Vec<u8>>) -> bool {
        let key = format!("{choice_index}:{}", call.get("index").int());
        if !self.func_args.contains_key(&key) {
            self.func_args.insert(key.clone(), vec![]);
            let output_index = self.alloc_output_index();
            self.func_output_ix.insert(key.clone(), output_index);
        }
        let new_id = call.get("id").bytes().into_owned();
        let name_chunk = call.get("function.name").bytes().into_owned();
        let new_name = self.index().canonical_name(&name_chunk);
        let old_id = self.func_call_ids.get(&key).cloned().unwrap_or_default();
        let old_name = self
            .index()
            .canonical_name(&self.func_names.get(&key).cloned().unwrap_or_default());
        if !new_id.is_empty() && !old_id.is_empty() && new_id != old_id {
            self.func_conflicts.insert(key.clone());
        }
        if (self.index().is_apply_patch(&old_name) || self.index().is_apply_patch(&new_name))
            && (self.func_conflicts.contains(&key)
                || (!new_name.is_empty() && !old_name.is_empty() && new_name != old_name))
        {
            self.fail("conflicting apply_patch call identity".into(), out);
            return false;
        }
        if !new_id.is_empty() && old_id.is_empty() {
            self.func_call_ids.insert(key.clone(), new_id);
        }
        if !name_chunk.is_empty() && !self.func_item_added.contains(&key) {
            self.func_names.insert(key.clone(), name_chunk);
        }
        let args = call.get("function.arguments");
        let args_text = args.bytes();
        if args.exists() && !args_text.is_empty() {
            self.func_args.get_mut(&key).unwrap().extend_from_slice(&args_text);
        }
        self.emit_tool_item(&key, false, out);
        self.emit_pending_args(&key, out);
        self.tool_error.is_none()
    }
}
