//! Emitting stream events for content and tool calls.

use super::*;

impl DevinStream {
    /// `emitInteractionsEvent`: false once the stream must stop.
    pub(super) fn emit(&mut self, raw: Vec<u8>) -> bool {
        if self.translation_failed || self.ended {
            return false;
        }
        if raw.is_empty() {
            return true;
        }
        let trimmed = crate::gostr::trim_space(&raw).to_vec();
        let kind = gj::get(&trimmed, "event_type").bytes().into_owned();
        let failed = kind == b"response.failed" || kind == b"interaction.failed";
        // A failure before anything started is answered as an HTTP error instead.
        if failed && !self.created_sent {
            return true;
        }
        if !self.created_sent && kind != b"interaction.created" {
            self.created_sent = true;
            let mut created = br#"{"event_type":"interaction.created","interaction":{"id":"","model":""}}"#.to_vec();
            gj::set_str(&mut created, "interaction.id", &self.interaction_id);
            gj::set_str(&mut created, "interaction.model", &self.model);
            if !self.emit(created) {
                return false;
            }
        }
        if kind == b"interaction.created" {
            self.created_sent = true;
        }
        if self.capture.enabled() {
            if std::mem::take(&mut self.first_logged_event) {
                capture_chunk(&self.capture, b"=== INTERMEDIATE INTERACTIONS STREAM ===\n");
            }
            // Go logs `trimmed + "\n"`.
            capture_chunk(&self.capture, &[trimmed.as_slice(), b"\n"].concat());
        }
        // The contract producer publishes the terminal from the typed body error below,
        // preserving its status, retry metadata and scope rather than reparsing the log event.
        if self.contract && failed {
            return true;
        }
        if self.response_format == Format::Interactions {
            let mut frame = b"data: ".to_vec();
            frame.extend_from_slice(&trimmed);
            frame.extend_from_slice(b"\n\n");
            self.out.push_back(Ok(Bytes::from(frame)));
            return true;
        }
        let Some(t) = self.translator.as_mut() else {
            return true;
        };
        // The shared Interactions-upstream adapter reads SSE: one event per blank line.
        match t.event(&[trimmed.as_slice(), b"\n\n"].concat()) {
            Ok(chunks) => self.deliver(chunks),
            Err(e) => {
                self.translation_failed = true;
                self.fail(ExecError::local(502, FailureScope::Request, e.to_string()));
                return false;
            }
        }
        if self.translator.as_ref().is_some_and(|t| t.tool_input_failed()) {
            self.translation_failed = true;
            self.fail(apply_patch_error());
            return false;
        }
        true
    }

    /// `EndApplyPatchStream`: finalize tool input at transport end; true when that
    /// failed the stream.
    pub(super) fn end_apply_patch(&mut self) -> bool {
        let Some(t) = self.translator.as_mut() else {
            return false;
        };
        let chunks = t.finalize_tool_input();
        let failed = t.tool_input_failed();
        self.out.extend(chunks.into_iter().map(Ok));
        if failed {
            self.translation_failed = true;
            self.fail(apply_patch_error());
        }
        failed
    }

    fn flush_pending(&mut self) -> bool {
        if self.thought_started {
            if !self.emit(stop_event(self.thought_step)) {
                return false;
            }
            self.thought_started = false;
            self.step_index += 1;
        }
        for action in std::mem::take(&mut self.pending) {
            let ok = match action {
                Pending::Content(chunk) => self.emit_content(chunk),
                Pending::Tool(tc) => self.emit_tool_call(&tc),
            };
            if !ok {
                return false;
            }
        }
        true
    }

    fn emit_content(&mut self, chunk: Vec<u8>) -> bool {
        if self.thought_started {
            let index = if self.thought_step < 0 {
                self.step_index
            } else {
                self.thought_step
            };
            if !self.emit(stop_event(index)) {
                return false;
            }
            self.thought_started = false;
            self.step_index += 1;
        }
        if self.tool_calls > 0 {
            self.post_tool.push(chunk);
            return true;
        }
        if !self.content_started {
            if !self.emit(start_event(self.step_index, br#"{"type":"model_output"}"#)) {
                return false;
            }
            self.content_started = true;
        }
        self.emit(text_delta_event(self.step_index, &chunk))
    }

    fn emit_tool_call(&mut self, tc: &ToolCallDelta) -> bool {
        if !self.stop_thought_and_content() {
            return false;
        }
        let (args, invalid) = if tc.arguments.is_empty() {
            (&tc.invalid_json, !tc.invalid_json.is_empty())
        } else {
            (&tc.arguments, false)
        };
        let slot = if tc.id.is_empty() {
            self.active
        } else {
            self.by_id.get(&tc.id).copied()
        };
        let step = match slot {
            None => {
                if self.tool_calls >= MAX_TOOL_CALLS {
                    tracing::warn!("devin executor: total tool calls exceeded max {MAX_TOOL_CALLS}, dropping");
                    return true;
                }
                match self.open_tool_slot(tc) {
                    Some(step) => step,
                    None => return false,
                }
            }
            Some(step) => {
                if !self.update_tool_slot(step, tc) {
                    return false;
                }
                step
            }
        };
        if let Some(ok) = self.hold_deferred_args(step, args, invalid) {
            return ok;
        }
        args.is_empty() || self.emit(arguments_event(step, args, invalid))
    }

    fn stop_thought_and_content(&mut self) -> bool {
        if self.thought_started {
            if !self.emit(stop_event(self.step_index)) {
                return false;
            }
            self.thought_started = false;
            self.step_index += 1;
        }
        if self.content_started {
            if !self.emit(stop_event(self.step_index)) {
                return false;
            }
            self.content_started = false;
            self.step_index += 1;
        }
        true
    }

    /// Opens the next call's step; `None` once the stream must stop.
    fn open_tool_slot(&mut self, tc: &ToolCallDelta) -> Option<i64> {
        self.tool_calls += 1;
        let step = self.step_index;
        self.step_index += 1;
        let deferred = self.contract && (tc.id.is_empty() || tc.name.is_empty());
        self.slots.insert(
            step,
            Slot {
                step,
                id: tc.id.clone(),
                name: tc.name.clone(),
                deferred: deferred.then(|| (Vec::new(), false)),
            },
        );
        if !tc.id.is_empty() {
            self.by_id.insert(tc.id.clone(), step);
        }
        self.active = Some(step);
        if !deferred && !self.emit(tool_start_event(step, &tc.name, &tc.id)) {
            return None;
        }
        Some(step)
    }

    /// Fills in a late id or name; the `execute` stream announces the call again.
    fn update_tool_slot(&mut self, step: i64, tc: &ToolCallDelta) -> bool {
        self.active = Some(step);
        let mut update = None;
        if let Some(slot) = self.slots.get_mut(&step) {
            let mut updated = false;
            if slot.id.is_empty() && !tc.id.is_empty() {
                slot.id.clone_from(&tc.id);
                updated = true;
            }
            if slot.name.is_empty() && !tc.name.is_empty() {
                slot.name.clone_from(&tc.name);
                updated = true;
            }
            if updated && !self.contract {
                update = Some(slot.clone());
            }
        }
        if !tc.id.is_empty() {
            self.by_id.insert(tc.id.clone(), step);
        }
        if let Some(slot) = update
            && !self.emit(tool_start_event(slot.step, &slot.name, &slot.id))
        {
            return false;
        }
        true
    }

    /// Queues the arguments of a call still lacking its identity, and announces it once
    /// complete. `None` for a call already announced.
    fn hold_deferred_args(&mut self, step: i64, args: &[u8], invalid: bool) -> Option<bool> {
        let slot = self.slots.get_mut(&step)?;
        let (queued, earlier_invalid) = slot.deferred.as_mut()?;
        if !args.is_empty() {
            self.deferred_tool_bytes = self.deferred_tool_bytes.saturating_add(args.len());
            // Unnamed calls share the existing Connect frame budget, not one per slot.
            if self.deferred_tool_bytes > crate::devin_wire::MAX_FRAME as usize {
                self.fail(plain_error("devin tool identity not reported before the frame limit"));
                return Some(false);
            }
            queued.extend_from_slice(args);
            *earlier_invalid |= invalid;
        }
        if !slot.name.is_empty() && !slot.id.is_empty() {
            return Some(self.flush_tool_identity(step));
        }
        Some(true)
    }

    fn flush_tool_identity(&mut self, step: i64) -> bool {
        let Some(slot) = self.slots.get_mut(&step) else {
            return true;
        };
        let Some((queued, invalid)) = slot.deferred.take() else {
            return true;
        };
        let start = tool_start_event(step, &slot.name, &slot.id);
        self.deferred_tool_bytes -= queued.len();
        self.emit(start) && (queued.is_empty() || self.emit(arguments_event(step, &queued, invalid)))
    }

    pub(super) fn close_open_steps(&mut self) {
        if !self.pending.is_empty() || self.thought_started {
            let _ = self.flush_pending();
        }
        if !self.slots.is_empty() {
            let steps: Vec<i64> = self.slots.keys().copied().collect();
            for step in steps {
                if self.flush_tool_identity(step) {
                    let _ = self.emit(stop_event(step));
                }
            }
            self.slots.clear();
            self.by_id.clear();
            self.active = None;
        }
        if !self.post_tool.is_empty() {
            let _ = self.emit(start_event(self.step_index, br#"{"type":"model_output"}"#));
            self.content_started = true;
            for chunk in std::mem::take(&mut self.post_tool) {
                let _ = self.emit(text_delta_event(self.step_index, &chunk));
            }
        }
        if self.content_started {
            let _ = self.emit(stop_event(self.step_index));
            self.content_started = false;
        }
    }

    /// Reads and handles one frame, or ends the stream.
    pub(super) async fn step(&mut self) {
        let Some(reader) = self.reader.as_mut() else {
            self.ended = true;
            return;
        };
        let (flag, payload) = match reader.next().await {
            Ok(frame) => frame,
            Err(FrameError::Eof) => return self.finish(None, false),
            Err(FrameError::Failed(message)) => {
                tracing::warn!("devin executor: stream read error: {message}");
                return self.finish(Some(message), false);
            }
        };
        self.summary.frames += 1;
        if flag & FLAG_END_STREAM != 0 {
            match parse_trailer_error(&payload) {
                Some((code, message)) => self.trailer_error(code, message),
                None => self.finish(None, true),
            }
            return;
        }
        let (frame, error) = parse_frame(&payload);
        if error.is_some() {
            return;
        }
        if frame.stop_reason != 0 {
            self.stop_reason = frame.stop_reason;
        }
        merge_usage(&mut self.usage, frame.usage.as_ref(), &frame.dimension_groups);
        if let Some(u) = &frame.usage
            && !u.model_name.is_empty()
        {
            self.usage_sink.response_model(&String::from_utf8_lossy(&u.model_name));
        }
        if self.log_summary {
            self.summary.signature.extend_from_slice(&frame.signature);
            if !frame.signature_type.is_empty() {
                self.summary.signature_type.clone_from(&frame.signature_type);
            }
        }
        if !frame.thinking.is_empty() {
            if !self.pending.is_empty() && !self.flush_pending() {
                return;
            }
            if self.log_summary {
                self.summary.thinking.extend_from_slice(&frame.thinking);
            }
            let chunk = self.thinking_buf.feed(&frame.thinking);
            if !chunk.is_empty() {
                if self.content_started {
                    if !self.emit(stop_event(self.step_index)) {
                        return;
                    }
                    self.content_started = false;
                    self.step_index += 1;
                }
                if !self.thought_started {
                    self.thought_step = self.step_index;
                    if !self.emit(start_event(self.step_index, br#"{"type":"thought"}"#)) {
                        return;
                    }
                    self.thought_started = true;
                }
                let mut delta = br#"{"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","text":"","content":{"type":"text","text":""}}}"#.to_vec();
                gj::set_int(&mut delta, "index", self.thought_step);
                gj::set_str(&mut delta, "delta.text", &chunk);
                gj::set_str(&mut delta, "delta.content.text", &chunk);
                if !self.emit(delta) {
                    return;
                }
            }
        }
        if !frame.signature.is_empty() {
            if self.thought_step == -1 && !self.content_started {
                self.thought_step = self.step_index;
                if !self.emit(start_event(self.step_index, br#"{"type":"thought"}"#)) {
                    return;
                }
                self.thought_started = true;
            }
            let mut delta =
                br#"{"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":""}}"#
                    .to_vec();
            gj::set_int(&mut delta, "index", self.thought_step.max(0));
            gj::set_str(&mut delta, "delta.signature", &frame.signature);
            if !frame.signature_type.is_empty() {
                gj::set_str(&mut delta, "delta.signature_type", &frame.signature_type);
            }
            if !self.emit(delta) {
                return;
            }
        }
        for tc in frame.tool_calls {
            if self.thought_started {
                self.pending.push(Pending::Tool(tc));
            } else if !self.emit_tool_call(&tc) {
                return;
            }
        }
        if !frame.content.is_empty() {
            if self.log_summary {
                self.summary.content.extend_from_slice(&frame.content);
            }
            let chunk = self.content_buf.feed(&frame.content);
            if !chunk.is_empty() {
                if self.thought_started {
                    self.pending.push(Pending::Content(chunk));
                } else {
                    let _ = self.emit_content(chunk);
                }
            }
        }
    }
}
