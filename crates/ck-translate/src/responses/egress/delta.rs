use super::*;

impl<F: FnMut(&'static str, u64)> Egress<F> {
    /// Projects a record that carries a piece of a string. It is read where it is: the response
    /// document takes the piece alone, so a long answer does not hold its records.
    pub(super) fn piece(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        event: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let node = event.root();
        if kind == Kind::Chunk {
            self.chunk_members(owner, &event)?;
        } else {
            self.created(owner, output)?;
        }
        let x = event.required(node, "x_ck")?;
        let Some((item, index)) = find_item(&self.document, &event, x)? else {
            if kind == Kind::Chunk {
                return self.finish_chunk(&event);
            }
            return Err(Error::Schema);
        };
        if search::split(&self.document, item)? {
            return Ok(());
        }
        if kind == Kind::ReasoningSignature {
            return self.signature(owner, &event, item);
        }
        if self.pending == Some(item) && reasoning::delta_says(&event)? {
            self.announce(owner, output)?;
        }
        self.chunk(owner, event, At { node, x, item, index }, output)
    }

    /// Projects one Chat delta: a tool argument fragment, a text, refusal or reasoning fragment,
    /// or standalone logprobs; a chunk without one only carries the finish.
    fn chunk(
        &mut self,
        owner: &mut Writer,
        event: Document,
        at: At,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let choices = event.required(at.node, "choices")?;
        let Some(choice) = event.node(choices)?.first else {
            return self.finish_chunk(&event);
        };
        let delta = event.required(choice, "delta")?;
        if let Some(calls) = event.member(delta, "tool_calls")? {
            for call in event.children(calls)? {
                let function = event.required(call, "function")?;
                if let Some(args) = event.member(function, "arguments")? {
                    // One canonical event contains at most one tool delta.
                    return self.arguments_delta(owner, at, (&event, args), output);
                }
            }
        }
        // An item still unannounced was given nothing to show: only the finish counts.
        if self.pending == Some(at.item) {
            return self.finish_chunk(&event);
        }
        for (from, native, name) in [
            ("content", "text", "response.output_text.delta"),
            ("refusal", "refusal", "response.refusal.delta"),
            ("reasoning_content", "text", "response.reasoning_summary_text.delta"),
        ] {
            // A null member is absent: Chat sends `"content":null` beside tool calls.
            if let Some(value) = event.member(delta, from)?
                && !matches!(event.node(value)?.value, Value::Null)
            {
                let reasoning = from == "reasoning_content";
                return self.text_delta(owner, at, (&event, choice, value), (native, name, reasoning), output);
            }
        }
        if let Some(logprobs) = event.member(choice, "logprobs")?
            && !matches!(event.node(logprobs)?.value, Value::Null)
            && let Some(tokens) = event.member(logprobs, "content")?
        {
            return self.logprobs_delta(owner, at, (event, tokens), output);
        }
        self.finish_chunk(&event)
    }

    fn arguments_delta(
        &mut self,
        owner: &mut Writer,
        At { item, index, .. }: At,
        (event, args): (&Document, usize),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &mut self.document;
        let custom = is(doc, item, "type", "custom_tool_call")?;
        let field = if custom { "input" } else { "arguments" };
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            e.bytes(b",\"delta\":")?;
            event.write(args, e)
        })?;
        let name = if custom {
            "response.custom_tool_call_input.delta"
        } else if is(doc, item, "type", "mcp_call")? {
            "response.mcp_call_arguments.delta"
        } else {
            "response.function_call_arguments.delta"
        };
        self.strings.append(owner, doc, item, field, (event, args))?;
        self.emit(owner, name, |e| write_lease(&payload, e), output)
    }

    fn text_delta(
        &mut self,
        owner: &mut Writer,
        At { x, item, index, .. }: At,
        (event, choice, value): (&Document, usize, usize),
        (native, name, reasoning): (&'static str, &'static str, bool),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &mut self.document;
        let (part, summary, block) = find_part(doc, item, block_index(event, x)?)?.ok_or(Error::Schema)?;
        let name = if reasoning && !summary {
            "response.reasoning_text.delta"
        } else {
            name
        };
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            e.bytes(if summary {
                b",\"summary_index\":"
            } else {
                b",\"content_index\":"
            })?;
            e.unsigned(block)?;
            e.bytes(b",\"delta\":")?;
            event.write(value, e)?;
            write_logprobs(event, choice, name == "response.output_text.delta", e)
        })?;
        self.strings.append(owner, doc, part, native, (event, value))?;
        self.emit(owner, name, |e| write_lease(&payload, e), output)
    }

    fn logprobs_delta(
        &mut self,
        owner: &mut Writer,
        At { x, item, index, .. }: At,
        (event, tokens): (Document, usize),
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &mut self.document;
        // Chat logprobs may arrive without block correlation; they belong to the item's
        // latest content part.
        let found = match find_part(doc, item, block_index(&event, x)?)? {
            Some((part, _, block)) => Some((part, block)),
            None => last_part(doc, item)?,
        };
        let Some((part, block)) = found else {
            (self.diagnostic)("logprobs without a content part", index);
            return Ok(());
        };
        let payload = encode::scratch(owner, |e| {
            item_fields(doc, item, index, e)?;
            e.bytes(b",\"content_index\":")?;
            e.unsigned(block)?;
            e.bytes(b",\"delta\":\"\",\"logprobs\":")?;
            event.write(tokens, e)
        })?;
        let target = match doc.member(part, "logprobs")? {
            Some(n) => n,
            None => doc.set(part, "logprobs", Value::Array)?,
        };
        if event.node(tokens)?.first.is_some() {
            let root = event.root();
            let tokens = doc.absorb(event)? - root + tokens;
            while let Some(token) = doc.node(tokens)?.first {
                doc.detach(tokens, token)?;
                doc.append(target, token)?;
            }
        }
        self.emit(
            owner,
            "response.output_text.delta",
            |e| write_lease(&payload, e),
            output,
        )
    }
}

/// The last content part of `item` with its native content index.
fn last_part(doc: &Document, item: usize) -> Result<Option<(usize, u64)>> {
    let Some(parts) = doc.member(item, "content")? else {
        return Ok(None);
    };
    let Some((index, part)) = doc.children(parts)?.enumerate().last() else {
        return Ok(None);
    };
    Ok(Some((part, native_index(doc, part, "content_index", index as u64)?)))
}
