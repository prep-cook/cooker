//! Reasoning, web-search and message events of the stream.

use super::*;

impl State {
    pub(super) fn next_seq(&mut self) -> i64 {
        self.seq += 1;
        self.seq
    }

    fn reasoning_encrypted_content(&self) -> Vec<u8> {
        if self.reasoning_enc.is_empty() || self.reasoning_direction.is_empty() {
            return self.reasoning_enc.clone();
        }
        encrypted_content(
            &self.model,
            &self.reasoning_enc,
            self.reasoning_direction,
            self.reasoning_target,
        )
    }

    fn fill_web_search_query(&mut self) {
        if self.ws_query.is_empty()
            && let Some(first) = self.ws_queries.first()
        {
            self.ws_query = first.clone();
        }
        if self.ws_query.is_empty() && !self.request.is_empty() {
            self.ws_query = ws::extract_query(&unwrap_request_root(gj::parse(&self.request)));
        }
    }

    pub(super) fn failed(&mut self, err: String, out: &mut Vec<Vec<u8>>) {
        self.tool_error.get_or_insert(err);
        self.completed = true;
        let seq = self.next_seq();
        out.push(event("response.failed", &apply_patch::failure(&self.response_id, seq)));
    }

    pub(super) fn finalize_web_search(&mut self, out: &mut Vec<Vec<u8>>) {
        if !self.ws_opened || self.ws_done {
            return;
        }
        self.fill_web_search_query();
        let mut completed =
            br#"{"type":"response.web_search_call.completed","sequence_number":0,"output_index":0,"item_id":""}"#
                .to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut completed, "sequence_number", seq);
        gj::set_int(&mut completed, "output_index", self.ws_index);
        gj::set_str(&mut completed, "item_id", &self.ws_item_id);
        out.push(event("response.web_search_call.completed", &completed));
        let item = ws::web_search_call_item(&self.ws_item_id, &self.ws_query, &self.ws_queries, &self.ws_sources);
        let mut done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut done, "sequence_number", seq);
        gj::set_int(&mut done, "output_index", self.ws_index);
        gj::set_raw(&mut done, "item", &item);
        out.push(event("response.output_item.done", &done));
        self.ws_done = true;
    }

    pub(super) fn reasoning_event(&mut self, template: &[u8]) -> Vec<u8> {
        let mut payload = template.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut payload, "sequence_number", seq);
        gj::set_str(&mut payload, "item_id", &self.reasoning_item_id);
        gj::set_int(&mut payload, "output_index", self.reasoning_index);
        payload
    }

    pub(super) fn open_reasoning(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.reasoning_opened
            || self.reasoning_closed
            || (self.reasoning_buf.is_empty() && self.reasoning_enc.is_empty())
        {
            return;
        }
        self.finalize_web_search(out);
        self.reasoning_opened = true;
        self.reasoning_index = self.next_index;
        self.next_index += 1;
        self.reasoning_item_id = [
            b"rs_",
            &self.response_id[..],
            format!("_{}", self.reasoning_index).as_bytes(),
        ]
        .concat();
        let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","status":"in_progress","encrypted_content":"","summary":[]}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", self.reasoning_index);
        gj::set_str(&mut item, "item.id", &self.reasoning_item_id);
        gj::set_str(&mut item, "item.encrypted_content", self.reasoning_encrypted_content());
        out.push(event("response.output_item.added", &item));
        let added = self.reasoning_event(br#"{"type":"response.reasoning_summary_part.added","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#);
        out.push(event("response.reasoning_summary_part.added", &added));
        for delta in std::mem::take(&mut self.reasoning_pending_deltas) {
            let mut msg = self.reasoning_event(br#"{"type":"response.reasoning_summary_text.delta","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"delta":""}"#);
            gj::set_str(&mut msg, "delta", &delta);
            out.push(event("response.reasoning_summary_text.delta", &msg));
        }
    }

    pub(super) fn finalize_reasoning(&mut self, out: &mut Vec<Vec<u8>>) {
        self.open_reasoning(out);
        if !self.reasoning_opened || self.reasoning_closed {
            return;
        }
        let full = self.reasoning_buf.clone();
        let mut text_done = self.reasoning_event(br#"{"type":"response.reasoning_summary_text.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"text":""}"#);
        gj::set_str(&mut text_done, "text", &full);
        out.push(event("response.reasoning_summary_text.done", &text_done));
        let mut part_done = self.reasoning_event(br#"{"type":"response.reasoning_summary_part.done","sequence_number":0,"item_id":"","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":""}}"#);
        gj::set_str(&mut part_done, "part.text", &full);
        out.push(event("response.reasoning_summary_part.done", &part_done));
        let mut item_done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","encrypted_content":"","summary":[{"type":"summary_text","text":""}]}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item_done, "sequence_number", seq);
        gj::set_str(&mut item_done, "item.id", &self.reasoning_item_id);
        gj::set_int(&mut item_done, "output_index", self.reasoning_index);
        let encrypted = self.reasoning_encrypted_content();
        gj::set_str(&mut item_done, "item.encrypted_content", &encrypted);
        gj::set_str(&mut item_done, "item.summary.0.text", &full);
        out.push(event("response.output_item.done", &item_done));
        self.completed_reasoning.insert(
            self.reasoning_index,
            CompletedReasoning {
                id: self.reasoning_item_id.clone(),
                signature: encrypted,
                text: full,
            },
        );
        self.reasoning_closed = true;
    }

    pub(super) fn reset_reasoning(&mut self) {
        self.reasoning_opened = false;
        self.reasoning_closed = false;
        self.reasoning_index = 0;
        self.reasoning_item_id.clear();
        self.reasoning_enc.clear();
        self.reasoning_direction = "";
        self.reasoning_target = "";
        self.reasoning_buf.clear();
        self.reasoning_pending_deltas.clear();
    }

    pub(super) fn open_web_search(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.ws_opened {
            return;
        }
        self.finalize_reasoning(out);
        self.ws_opened = true;
        self.ws_index = self.next_index;
        self.next_index += 1;
        let id = self.response_id.strip_prefix(b"resp_").unwrap_or(&self.response_id);
        self.ws_item_id = [b"ws_", id].concat();
        self.fill_web_search_query();
        let mut added = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"web_search_call","status":"in_progress","action":{"type":"search","query":""}}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut added, "sequence_number", seq);
        gj::set_int(&mut added, "output_index", self.ws_index);
        gj::set_str(&mut added, "item.id", &self.ws_item_id);
        gj::set_str(&mut added, "item.action.query", &self.ws_query);
        out.push(event("response.output_item.added", &added));
        let mut searching =
            br#"{"type":"response.web_search_call.searching","sequence_number":0,"output_index":0,"item_id":""}"#
                .to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut searching, "sequence_number", seq);
        gj::set_int(&mut searching, "output_index", self.ws_index);
        gj::set_str(&mut searching, "item_id", &self.ws_item_id);
        out.push(event("response.web_search_call.searching", &searching));
    }

    pub(super) fn open_message(&mut self, out: &mut Vec<Vec<u8>>) {
        self.msg_opened = true;
        self.msg_index = self.next_index;
        self.next_index += 1;
        self.current_msg_id = [
            b"msg_",
            &self.response_id[..],
            format!("_{}", self.msg_index).as_bytes(),
        ]
        .concat();
        let mut item = br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"in_progress","content":[],"role":"assistant"}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item, "sequence_number", seq);
        gj::set_int(&mut item, "output_index", self.msg_index);
        gj::set_str(&mut item, "item.id", &self.current_msg_id);
        out.push(event("response.output_item.added", &item));
        let mut added = br#"{"type":"response.content_part.added","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut added, "sequence_number", seq);
        gj::set_str(&mut added, "item_id", &self.current_msg_id);
        gj::set_int(&mut added, "output_index", self.msg_index);
        out.push(event("response.content_part.added", &added));
        self.item_text.clear();
        self.current_msg_rune_offset = 0;
    }

    pub(super) fn reopen_closed_message(&mut self) {
        if self.msg_closed {
            self.msg_opened = false;
            self.msg_closed = false;
            self.item_text.clear();
            self.current_msg_rune_offset = 0;
        }
    }

    pub(super) fn text_delta(&mut self, delta: &[u8], out: &mut Vec<Vec<u8>>) {
        let mut msg = br#"{"type":"response.output_text.delta","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"delta":"","logprobs":[]}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut msg, "sequence_number", seq);
        gj::set_str(&mut msg, "item_id", &self.current_msg_id);
        gj::set_int(&mut msg, "output_index", self.msg_index);
        gj::set_str(&mut msg, "delta", delta);
        out.push(event("response.output_text.delta", &msg));
    }

    pub(super) fn map_part(&mut self, part_index: i64, text: &[u8]) {
        match self.part_mappings.last_mut() {
            Some(last) if last.part_index == part_index && last.message_index == self.msg_index => {
                last.text.extend_from_slice(text)
            }
            _ => self.part_mappings.push(PartMapping {
                part_index,
                message_index: self.msg_index,
                start_rune: self.current_msg_rune_offset,
                text: text.to_vec(),
            }),
        }
        self.current_msg_rune_offset += rune_count(text);
    }

    pub(super) fn flush_web_search_buffered_text(&mut self, out: &mut Vec<Vec<u8>>) {
        self.finalize_web_search(out);
        if self.ws_buffered_deltas.is_empty() {
            return;
        }
        self.reopen_closed_message();
        if !self.msg_opened {
            self.open_message(out);
        }
        for delta in std::mem::take(&mut self.ws_buffered_deltas) {
            self.item_text.extend_from_slice(&delta);
            self.text_delta(&delta, out);
        }
        for (part_index, text) in std::mem::take(&mut self.ws_buffered_parts) {
            self.map_part(part_index, &text);
        }
    }

    fn emit_new_citations(&mut self, msg_index: i64, item_id: &[u8], annotations: &[Vec<u8>], out: &mut Vec<Vec<u8>>) {
        let emitted = self.emitted_annotation_count.get(&msg_index).copied().unwrap_or(0);
        for (index, annotation) in annotations.iter().enumerate().skip(emitted) {
            let mut payload = br#"{"type":"response.output_text.annotation.added","sequence_number":0,"response_id":"","item_id":"","output_index":0,"content_index":0,"annotation_index":0}"#.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut payload, "sequence_number", seq);
            gj::set_str(&mut payload, "response_id", &self.response_id);
            gj::set_str(&mut payload, "item_id", item_id);
            gj::set_int(&mut payload, "output_index", msg_index);
            gj::set_int(&mut payload, "content_index", 0);
            gj::set_int(&mut payload, "annotation_index", index as i64);
            gj::set_raw(&mut payload, "annotation", annotation);
            out.push(event("response.output_text.annotation.added", &payload));
        }
        if annotations.len() > emitted {
            self.emitted_annotation_count.insert(msg_index, annotations.len());
        }
    }

    pub(super) fn finalize_message(&mut self, out: &mut Vec<Vec<u8>>) {
        self.finalize_web_search(out);
        if !self.ws_buffered_deltas.is_empty() {
            self.flush_web_search_buffered_text(out);
        }
        if !self.msg_opened || self.msg_closed {
            return;
        }
        let full = self.item_text.clone();
        let mut citations: Vec<Vec<u8>> = vec![];
        if grounding_exists(&self.grounding) {
            let grounding = self.grounding.clone().unwrap_or_default();
            let map = ws::url_citations(&gj::parse(&grounding), &self.part_mappings, std::slice::from_ref(&full))
                .unwrap_or_default();
            citations = map.get(&self.msg_index).cloned().unwrap_or_default();
            if citations.is_empty() && self.completed_messages.is_empty() {
                citations = map.get(&0).cloned().unwrap_or_default();
            }
        }
        let id = self.current_msg_id.clone();
        let status = if self.message_status.is_empty() {
            "completed"
        } else {
            self.message_status
        };
        self.emit_new_citations(self.msg_index, &id, &citations, out);
        let mut done = br#"{"type":"response.output_text.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"text":"","logprobs":[]}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut done, "sequence_number", seq);
        gj::set_str(&mut done, "item_id", &id);
        gj::set_int(&mut done, "output_index", self.msg_index);
        gj::set_str(&mut done, "text", &full);
        out.push(event("response.output_text.done", &done));
        let mut part_done = br#"{"type":"response.content_part.done","sequence_number":0,"item_id":"","output_index":0,"content_index":0,"part":{"type":"output_text","annotations":[],"logprobs":[],"text":""}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut part_done, "sequence_number", seq);
        gj::set_str(&mut part_done, "item_id", &id);
        gj::set_int(&mut part_done, "output_index", self.msg_index);
        gj::set_str(&mut part_done, "part.text", &full);
        if !citations.is_empty() {
            gj::set_raw(&mut part_done, "part.annotations", gj::join(&citations));
        }
        out.push(event("response.content_part.done", &part_done));
        let mut item_done = br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"message","status":"completed","content":[{"type":"output_text","annotations":[],"logprobs":[],"text":""}],"role":"assistant"}}"#.to_vec();
        let seq = self.next_seq();
        gj::set_int(&mut item_done, "sequence_number", seq);
        gj::set_int(&mut item_done, "output_index", self.msg_index);
        gj::set_str(&mut item_done, "item.id", &id);
        gj::set_str(&mut item_done, "item.status", status);
        gj::set_str(&mut item_done, "item.content.0.text", &full);
        if !citations.is_empty() {
            gj::set_raw(&mut item_done, "item.content.0.annotations", gj::join(&citations));
        }
        out.push(event("response.output_item.done", &item_done));
        self.completed_messages.insert(
            self.msg_index,
            CompletedMessage {
                id,
                text: full,
                status,
                annotations: citations,
            },
        );
        self.msg_closed = true;
        self.current_msg_rune_offset = 0;
    }

    pub(super) fn emit_late_citations(&mut self, out: &mut Vec<Vec<u8>>) {
        if !grounding_exists(&self.grounding) || self.completed_messages.is_empty() {
            return;
        }
        let texts: Vec<Vec<u8>> = (0..self.next_index)
            .filter_map(|i| self.completed_messages.get(&i).map(|m| m.text.clone()))
            .collect();
        let grounding = self.grounding.clone().unwrap_or_default();
        let Some(late) = ws::url_citations(&gj::parse(&grounding), &self.part_mappings, &texts) else {
            return;
        };
        for index in 0..self.next_index {
            let Some(message) = self.completed_messages.get(&index) else {
                continue;
            };
            let mut cites = late.get(&index).cloned().unwrap_or_default();
            if cites.is_empty() && self.completed_messages.len() == 1 {
                cites = late.get(&0).cloned().unwrap_or_default();
            }
            let annotations = ws::merge_citations(&message.annotations, &cites);
            let id = message.id.clone();
            self.emit_new_citations(index, &id, &annotations, out);
            if !annotations.is_empty()
                && let Some(message) = self.completed_messages.get_mut(&index)
            {
                message.annotations = annotations;
            }
        }
    }

    pub(super) fn emit_detached_reasoning(
        &mut self,
        signature: &[u8],
        direction: &str,
        target: &str,
        out: &mut Vec<Vec<u8>>,
    ) {
        let signature = upstream_signature(&self.model, signature);
        if signature.is_empty() || self.seen_reasoning_signatures.contains(&signature) {
            return;
        }
        self.finalize_reasoning(out);
        self.finalize_message(out);
        let index = self.next_index;
        self.next_index += 1;
        let placement = if direction == PREVIOUS { "after" } else { "before" };
        let item_id = [
            b"rs_",
            &self.response_id[..],
            format!("_detached_{placement}_{index}").as_bytes(),
        ]
        .concat();
        let carrier = encrypted_content(&self.model, &signature, direction, target);
        for (name, template) in [
            (
                "response.output_item.added",
                &br#"{"type":"response.output_item.added","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","status":"in_progress","encrypted_content":"","summary":[]}}"#[..],
            ),
            (
                "response.output_item.done",
                br#"{"type":"response.output_item.done","sequence_number":0,"output_index":0,"item":{"id":"","type":"reasoning","encrypted_content":"","summary":[]}}"#,
            ),
        ] {
            let mut payload = template.to_vec();
            let seq = self.next_seq();
            gj::set_int(&mut payload, "sequence_number", seq);
            gj::set_int(&mut payload, "output_index", index);
            gj::set_str(&mut payload, "item.id", &item_id);
            gj::set_str(&mut payload, "item.encrypted_content", &carrier);
            out.push(event(name, &payload));
        }
        self.detached_reasoning.insert(index, (item_id, carrier));
        self.seen_reasoning_signatures.insert(signature);
    }

    /// emitTrailingDetachedReasoning: a signature after the content it signs.
    pub(super) fn emit_trailing_detached_reasoning(&mut self, signature: &[u8], out: &mut Vec<Vec<u8>>) {
        match self.last_semantic_kind {
            TEXT => {
                let signature = upstream_signature(&self.model, signature);
                if signature.is_empty() || self.seen_reasoning_signatures.contains(&signature) {
                    return;
                }
                self.finalize_reasoning(out);
                self.finalize_message(out);
                // Never bind a later thought signature to a message from before that thought.
                if !self.msg_opened || (self.reasoning_opened && self.reasoning_index > self.msg_index) {
                    self.emit_detached_reasoning(&signature, PREVIOUS, TEXT, out);
                    return;
                }
                let signatures = self
                    .hidden_text_signatures
                    .entry(self.current_msg_id.clone())
                    .or_default();
                signatures.push(signature.clone());
                let signatures = signatures.clone();
                if cache_text_signatures(&self.model, &self.current_msg_id, &self.item_text, &signatures) {
                    self.seen_reasoning_signatures.insert(signature);
                    return;
                }
                self.emit_detached_reasoning(&signature, PREVIOUS, TEXT, out);
            }
            FUNCTION => self.emit_detached_reasoning(signature, PREVIOUS, FUNCTION, out),
            _ => self.emit_detached_reasoning(signature, STANDALONE, ANY, out),
        }
    }
}
