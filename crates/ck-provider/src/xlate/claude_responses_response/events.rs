//! Claude stream events turned into Responses events.

use super::*;

impl State {
    pub(super) fn convert(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error> {
        if self.completed || self.tool_error {
            return Ok(vec![]);
        }
        let Some(rest) = line.strip_prefix(b"data:") else {
            return Ok(vec![]);
        };
        let payload = trim_space(rest).to_vec();
        let root = gj::parse(&payload);
        let mut out = vec![];
        match &*root.get("type").bytes() {
            b"message_start" => {
                let msg = root.get("message");
                if !msg.exists() {
                    return Ok(out);
                }
                self.response_id = msg.get("id").bytes().into_owned();
                self.created_at = now_unix();
                self.reset();
                self.usage.merge(&msg.get("usage"));
                let mut model = common::request_model_name(&self.original, &self.translated);
                if model.is_empty() {
                    model = self.model.clone();
                }
                for (name, template) in [
                    ("response.created", &br#"{"type":"response.created","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","background":false,"error":null,"output":[]}}"#[..]),
                    ("response.in_progress", br#"{"type":"response.in_progress","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"in_progress","output":[]}}"#),
                ] {
                    let mut ev = template.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut ev, "sequence_number", seq);
                    gj::set_str(&mut ev, "response.id", &self.response_id);
                    gj::set_int(&mut ev, "response.created_at", self.created_at);
                    if !model.is_empty() {
                        gj::set_str(&mut ev, "response.model", &model);
                    }
                    out.push(event(name, &ev));
                }
            }
            b"content_block_start" => self.block_start(&root, &mut out)?,
            b"content_block_delta" => {
                let d = root.get("delta");
                if !d.exists() {
                    return Ok(out);
                }
                match &*d.get("type").bytes() {
                    b"text_delta" => {
                        let t = d.get("text");
                        if t.exists() {
                            let text = t.bytes().into_owned();
                            let mut msg = br#"{"type":"response.output_text.delta","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"delta":"","logprobs":[]}"#.to_vec();
                            let seq = self.next_seq();
                            gj::set_int(&mut msg, "sequence_number", seq);
                            gj::set_str(&mut msg, "item_id", &self.current_msg_id);
                            let index = self.message_output_index();
                            gj::set_int(&mut msg, "output_index", index);
                            gj::set_str(&mut msg, "delta", &text);
                            out.push(event("response.output_text.delta", &msg));
                            self.text.extend_from_slice(&text);
                        }
                    }
                    b"input_json_delta" => {
                        let idx = root.get("index").int();
                        let pj = d.get("partial_json");
                        if let Some(&w) = self.web_by_block.get(&idx) {
                            if pj.exists() {
                                self.web[w].input.extend_from_slice(&pj.bytes());
                            }
                            return Ok(vec![]);
                        }
                        if pj.exists() {
                            self.func_args.entry(idx).or_default().extend_from_slice(&pj.bytes());
                            out.extend(self.emit_pending_args(idx));
                        }
                    }
                    b"thinking_delta" => {
                        let t = d.get("thinking");
                        if self.reasoning_active && t.exists() {
                            let text = t.bytes().into_owned();
                            self.reasoning.extend_from_slice(&text);
                            let mut msg = br#"{"type":"response.reasoning_summary_text.delta","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"delta":""}"#.to_vec();
                            let seq = self.next_seq();
                            gj::set_int(&mut msg, "sequence_number", seq);
                            gj::set_str(&mut msg, "item_id", &self.reasoning_item_id);
                            gj::set_int(&mut msg, "output_index", self.reasoning_index);
                            gj::set_str(&mut msg, "delta", &text);
                            out.push(event("response.reasoning_summary_text.delta", &msg));
                        }
                    }
                    b"signature_delta" => {
                        let sig = d.get("signature").bytes();
                        if self.reasoning_active && !sig.is_empty() {
                            self.reasoning_signature = sig.into_owned();
                        }
                        return Ok(vec![]);
                    }
                    b"citations_delta" => {
                        let citation = d.get("citation");
                        if citation.exists()
                            && let Some(v) = citation.value_json()
                        {
                            self.annotations.push(v);
                        }
                        return Ok(vec![]);
                    }
                    _ => {}
                }
            }
            b"content_block_stop" => {
                self.func_block_stopped.insert(root.get("index").int());
                if self.in_text_block {
                    self.in_text_block = false;
                } else if self.in_func_block {
                    self.in_func_block = false;
                } else if self.reasoning_active {
                    out.extend(self.finalize_reasoning_deltas());
                }
            }
            b"message_delta" => {
                self.usage.merge(&root.get("usage"));
                let stop = root.get("delta.stop_reason");
                if stop.exists() {
                    self.stop_reason = stop.bytes().into_owned();
                }
                return Ok(vec![]);
            }
            b"message_stop" => self.message_stop(&mut out)?,
            _ => {}
        }
        Ok(out)
    }

    fn block_start(&mut self, root: &Res<'_>, out: &mut Vec<Vec<u8>>) -> Result<(), Error> {
        let cb = root.get("content_block");
        if !cb.exists() {
            return Ok(());
        }
        let idx = root.get("index").int();
        let kind = cb.get("type").bytes().into_owned();
        if kind != b"text" {
            out.extend(self.finalize_message());
        }
        if self.reasoning_active || !self.reasoning_item_id.is_empty() {
            out.extend(self.finalize_reasoning_item("completed"));
        }
        let pending: Vec<i64> = self.func_call_ids.keys().copied().collect();
        for prev in pending {
            if self.func_item_done.contains(&prev) || prev == idx {
                continue;
            }
            let name = self.name(prev);
            if (self.tools.is_apply_patch(&name) || name.is_empty()) && !self.func_block_stopped.contains(&prev) {
                continue;
            }
            out.extend(self.finalize_func_item(prev, "completed")?);
            if self.tool_error {
                return Ok(());
            }
        }
        for i in 0..self.web.len() {
            if !self.web[i].emitted && self.web[i].results.is_some() {
                out.extend(self.finalize_web_search(i, "completed"));
            }
        }
        match kind.as_slice() {
            b"text" => {
                self.in_text_block = true;
                let output_index = self.message_output_index();
                if self.current_msg_id.is_empty() {
                    self.current_msg_id = format!(
                        "msg_{}_{}",
                        String::from_utf8_lossy(&self.response_id),
                        self.message_items.len()
                    )
                    .into_bytes();
                }
                if !self.message_open {
                    let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"in_progress","content":[],"role":"assistant"}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut item, "sequence_number", seq);
                    gj::set_int(&mut item, "output_index", output_index);
                    gj::set_str(&mut item, "item.id", &self.current_msg_id);
                    out.push(event("response.output_item.added", &item));
                    self.message_open = true;
                }
                if !self.content_part_open {
                    let mut part = br#"{"type":"response.content_part.added","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut part, "sequence_number", seq);
                    gj::set_str(&mut part, "item_id", &self.current_msg_id);
                    gj::set_int(&mut part, "output_index", output_index);
                    out.push(event("response.content_part.added", &part));
                    self.content_part_open = true;
                }
            }
            b"tool_use" => {
                self.in_func_block = true;
                let call_id = cb.get("id").bytes().into_owned();
                let name = cb.get("name").bytes().into_owned();
                let old_id = self.call_id(idx);
                let old_name = self.name(idx);
                // Pending identity evidence must survive later matching updates.
                if !call_id.is_empty() && !old_id.is_empty() && call_id != old_id {
                    self.func_identity_conflicts.insert(idx);
                }
                if (self.tools.is_apply_patch(&old_name) || self.tools.is_apply_patch(&name))
                    && (self.func_identity_conflicts.contains(&idx) || self.tools.conflicting(&name, &old_name))
                {
                    out.extend(self.fail_tool_input());
                    return Ok(());
                }
                if !self.func_item_added.contains(&idx) && (!call_id.is_empty() || old_id.is_empty()) {
                    self.func_call_ids.insert(idx, call_id);
                }
                if !name.is_empty() && !self.func_item_added.contains(&idx) {
                    self.func_names.insert(idx, name);
                }
                self.current_fc_id = self.call_id(idx);
                self.function_output_index(idx);
                self.func_args.entry(idx).or_default();
                if let Some(input) = input_snapshot(&cb) {
                    let previous = self.func_input_snapshot.get(&idx).cloned().unwrap_or_default();
                    if validate_patch_snapshots(&previous, &input.raw).is_err() {
                        self.func_snapshot_errors.insert(idx);
                    }
                    // A finished call compares late snapshots without emitting more input.
                    if self.func_item_done.contains(&idx)
                        && let Some(call) = self.patch_calls.get_mut(&idx)
                        && call.finish_arguments(&input.raw).is_err()
                    {
                        out.extend(self.fail_tool_input());
                        return Ok(());
                    }
                    self.func_input_snapshot.insert(idx, input.raw.to_vec());
                }
                if self.tools.is_apply_patch(&self.name(idx)) && self.func_snapshot_errors.contains(&idx) {
                    out.extend(self.fail_tool_input());
                    return Ok(());
                }
                out.extend(self.emit_func_item(idx, false)?);
                out.extend(self.emit_pending_args(idx));
            }
            b"server_tool_use" => {
                if cb.get("name").str() == "web_search" {
                    let tool_use_id = cb.get("id").bytes().into_owned();
                    let output_index = self.allocate();
                    self.web.push(WebSearch {
                        tool_use_id: tool_use_id.clone(),
                        output_index,
                        input: vec![],
                        results: None,
                        emitted: false,
                        status: "",
                    });
                    let i = self.web.len() - 1;
                    self.web_by_block.insert(idx, i);
                    self.web_by_tool.insert(tool_use_id.clone(), i);
                    let mut added = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"web_search_call","status":"in_progress","action":{"type":"search","query":""}}}"#.to_vec();
                    let seq = self.next_seq();
                    gj::set_int(&mut added, "sequence_number", seq);
                    gj::set_int(&mut added, "output_index", output_index);
                    gj::set_str(&mut added, "item.id", web_search_call_id(&tool_use_id));
                    out.push(event("response.output_item.added", &added));
                }
            }
            b"web_search_tool_result" => {
                if let Some(&i) = self.web_by_tool.get(&*cb.get("tool_use_id").bytes()) {
                    self.web[i].results = web_search_results(&cb.get("content"));
                }
            }
            b"thinking" | b"redacted_thinking" => {
                self.reasoning_active = true;
                self.reasoning_deltas_done = false;
                self.reasoning_index = self.allocate();
                self.reasoning.clear();
                self.reasoning_signature = reasoning_carrier(&cb);
                self.reasoning_item_id =
                    format!("rs_{}_{idx}", String::from_utf8_lossy(&self.response_id)).into_bytes();
                let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","status":"in_progress","encrypted_content":"","summary":[]}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut item, "sequence_number", seq);
                gj::set_int(&mut item, "output_index", self.reasoning_index);
                gj::set_str(&mut item, "item.id", &self.reasoning_item_id);
                gj::set_str(&mut item, "item.encrypted_content", &self.reasoning_signature);
                out.push(event("response.output_item.added", &item));
                let mut part = br#"{"type":"response.reasoning_summary_part.added","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#.to_vec();
                let seq = self.next_seq();
                gj::set_int(&mut part, "sequence_number", seq);
                gj::set_str(&mut part, "item_id", &self.reasoning_item_id);
                gj::set_int(&mut part, "output_index", self.reasoning_index);
                out.push(event("response.reasoning_summary_part.added", &part));
            }
            _ => {}
        }
        Ok(())
    }

    fn message_stop(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), Error> {
        let status = output_status(&self.stop_reason);
        if self.reasoning_active || !self.reasoning_item_id.is_empty() {
            out.extend(self.finalize_reasoning_item(status));
        }
        out.extend(self.finalize_message());
        let pending: Vec<i64> = self.func_call_ids.keys().copied().collect();
        for idx in pending {
            if !self.func_item_done.contains(&idx) {
                out.extend(self.finalize_func_item(idx, status)?);
                if self.tool_error {
                    return Ok(());
                }
            }
        }
        for i in 0..self.web.len() {
            if !self.web[i].emitted {
                out.extend(self.finalize_web_search(i, status));
            }
        }
        let details = incomplete_details(&self.stop_reason);
        let event_type = if details.is_some() {
            "response.incomplete"
        } else {
            "response.completed"
        };
        let mut completed = br#"{"type":"","sequence_number":0,"response":{"id":"","object":"response","created_at":0,"status":"","background":false,"error":null}}"#.to_vec();
        gj::set_str(&mut completed, "type", event_type);
        let seq = self.next_seq();
        gj::set_int(&mut completed, "sequence_number", seq);
        gj::set_str(&mut completed, "response.id", &self.response_id);
        gj::set_int(&mut completed, "response.created_at", self.created_at);
        gj::set_str(&mut completed, "response.status", status);
        if let Some(details) = details {
            gj::set_raw(&mut completed, "response.incomplete_details", details);
        }
        copy_request_fields(&mut completed, &self.request, "response.", Echo::default());
        let mut outputs = br#"{"arr":[]}"#.to_vec();
        for r in &self.reasoning_items {
            let mut item =
                br#"{"id":"","type":"reasoning","status":"completed","encrypted_content":"","summary":[]}"#.to_vec();
            gj::set_str(&mut item, "id", &r.id);
            gj::set_str(
                &mut item,
                "status",
                if r.status.is_empty() { "completed" } else { r.status },
            );
            gj::set_str(&mut item, "encrypted_content", &r.signature);
            let mut summary = br#"{"type":"summary_text","text":""}"#.to_vec();
            gj::set_str(&mut summary, "text", &r.text);
            gj::set_items(&mut item, "summary", &[summary]);
            gj::set_raw(&mut outputs, &format!("arr.{}", r.output_index), item);
        }
        for m in &self.message_items {
            let mut item = br#"{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}"#.to_vec();
            gj::set_str(&mut item, "id", &m.id);
            gj::set_str(&mut item, "status", m.status);
            gj::set_str(&mut item, "content.0.text", &m.text);
            if !m.annotations.is_empty() {
                gj::set_raw(&mut item, "content.0.annotations", annotations_json(&m.annotations));
            }
            gj::set_raw(&mut outputs, &format!("arr.{}", m.output_index), item);
        }
        for w in &self.web {
            let mut rendered = w.render();
            gj::set_str(
                &mut rendered,
                "status",
                if w.status.is_empty() { "completed" } else { w.status },
            );
            gj::set_raw(&mut outputs, &format!("arr.{}", w.output_index), rendered);
        }
        for (&idx, buf) in &self.func_args {
            let status = self.func_item_status.get(&idx).copied().unwrap_or("completed");
            let custom = self.func_custom.get(&idx).copied().unwrap_or(false);
            let mut args: Vec<u8> = if !custom && status == "completed" {
                b"{}".to_vec()
            } else {
                vec![]
            };
            if !buf.is_empty() {
                args = buf.clone();
            }
            let mut call_id = self.call_id(idx);
            if call_id.is_empty() && !self.current_fc_id.is_empty() {
                call_id = self.current_fc_id.clone();
            }
            let name = self.name(idx);
            let index = self.func_output_indices.get(&idx).copied().unwrap_or(0);
            let item = if self.tools.is_tool_search(&name) {
                tool_search_call_item(&call_id, status, &args)
            } else if custom {
                let mut item =
                    br#"{"id":"","type":"custom_tool_call","status":"completed","input":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", [&b"ctc_"[..], &call_id].concat());
                gj::set_str(&mut item, "status", status);
                let input = match self.patch_calls.get(&idx) {
                    Some(call) => call.decoder.input().as_bytes().to_vec(),
                    None => unwrap_custom_tool_input(&args),
                };
                gj::set_str(&mut item, "input", input);
                gj::set_str(&mut item, "call_id", &call_id);
                self.tools.identity(item, &self.request, &name, "")
            } else {
                let mut item =
                    br#"{"id":"","type":"function_call","status":"completed","arguments":"","call_id":"","name":""}"#
                        .to_vec();
                gj::set_str(&mut item, "id", [&b"fc_"[..], &call_id].concat());
                gj::set_str(&mut item, "status", status);
                gj::set_str_no_html(&mut item, "arguments", &args);
                gj::set_str(&mut item, "call_id", &call_id);
                self.tools.identity(item, &self.request, &name, "")
            };
            gj::set_raw(&mut outputs, &format!("arr.{index}"), item);
        }
        if gj::get(&outputs, "arr.#").int() > 0 {
            let arr = gj::get(&outputs, "arr").raw.to_vec();
            gj::set_raw(&mut completed, "response.output", arr);
        }
        let reasoning_len: usize = self.reasoning_items.iter().map(|r| r.text.len()).sum();
        let reasoning_tokens = (reasoning_len / 4) as i64;
        if self.usage.present || reasoning_tokens > 0 {
            let (input, output, total, cached) = self.usage.totals();
            gj::set_int(&mut completed, "response.usage.input_tokens", input);
            gj::set_int(
                &mut completed,
                "response.usage.input_tokens_details.cached_tokens",
                cached,
            );
            gj::set_int(&mut completed, "response.usage.output_tokens", output);
            gj::set_int(
                &mut completed,
                "response.usage.output_tokens_details.reasoning_tokens",
                reasoning_tokens,
            );
            if total > 0 || self.usage.present {
                gj::set_int(&mut completed, "response.usage.total_tokens", total);
            }
        }
        self.completed = true;
        out.push(event(event_type, &completed));
        Ok(())
    }
}
