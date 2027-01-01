use super::super::opaque::{SIGNS_NEXT, SIGNS_PREVIOUS};
use super::*;
use ck_provider::codec::{
    identity::{answer_id, source_call},
    media::local_id,
};

impl<F: FnMut(&'static str, u64)> Egress<F> {
    pub(super) fn emit_item(
        &mut self,
        owner: &mut Writer,
        (item, index): (usize, u64),
        name: &str,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let payload = encode::scratch(owner, |e| {
            e.bytes(b",\"output_index\":")?;
            e.unsigned(index)?;
            e.bytes(b",\"item\":")?;
            write_item(&self.document, item, e)
        })?;
        self.emit(owner, name, |e| write_lease(&payload, e), output)
    }

    /// Appends a native output item and publishes `response.output_item.added`.
    pub(super) fn item_start(
        &mut self,
        owner: &mut Writer,
        node: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &self.document;
        let x = doc.required(node, "x_ck")?;
        self.open_item(owner, x, (doc.member(node, "attributes")?, None), output)
            .map(|_| ())
    }

    fn open_item(
        &mut self,
        owner: &mut Writer,
        x: usize,
        (attributes, id): (Option<usize>, Option<LocalId>),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<usize> {
        let doc = &mut self.document;
        let output_node = doc.required(doc.root(), "output")?;
        let item = doc.add(None, Value::Object)?;
        doc.append(output_node, item)?;
        if let Some(attributes) = attributes {
            doc.merge(item, attributes)?;
        }
        let native = doc.member(item, "type")?.is_some();
        if !native {
            doc.set(item, "type", Value::Text("message"))?;
        }
        if let Some(id) = id {
            doc.set_id(item, "id", id)?;
        } else if doc.member(item, "id")?.is_none() {
            let prefix = ids::item_prefix(doc, item)?;
            let id = ids::scoped_id(doc, x, "item_id", self.id, prefix)?;
            doc.set_id(item, "id", id)?;
        }
        if !is(doc, item, "type", "compaction")? {
            doc.set(item, "status", Value::Text("in_progress"))?;
        }
        if is(doc, item, "type", "message")? {
            if doc.member(item, "role")?.is_none() {
                doc.set(item, "role", Value::Text("assistant"))?;
            }
            doc.set(item, "content", Value::Array)?;
        } else if is(doc, item, "type", "reasoning")? {
            doc.set(item, "summary", Value::Array)?;
        }
        initialize_call(doc, item)?;
        doc.bind_origin(item, x, None)?;
        if !native {
            self.pending = Some(item);
            return Ok(item);
        }
        let index = native_index(doc, item, "output_index", doc.children(output_node)?.count() as u64 - 1)?;
        self.emit_item(owner, (item, index), "response.output_item.added", output)?;
        Ok(item)
    }

    /// Closes an announced message at a block boundary and gives its later blocks a fresh item.
    fn cut_message(
        &mut self,
        owner: &mut Writer,
        at: At,
        id: LocalId,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<At> {
        self.document.set(at.item, "status", Value::Text("completed"))?;
        self.emit_item(owner, (at.item, at.index), "response.output_item.done", output)?;
        self.document.unbind_origin(at.item)?;
        let item = self.open_item(owner, at.x, (None, Some(id)), output)?;
        let index = position(&self.document, item)?;
        Ok(At { item, index, ..at })
    }

    /// Turns the item into a function or custom call with the restored call identity. A source
    /// that carries calls inside a message item (Chat, Anthropic) gets one call item per call.
    pub(super) fn tool_start(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, x, .. } = at;
        if self.pending == Some(at.item) {
            self.signature_item(owner, at, Some(SIGNS_NEXT), output)?;
        }
        let doc = &self.document;
        let search = search::start(doc, node, x)?;
        let separate = is(doc, at.item, "type", "message")?;
        // Block-scoped calls follow closed text. Calls outside blocks can overlap text that
        // is still arriving, so they cannot close the message here.
        let at = if self.foreign && separate && self.pending != Some(at.item) && block_index(doc, x)?.is_some() {
            let id = ids::scoped_id(doc, x, "tool_call_id", self.id, "msg_")?;
            self.cut_message(owner, at, id, output)?
        } else {
            at
        };
        if search {
            return self.search_start(owner, at, output);
        }
        let doc = &mut self.document;
        if is(doc, node, "kind", "server")? && super::super::response::Server::from_item(doc, at.item)?.is_some() {
            return Ok(());
        }
        let custom = is(doc, node, "kind", "custom")?;
        let (item, index) = if separate {
            let prefix = if custom { "ctc_" } else { "fc_" };
            let id = ids::scoped_id(doc, x, "tool_call_id", self.id, prefix)?;
            call_item(doc, at, id, self.pending)?
        } else {
            (at.item, at.index)
        };
        if custom {
            doc.set(item, "type", Value::Text("custom_tool_call"))?;
        } else {
            doc.set(item, "type", Value::Text("function_call"))?;
        }
        for name in ["name", "namespace"] {
            if let Some(value) = doc.member(node, name)? {
                let target = doc.set(item, name, Value::Null)?;
                doc.transplant(target, value)?;
            }
        }
        if let Some(value) = source_call(doc, x)? {
            let target = doc.set(item, "call_id", Value::Null)?;
            doc.transplant(target, value)?;
        } else if doc.member(item, "call_id")?.is_none() {
            let id = ids::scoped_id(doc, x, "tool_call_id", self.id, "call_")?;
            doc.set_id(item, "call_id", id)?;
        }
        if !separate {
            return Ok(());
        }
        initialize_call(doc, item)?;
        self.emit_item(owner, (item, index), "response.output_item.added", output)
    }

    /// Opens a content or summary part and publishes its added event.
    pub(super) fn block_start(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, x, .. } = at;
        let summary = summary_part(&self.document, node, x)?;
        let thinking = is(&self.document, node, "kind", "thinking")? || is(&self.document, node, "kind", "reasoning")?;
        if super::redacted(&self.document, node)? || super::call_only(&self.document, node)? {
            // `redacted` drops its data and `tool_start` makes the call's item: no part here.
            return Ok(());
        }
        let doc = &self.document;
        let (item, index) = if (summary || thinking) && is(doc, at.item, "type", "message")? {
            let at = if self.pending != Some(at.item)
                && let Some(source) = doc.member(x, "source")?
                && is(doc, source, "protocol", "anthropic")?
            {
                let block = doc.unsigned(doc.required(x, "block_index")?)?;
                let id = answer_id("msg_", self.id, local_id(b'b', block)?)?;
                self.cut_message(owner, at, id, output)?
            } else {
                at
            };
            self.reasoning_item(owner, at, output)?
        } else {
            (at.item, at.index)
        };
        let doc = &mut self.document;
        if thinking
            && let Some(attributes) = doc.member(node, "attributes")?
            && is(doc, attributes, "type", "encrypted")?
        {
            return Ok(());
        }
        let parts = match doc.member(item, if summary { "summary" } else { "content" })? {
            Some(p) => p,
            None => doc.set(item, if summary { "summary" } else { "content" }, Value::Array)?,
        };
        let part = doc.add(None, Value::Object)?;
        doc.append(parts, part)?;
        if super::native(doc, x)?
            && let Some(attrs) = doc.member(node, "attributes")?
        {
            doc.merge(part, attrs)?;
        }
        if !is(doc, node, "kind", "opaque")? || doc.member(part, "type")?.is_none() {
            let kind = if is(doc, node, "kind", "refusal")? {
                "refusal"
            } else if summary {
                "summary_text"
            } else if thinking {
                "reasoning_text"
            } else {
                "output_text"
            };
            doc.set(part, "type", Value::Text(kind))?;
        }
        if is(doc, node, "kind", "opaque")? {
            doc.bind_origin(part, x, Some(OPAQUE_PART))?;
        } else {
            initialize_part(doc, part)?;
            doc.bind_origin(part, x, None)?;
        }
        // A part of an item not yet announced is announced with it.
        if self.pending == Some(item) {
            return Ok(());
        }
        self.part_added(owner, (item, index), (part, summary), output)
    }

    /// Restores a native server tool result, code or grounding onto its item.
    pub(super) fn execution(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, x, item, index } = at;
        let doc = &mut self.document;
        let source = doc.member(x, "source")?;
        let server = super::super::response::Server::from_item(doc, item)?;
        if let (Some(source), Some(server)) = (source, server)
            && is(doc, source, "protocol", "responses")?
        {
            let value = doc.required(node, "value")?;
            if kind == Kind::CodeExecution
                && server == super::super::response::Server::Code
                && is(doc, node, "phase", "code")?
            {
                if matches!(doc.node(value)?.value, Value::Null) {
                    doc.set(item, "code", Value::Null)?;
                    return Ok(());
                }
                let done = is(doc, source, "event", "response.code_interpreter_call_code.done")?;
                if let Some(code) = doc.member(item, "code")?
                    && matches!(doc.node(code)?.value, Value::Null)
                {
                    doc.remove(item, "code")?;
                }
                doc.detach(node, value)?;
                append_fragment(doc, item, "code", value)?;
                let payload = encode::scratch(owner, |e| {
                    item_fields(doc, item, index, e)?;
                    if done {
                        super::super::member(doc, item, "code", e)
                    } else {
                        e.bytes(b",\"delta\":")?;
                        doc.write(value, e)
                    }
                })?;
                return self.emit(
                    owner,
                    if done {
                        "response.code_interpreter_call_code.done"
                    } else {
                        "response.code_interpreter_call_code.delta"
                    },
                    |e| write_lease(&payload, e),
                    output,
                );
            }
            for field in server.fields() {
                if is(doc, x, "responses_field", field)? {
                    let target = doc.set(item, field, Value::Null)?;
                    doc.transplant(target, value)?;
                    return Ok(());
                }
            }
        }
        (self.diagnostic)("unsupported execution event", 0);
        Ok(())
    }

    /// Appends the encrypted reasoning fragment of `event` to the item.
    pub(super) fn signature(&mut self, owner: &mut Writer, event: &Document, item: usize) -> Result<()> {
        let doc = &mut self.document;
        let node = event.root();
        // One that comes after its call was shown waits on the call's message for the block's end.
        let item = match self.pending {
            Some(message) if is(event, node, "kind", "gemini")? && split_call(doc, item)? => message,
            _ => item,
        };
        let fragment = event.required(node, "fragment")?;
        // A provisional null from the item's start attributes gives way to the content.
        if let Some(previous) = doc.member(item, "encrypted_content")?
            && matches!(doc.node(previous)?.value, Value::Null)
        {
            doc.remove(item, "encrypted_content")?;
        }
        self.strings
            .append(owner, doc, item, "encrypted_content", (event, fragment))
    }

    /// Drops redacted reasoning: Responses has no place for another provider's redacted data.
    pub(super) fn redacted(&mut self) -> Result<()> {
        (self.diagnostic)("redacted reasoning", 0);
        Ok(())
    }

    /// Publishes the done event of a content or summary part.
    pub(super) fn block_end(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { x, item, index, .. } = at;
        if let Some(message) = self.silent(item)? {
            return self.end_silent_block(owner, at, message, output);
        }
        let doc = &self.document;
        if let Some((part, summary, block)) = find_part(doc, item, block_index(doc, x)?)? {
            self.finish_citations(owner, at, (part, block), output)?;
            let doc = &mut self.document;
            restore_originals(doc, x, part)?;
            let opaque = doc
                .origin(part)?
                .is_some_and(|(_, carrier)| carrier == Some(OPAQUE_PART));
            let text = match text_done(doc, part)?.filter(|_| !opaque) {
                Some((name, field)) => Some((
                    name,
                    encode::scratch(owner, |e| {
                        item_fields(doc, item, index, e)?;
                        e.bytes(if summary {
                            b",\"summary_index\":"
                        } else {
                            b",\"content_index\":"
                        })?;
                        e.unsigned(block)?;
                        e.bytes(b",")?;
                        e.string(field)?;
                        e.bytes(b":")?;
                        match doc.member(part, field)? {
                            Some(value) => doc.write(value, e)?,
                            None => e.bytes(b"\"\"")?,
                        }
                        write_logprobs(doc, part, name == "response.output_text.done", e)
                    })?,
                )),
                None => None,
            };
            let payload = encode::scratch(owner, |e| {
                item_fields(doc, item, index, e)?;
                e.bytes(if summary {
                    b",\"summary_index\":"
                } else {
                    b",\"content_index\":"
                })?;
                e.unsigned(block)?;
                e.bytes(b",\"part\":")?;
                write_part(doc, part, e)
            })?;
            if let Some((name, done)) = text {
                self.emit(owner, name, |e| write_lease(&done, e), output)?;
            }
            self.emit(
                owner,
                if summary {
                    "response.reasoning_summary_part.done"
                } else {
                    "response.content_part.done"
                },
                |e| write_lease(&payload, e),
                output,
            )?;
        }
        let doc = &mut self.document;
        if !doc
            .origin(item)?
            .is_some_and(|(_, carrier)| carrier == Some(REASONING_ITEM))
        {
            return Ok(());
        }
        doc.set(item, "status", Value::Text("completed"))?;
        self.emit_item(owner, (item, index), "response.output_item.done", output)
    }

    /// The unannounced message a block of output item `item` belongs to, if there is one.
    fn silent(&self, item: usize) -> Result<Option<usize>> {
        let call = split_call(&self.document, item)?;
        Ok(self.pending.filter(|&message| message == item || call))
    }

    /// Ends a block of the unannounced `message`: its part showed nothing and is dropped, and a
    /// signature the message holds moves to an item of its own. It signs the call of `at` when it
    /// waited for a call already shown.
    fn end_silent_block(
        &mut self,
        owner: &mut Writer,
        at: At,
        message: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let mark = (at.item != message).then_some(SIGNS_PREVIOUS);
        drop_part(&mut self.document, message, at.x)?;
        self.signature_item(owner, At { item: message, ..at }, mark, output)
    }

    /// Publishes the done event of a call's arguments or input.
    pub(super) fn tool_end(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, item, index, .. } = at;
        let doc = &mut self.document;
        if let Some(server) = super::super::response::Server::from_item(doc, item)?
            && !matches!(
                server,
                super::super::response::Server::Mcp | super::super::response::Server::XSearch
            )
        {
            return Ok(());
        }
        let custom = is(doc, item, "type", "custom_tool_call")?;
        let mcp = is(doc, item, "type", "mcp_call")?;
        let field = if custom { "input" } else { "arguments" };
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            super::super::member(doc, item, field, e)
        })?;
        let item_done = if split_call(doc, item)? {
            let status = doc.node(doc.required(node, "status")?)?.value;
            doc.set(item, "status", status)?;
            Some(encode::scratch(owner, |e| {
                e.bytes(b",\"output_index\":")?;
                e.unsigned(index)?;
                e.bytes(b",\"item\":")?;
                write_item(doc, item, e)
            })?)
        } else {
            None
        };
        self.emit(
            owner,
            if custom {
                "response.custom_tool_call_input.done"
            } else if mcp {
                "response.mcp_call_arguments.done"
            } else {
                "response.function_call_arguments.done"
            },
            |e| write_lease(&payload, e),
            output,
        )?;
        match item_done {
            Some(done) => self.emit(owner, "response.output_item.done", |e| write_lease(&done, e), output),
            None => Ok(()),
        }
    }

    /// Finishes the item status and order, and publishes `response.output_item.done`.
    pub(super) fn item_end(
        &mut self,
        owner: &mut Writer,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let At { node, item, index, .. } = at;
        if self.pending == Some(item) {
            let doc = &mut self.document;
            if doc.node(doc.required(item, "content")?)?.first.is_none() {
                // Nothing but split-out reasoning: the message item is never announced.
                self.pending = None;
                let output_node = doc.required(doc.root(), "output")?;
                return doc.detach(output_node, item);
            }
            self.announce(owner, output)?;
        }
        let doc = &mut self.document;
        let compaction = is(doc, item, "type", "compaction")?;
        if let Some(attrs) = doc.member(node, "attributes")? {
            if compaction && doc.member(attrs, "status")?.is_none() {
                doc.remove(item, "status")?;
            }
            // A late snapshot may supply an id only if no generated id was already published.
            if self.mode == BodyMode::Streaming && matches!(doc.node(doc.required(item, "id")?)?.value, Value::Id(_)) {
                doc.remove(attrs, "id")?;
            }
            doc.merge(item, attrs)?;
        }
        if !compaction && (doc.member(item, "status")?.is_none() || is(doc, item, "status", "in_progress")?) {
            doc.set(
                item,
                "status",
                Value::Text(if is(doc, node, "status", "incomplete")? {
                    "incomplete"
                } else {
                    "completed"
                }),
            )?;
        }
        for (field, index_field) in [("content", "content_index"), ("summary", "summary_index")] {
            if let Some(parts) = doc.member(item, field)? {
                order_array(doc, parts, index_field, owner)?;
            }
        }
        self.emit_item(owner, (item, index), "response.output_item.done", output)
    }
}

/// Drops the part of event `x` from the unannounced message `item`: it showed nothing, and an
/// item left without parts is dropped at its end.
fn drop_part(doc: &mut Document, item: usize, x: usize) -> Result<()> {
    if let Some((part, ..)) = find_part(doc, item, block_index(doc, x)?)? {
        doc.detach(doc.required(item, "content")?, part)?;
    }
    Ok(())
}

/// Gives a call item the empty arguments or input that native clients append deltas to.
fn initialize_call(doc: &mut Document, item: usize) -> Result<()> {
    let field = if is(doc, item, "type", "function_call")? {
        "arguments"
    } else if is(doc, item, "type", "custom_tool_call")? {
        "input"
    } else {
        return Ok(());
    };
    if doc.member(item, field)?.is_none() {
        doc.set(item, field, Value::Text(""))?;
    }
    Ok(())
}

/// The done event and full-value member that close a text, refusal or reasoning part.
fn text_done(doc: &Document, part: usize) -> Result<Option<(&'static str, &'static str)>> {
    for (kind, name, field) in [
        ("output_text", "response.output_text.done", "text"),
        ("refusal", "response.refusal.done", "refusal"),
        ("reasoning_text", "response.reasoning_text.done", "text"),
        ("summary_text", "response.reasoning_summary_text.done", "text"),
    ] {
        if is(doc, part, "type", kind)? {
            return Ok(Some((name, field)));
        }
    }
    Ok(None)
}

/// Whether output item `item` is a call split out of its message.
fn split_call(doc: &Document, item: usize) -> Result<bool> {
    Ok(doc.origin(item)?.is_some_and(|(_, carrier)| carrier == Some(CALL_ITEM)))
}

/// Appends a call split out of a message item, ahead of that message if still unannounced.
pub(super) fn call_item(doc: &mut Document, at: At, id: LocalId, pending: Option<usize>) -> Result<(usize, u64)> {
    let output = doc.required(doc.root(), "output")?;
    let item = doc.add(None, Value::Object)?;
    doc.append(output, item)?;
    doc.set_id(item, "id", id)?;
    doc.set(item, "status", Value::Text("in_progress"))?;
    doc.bind_origin(item, at.x, Some(CALL_ITEM))?;
    if pending == Some(at.item) {
        doc.detach(output, at.item)?;
        doc.append(output, at.item)?;
    }
    Ok((item, position(doc, item)?))
}
