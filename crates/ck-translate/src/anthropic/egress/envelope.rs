use super::*;

impl Egress {
    pub(super) fn chunk(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        kind: Kind,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        // Source metadata can replace a synthetic response.start after a heartbeat.
        if !self.started {
            let keys = self.metadata_keys(&doc)?;
            if metadata_changed(self.base.as_ref().ok_or(Error::Schema)?, &doc, keys)? {
                self.refresh_base(owner, &doc, keys)?;
            }
        }
        let mut finished = false;
        for choice in doc.children(doc.required(doc.root(), "choices")?)? {
            finished |= self.chunk_choice(owner, &doc, choice, kind, output)?;
        }
        self.chunk_origin(owner, doc, finished, output)
    }
    /// Base members the chunk `doc` may replace; its id only under [`ResponseId`]'s rule.
    fn metadata_keys(&mut self, doc: &Document) -> Result<&'static [&'static str]> {
        let root = doc.root();
        Ok(match doc.member(root, "id")? {
            Some(id) if self.id.adopts(doc, id, self.started)? => &["id", "model", "created"],
            _ => &["model", "created"],
        })
    }
    fn refresh_base(&mut self, owner: &mut Writer, doc: &Document, keys: &[&str]) -> Result<()> {
        let root = doc.root();
        let base = self.base.as_mut().ok_or(Error::Schema)?;
        let update = mapped(owner, |e| {
            e.bytes(b"{")?;
            for (i, key) in ["id", "model", "created"].iter().enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                e.string(key)?;
                e.bytes(b":")?;
                if keys.contains(key)
                    && let Some(n) = doc.member(root, key)?
                {
                    doc.write(n, e)?;
                } else {
                    base.write(base.required(base.root(), key)?, e)?;
                }
            }
            member(base, base.root(), "x_ck", e)?;
            e.bytes(b"}")
        })?;
        *base = update;
        Ok(())
    }
    /// Maps choice 0 of a chunk; returns whether it carried a finish reason.
    fn chunk_choice(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        choice_node: usize,
        kind: Kind,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<bool> {
        let x = doc.required(doc.root(), "x_ck")?;
        let index = doc.unsigned(doc.required(choice_node, "index")?)?;
        if index != 0 {
            self.drop_event(kind, Some(index), "single-choice destination selects index zero");
            return Ok(false);
        }
        let delta = doc.required(choice_node, "delta")?;
        for (field, native, delta_kind) in [
            ("content", "text", "text_delta"),
            ("reasoning_content", "thinking", "thinking_delta"),
            ("refusal", "text", "text_delta"),
        ] {
            if let Some(value) = doc.member(delta, field)?
                && !matches!(doc.node(value)?.value, Value::Null)
            {
                let index = match self.reasoning_block(doc, x)? {
                    Some(index) if native == "thinking" && !doc.string_is(value, "")? => index,
                    Some(_) => continue,
                    None => self.find_or_text(owner, doc, x, native)?,
                };
                self.fragment(owner, doc, value, index, (native, delta_kind), output)?;
            }
        }
        if let Some(calls) = doc.member(delta, "tool_calls")? {
            for call in doc.children(calls)? {
                let tool = doc.unsigned(doc.required(call, "index")?)?;
                let index = self.open_tool(None, tool)?;
                let function = doc.required(call, "function")?;
                if let Some(args) = doc.member(function, "arguments")? {
                    self.fragment(owner, doc, args, index, ("partial_json", "input_json_delta"), output)?;
                }
            }
        }
        let mut finished = false;
        if let Some(reason) = doc.member(choice_node, "finish_reason")?
            && !matches!(doc.node(reason)?.value, Value::Null)
        {
            finished = true;
            if self.finish.is_some() || self.blocks.iter().any(|b| b.open) {
                return Err(Error::Schema);
            }
            self.finish = Some(stop_reason(owner, doc, reason)?);
            self.begin(owner, output)?;
        }
        if doc.member(choice_node, "logprobs")?.is_some() {
            self.drop_event(kind, Some(0), "Anthropic has no logprobs carrier");
        }
        Ok(finished)
    }
    /// Keeps native Anthropic message_start/message_delta envelopes for streaming replay.
    fn chunk_origin(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        finished: bool,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let x = doc.required(doc.root(), "x_ck")?;
        if let Some(source) = doc.member(x, "source")?
            && is(&doc, source, "protocol", "anthropic")?
        {
            if is(&doc, source, "event", "message_start")? {
                // Streaming replays the whole envelope; buffered keeps its message members.
                self.start_origin = Some(doc);
            } else if is(&doc, source, "event", "message_delta")? {
                if finished && self.mode == BodyMode::Streaming {
                    self.finish_origin = Some(doc);
                    self.finish_delta(owner, output)?;
                } else if self.mode == BodyMode::Streaming {
                    self.begin(owner, output)?;
                    output(native_event(owner, "message_delta", Some(&doc), |e| {
                        e.bytes(b",\"delta\":{")?;
                        original_members_with_separator(&doc, x, "/delta", false, None, e)?;
                        e.bytes(b"}")?;
                        write_delta_usage(self.usage.as_ref(), e)?;
                        original_members(&doc, x, e)
                    })?)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn opaque(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        kind: Kind,
        choice: Option<u64>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        let source = doc.member(x, "source")?;
        let native = source
            .map(|s| is(&doc, s, "protocol", "anthropic"))
            .transpose()?
            .unwrap_or(false);
        if native && source.is_some_and(|s| is(&doc, s, "event", "content_block").unwrap_or(false)) {
            let index = self.find(&doc, x)?;
            self.blocks[index].document = mapped(owner, |e| doc.write(doc.required(root, "value")?, e))?;
            self.start_block(owner, index, output)?;
        } else if native && self.mode == BodyMode::Streaming {
            let value = doc.required(root, "value")?;
            if matches!(doc.node(value)?.value, Value::Object) && is(&doc, value, "type", "content_block_delta")? {
                let index = self.find(&doc, x)?;
                self.start_block(owner, index, output)?;
                output(native_event(owner, "content_block_delta", Some(&doc), |e| {
                    e.bytes(b",\"index\":")?;
                    e.unsigned(self.blocks[index].index)?;
                    for field in doc.children(value)? {
                        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
                        if doc.name_is(name, "type")? || doc.name_is(name, "index")? {
                            continue;
                        }
                        e.bytes(b",")?;
                        doc.write_name(name, e)?;
                        e.bytes(b":")?;
                        doc.write(field, e)?;
                    }
                    Ok(())
                })?)?;
            } else {
                output(encode::scratch(owner, |e| write_opaque(&doc, x, e))?)?;
            }
        } else {
            self.drop_event(kind, choice, "opaque event has no native buffered carrier");
        }
        Ok(())
    }
    pub(super) fn done(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        if self.operation == Operation::CountTokens {
            let count = self.count.as_ref().ok_or(Error::Schema)?;
            output(encode::scratch(owner, |e| {
                e.bytes(b"{\"input_tokens\":")?;
                count.write(count.required(count.root(), "input_tokens")?, e)?;
                original_members(count, count.required(count.root(), "x_ck")?, e)?;
                e.bytes(b"}")
            })?)?;
        } else {
            if self.finish.is_none() || self.blocks.iter().any(|b| b.open) {
                return Err(Error::Truncated);
            }
            self.begin(owner, output)?;
            if self.mode == BodyMode::Streaming {
                self.finish_delta(owner, output)?;
                output(native_event(owner, "message_stop", Some(&doc), |e| {
                    original_members(&doc, x, e)
                })?)?;
            } else {
                output(encode::scratch(owner, |e| self.buffered(e))?)?;
            }
        }
        self.terminal = true;
        Ok(())
    }
    /// Ends the response with an error of the type an Anthropic upstream reported in `record`,
    /// else the type its status stands for; the message is the gateway's own.
    pub(super) fn error(
        &mut self,
        owner: &mut Writer,
        record: &Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let detail = crate::boundary::ClientError::new(record)?;
        let source_type = if detail.present() {
            detail.field("type")?
        } else {
            record.member(record.root(), "type")?
        };
        let kind = super::super::error_type(record, source_type)?;
        let status = match record.member(record.root(), "status")? {
            Some(n) => record.unsigned(n)?,
            None => 500,
        };
        let kind = match kind {
            Some((kind, _)) => kind,
            None if detail.present() => match detail.status(400)? {
                404 => "not_found_error",
                413 => "request_too_large",
                _ => "invalid_request_error",
            },
            None => super::super::status_error_type(status),
        };
        use ck_provider::codec::gemini::response::{MALFORMED_FUNCTION_CALL, MALFORMED_FUNCTION_CALL_MESSAGE};
        let malformed = match record.member(record.root(), "code")? {
            Some(n) => record.string_is(n, MALFORMED_FUNCTION_CALL)?,
            None => false,
        };
        let message = if malformed {
            MALFORMED_FUNCTION_CALL_MESSAGE
        } else {
            codec::upstream_timeout_message(status).unwrap_or("Response failed")
        };
        if malformed && self.mode == BodyMode::Streaming {
            for index in 0..self.blocks.len() {
                if self.blocks[index].open {
                    self.close_block(owner, index, None, output)?;
                }
            }
        }
        let error = |e: &mut Encoder<'_, '_>| {
            e.bytes(b"\"error\":{\"type\":")?;
            e.string(kind)?;
            e.bytes(b",\"message\":")?;
            detail.write("message", e, message)?;
            e.bytes(b"}")
        };
        if self.mode == BodyMode::Streaming {
            output(event(owner, "error", |e| {
                e.bytes(b",")?;
                error(e)
            })?)?;
        } else {
            output(encode::scratch(owner, |e| {
                e.bytes(b"{\"type\":\"error\",")?;
                error(e)?;
                e.bytes(b"}")
            })?)?;
        }
        self.terminal = true;
        Ok(())
    }
    pub(super) fn buffered(&self, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(b"{")?;
        // message_delta repeats members such as `container`; its later value wins.
        let finish = self.finish.as_ref().ok_or(Error::Schema)?;
        write_base(
            self.base.as_ref().ok_or(Error::Schema)?,
            Some(finish),
            self.alias.as_deref(),
            e,
        )?;
        if let Some(origin) = &self.start_origin {
            let x = origin.required(origin.root(), "x_ck")?;
            original_members_with_separator(origin, x, "/message", true, Some(finish), e)?;
        }
        e.bytes(b",\"content\":[")?;
        // Blocks in start order, as a stream numbers them; an empty text block never starts.
        for (index, &position) in self.order.iter().enumerate() {
            if index != 0 {
                e.bytes(b",")?;
            }
            let block = &self.blocks[position];
            object(&block.document, block.document.root(), &["partial_json"], e)?;
        }
        e.bytes(b"]")?;
        for field in finish.children(finish.root())? {
            e.bytes(b",")?;
            finish.write_name(finish.node(field)?.name.ok_or(Error::Schema)?, e)?;
            e.bytes(b":")?;
            finish.write(field, e)?;
        }
        write_message_usage(self.usage.as_ref(), false, e)?;
        e.bytes(b"}")
    }
}

fn stop_reason(owner: &mut Writer, doc: &Document, reason: usize) -> Result<Document> {
    let x = doc.required(doc.root(), "x_ck")?;
    let mut finish = mapped(owner, |e| {
        e.bytes(b"{\"stop_reason\":")?;
        let native = doc.member(x, "native_finish_reason")?;
        let anthropic = match doc.member(x, "source")? {
            Some(s) => is(doc, s, "protocol", "anthropic")?,
            None => false,
        };
        if anthropic && let Some(native) = native {
            doc.write(native, e)?;
        } else {
            e.string(if doc.string_is(reason, "length")? {
                "max_tokens"
            } else if doc.string_is(reason, "tool_calls")? {
                "tool_use"
            } else if doc.string_is(reason, "content_filter")? {
                "refusal"
            } else {
                "end_turn"
            })?;
        }
        if let Some(source) = doc.member(x, "source")?
            && is(doc, source, "event", "message_delta")?
        {
            original_members_at(doc, x, "/delta", e)?;
        } else {
            original_members(doc, x, e)?;
        }
        e.bytes(b"}")
    })?;
    if finish.member(finish.root(), "stop_sequence")?.is_none() {
        finish.set(finish.root(), "stop_sequence", Value::Null)?;
    }
    Ok(finish)
}
