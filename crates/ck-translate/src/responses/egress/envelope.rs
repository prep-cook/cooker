use super::*;

impl<F: FnMut(&'static str, u64)> Egress<F> {
    /// A request fault or a native protocol error gets the `error` event the SDK raises.
    /// The failed response also carries the code and message for clients that read its envelope.
    pub(super) fn failed(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        record: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        // A stream that fails before its start still opens with `response.created`.
        self.owed |= self.sequence == 0;
        self.created(owner, output)?;
        self.terminal = true;
        let status = crate::boundary::error_status(kind, &record)?;
        let message = codec::upstream_timeout_message(status.into()).unwrap_or("Response failed");
        let detail = crate::boundary::ClientError::new(&record)?;
        let fields = |e: &mut Encoder<'_, '_>| {
            e.bytes(b"\"code\":")?;
            if let Some(code) = detail
                .field("code")?
                .filter(|&n| crate::boundary::string(&record, n).is_ok())
            {
                record.write(code, e)?;
            } else {
                e.string("server_error")?;
            }
            e.bytes(b",\"message\":")?;
            detail.write("message", e, message)
        };
        if kind == Kind::Error && (detail.present() || record.member(record.root(), "type")?.is_some()) {
            self.emit(
                owner,
                "error",
                |e| {
                    e.bytes(b",")?;
                    fields(e)?;
                    e.bytes(b",\"param\":")?;
                    detail.param(e)
                },
                output,
            )?;
        }
        let doc = &mut self.document;
        let root = doc.root();
        doc.set(root, "status", Value::Text("failed"))?;
        let error = doc.set(root, "error", Value::Object)?;
        if detail.present() {
            let projected = crate::boundary::mapped(owner, |e| {
                e.bytes(b"{")?;
                fields(e)?;
                e.bytes(b"}")
            })?;
            let node = doc.absorb(projected)?;
            doc.merge(error, node)?;
        } else {
            doc.set(error, "code", Value::Text("server_error"))?;
            doc.set(error, "message", Value::Text(message))?;
        }
        order_array(doc, doc.required(root, "output")?, "output_index", owner)?;
        let response = encode::scratch(owner, |e| write_response(doc, &self.shown, self.foreign, e))?;
        if self.mode == BodyMode::Buffered {
            return output(response);
        }
        self.emit(
            owner,
            "response.failed",
            |e| {
                e.bytes(b",\"response\":")?;
                write_lease(&response, e)
            },
            output,
        )
    }

    /// Shows `model` as the response's model whatever the source reports: the alias a
    /// force-mapped client model names.
    pub fn show_model(&mut self, model: &str) {
        self.shown.model = Some(model.to_owned());
    }

    /// The client follows local turns, never a provider's private chain.
    pub fn show_previous(&mut self, id: LocalId) {
        self.shown.previous = Some(id);
    }

    /// Shows `store: true` whatever the source reports: cooker stores the turn for continuation.
    pub fn show_stored(&mut self) {
        self.shown.stored = true;
    }

    /// Shows `background: true` whatever the source reports: cooker runs the turn in the
    /// background and the upstream serves an ordinary one.
    pub fn show_background(&mut self) {
        self.shown.background = true;
    }

    /// Repeats request-derived response fields when the source does not supply them.
    /// A Responses source's own values replace these by merge.
    /// Call it before the first record: `Closed` once any output was written.
    pub fn echo(&mut self, owner: &mut Writer, request: codec::RequestView<'_>) -> Result<()> {
        ck_provider::boundary::enter(self.owner, owner, self.terminal || self.owed || self.sequence > 0)?;
        let echoed = super::super::mapped(owner, |e| super::super::request::write_echo(request.document, e))?;
        let doc = &mut self.document;
        let node = doc.absorb(echoed)?;
        doc.merge(doc.root(), node)
    }

    /// Restores the source's model, creation time and status, and a foreign source's
    /// `service_tier`, which an item can precede every chunk of; `response.created` is owed until
    /// `created` publishes it. Fields the source did not supply keep the response's own values,
    /// and the exchange id stays.
    pub(super) fn response_start(&mut self, incoming: Document) -> Result<()> {
        let x = incoming.required(incoming.root(), "x_ck")?;
        self.foreign = match incoming.member(x, "source")? {
            Some(source) => !is(&incoming, source, "protocol", "responses")?,
            None => true,
        };
        let tier = self.foreign.then_some(("service_tier", "service_tier"));
        let doc = &mut self.document;
        let target = doc.root();
        let node = doc.absorb(incoming)?;
        let fields = [("model", "model"), ("created", "created_at"), ("status", "status")];
        for (from, to) in fields.into_iter().chain(tier) {
            // A synthesized creation time is taken too: a replay of the stream then repeats it.
            if let Some(value) = doc.remove(node, from)?
                && (from == "created" || !codec::identity::synthetic(doc, node, from)?)
            {
                let target = doc.set(target, to, Value::Null)?;
                doc.transplant(target, value)?;
            }
        }
        self.owed = true;
        Ok(())
    }

    /// Takes a chunk's root `model`, and a foreign source's `service_tier`, when they differ from
    /// the response's; its `id` does not replace the exchange id.
    pub(super) fn chunk_members(&mut self, owner: &mut Writer, chunk: &Document) -> Result<()> {
        // A Responses source's snapshot has its own tier, which may be a later `null`.
        let tier = self.foreign.then_some("service_tier");
        let doc = &mut self.document;
        let root = doc.root();
        for name in ["model"].into_iter().chain(tier) {
            let Some(value) = chunk.member(chunk.root(), name)? else {
                continue;
            };
            if let Some(held) = doc.member(root, name)?
                && equal(doc, held, chunk, value)?
            {
                continue;
            }
            let value = doc.absorb(super::super::mapped(owner, |e| chunk.write(value, e))?)?;
            let target = doc.set(root, name, Value::Null)?;
            doc.transplant(target, value)?;
        }
        Ok(())
    }

    /// Publishes the owed `response.created` with the response as it stands. Every event other
    /// than a heartbeat, usage, start, opaque record or chunk calls it before its own output; a
    /// chunk with output follows the start of its item, and the finish chunk writes nothing.
    pub(super) fn created(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if !self.owed {
            return Ok(());
        }
        self.owed = false;
        let response = encode::scratch(owner, |e| write_response(&self.document, &self.shown, self.foreign, e))?;
        for name in ["response.created", "response.in_progress"] {
            if name == "response.in_progress" && !self.foreign {
                break;
            }
            self.emit(
                owner,
                name,
                |e| {
                    e.bytes(b",\"response\":")?;
                    write_lease(&response, e)
                },
                output,
            )?;
        }
        Ok(())
    }

    /// History needs only the ordered output, not the response envelope or its events.
    pub(in crate::responses) fn history(mut self, owner: &mut Writer) -> Result<Document> {
        if self.images.iter().any(|image| !image.closed) {
            return Err(Error::Truncated);
        }
        self.strings.complete(owner, &mut self.document)?;
        let doc = &mut self.document;
        order_array(doc, doc.required(doc.root(), "output")?, "output_index", owner)?;
        Ok(self.document)
    }

    /// Closes the response: buffered mode writes the body, streaming the terminal event and,
    /// when the source's contract ends its stream with one, the `data: [DONE]` sentinel.
    pub(super) fn done(
        &mut self,
        owner: &mut Writer,
        incoming: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.images.iter().any(|image| !image.closed) || self.audio.iter().any(|audio| !audio.closed) {
            return Err(Error::Truncated);
        }
        self.created(owner, output)?;
        self.terminal = true;
        let doc = &mut self.document;
        let root = doc.root();
        if is(doc, root, "status", "in_progress")? {
            doc.set(root, "status", Value::Text("completed"))?;
        }
        let x = incoming.required(incoming.root(), "x_ck")?;
        let sentinel = match incoming.member(x, "source")? {
            Some(source) => {
                is(&incoming, source, "protocol", "responses")? && is(&incoming, source, "sentinel", "[DONE]")?
            }
            None => false,
        };
        if let Some(refusal) = incoming.member(x, "refusal")? {
            let relative = refusal - incoming.root();
            let refusal = doc.absorb(incoming)? + relative;
            let error = doc.set(root, "error", Value::Null)?;
            doc.transplant(error, refusal)?;
        }
        order_array(doc, doc.required(root, "output")?, "output_index", owner)?;
        let response = encode::scratch(owner, |e| write_response(doc, &self.shown, self.foreign, e))?;
        if self.mode == BodyMode::Buffered {
            return output(response);
        }
        let name = if is(doc, root, "status", "incomplete")? {
            "response.incomplete"
        } else {
            "response.completed"
        };
        self.emit(
            owner,
            name,
            |e| {
                e.bytes(b",\"response\":")?;
                write_lease(&response, e)
            },
            output,
        )?;
        if sentinel {
            output(encode::scratch(owner, |e| e.bytes(b"data: [DONE]\n\n"))?)?;
        }
        Ok(())
    }

    /// Restores native response fields, or writes or drops an unknown event. Only the fields read
    /// or replace a string that is still arriving: a source may send an unknown event per piece.
    pub(super) fn opaque(
        &mut self,
        owner: &mut Writer,
        incoming: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = incoming.root();
        if is(&incoming, root, "name", "responses.response")? {
            let progress = match incoming
                .member(root, "x_ck")?
                .map(|x| incoming.member(x, "source"))
                .transpose()?
            {
                Some(Some(source)) => is(&incoming, source, "event", "response.in_progress")?,
                _ => false,
            };
            let doc = &mut self.document;
            self.strings.complete(owner, doc)?;
            let node = doc.absorb(incoming)?;
            let value = doc.required(node, "value")?;
            super::super::opaque::preserve_carrier_collision(doc, value)?;
            // The snapshot's own id never replaces the exchange id.
            doc.remove(value, "id")?;
            doc.merge(doc.root(), value)?;
            // Every snapshot carries the native identity, so the owed `response.created` follows
            // its merge rather than a synthesized start.
            self.created(owner, output)?;
            if !progress || self.mode == BodyMode::Buffered {
                return Ok(());
            }
            let doc = &self.document;
            let response = encode::scratch(owner, |e| write_response(doc, &self.shown, self.foreign, e))?;
            return self.emit(
                owner,
                "response.in_progress",
                |e| {
                    e.bytes(b",\"response\":")?;
                    write_lease(&response, e)
                },
                output,
            );
        }
        if is(&incoming, root, "name", "responses.audio")? {
            let node = self.document.absorb(incoming)?;
            let at = self.audio_index(node)?.ok_or(Error::Schema)?;
            let doc = &mut self.document;
            let value = doc.required(node, "value")?;
            return doc.merge(self.audio[at].audio, value);
        }
        // Only a Responses source's own unknown event reaches the client, as that native event; a
        // buffered body has no place for events, and extension fields of mapped events have none
        // in the events this egress writes.
        let native = match incoming.member(incoming.required(root, "x_ck")?, "source")? {
            Some(source) => is(&incoming, source, "protocol", "responses")?,
            None => false,
        };
        if self.mode == BodyMode::Buffered || !native || is(&incoming, root, "name", "responses.fields")? {
            (self.diagnostic)("opaque", 0);
            return Ok(());
        }
        let sequence = self.sequence;
        if matches!(incoming.node(incoming.required(root, "value")?)?.value, Value::Object) {
            self.sequence = sequence.checked_add(1).ok_or(Error::Limit)?;
        }
        output(encode::scratch(owner, |e| {
            super::super::opaque::write(&incoming, sequence, e)
        })?)
    }

    /// Stores the usage object: the native value when the source was Responses, otherwise the
    /// Responses projection of the canonical snapshot. A source may send one with every piece, so
    /// only the latest is kept.
    pub(super) fn usage(&mut self, owner: &mut Writer, mut incoming: Document) -> Result<()> {
        let usage = incoming.required(incoming.root(), "usage")?;
        let value = super::super::usage::project(&mut incoming, usage)?;
        let doc = &mut self.document;
        let target = doc.set(doc.root(), "usage", Value::Null)?;
        self.strings.replace(owner, target, |e| incoming.write(value, e))
    }

    /// Appends one compact output item. An Anthropic compaction block becomes a native
    /// `compaction` item whose `encrypted_content` carries the block unchanged (Settled 71),
    /// so the client can send it back; any other protocol's opaque item is refused.
    pub(super) fn compact(
        &mut self,
        owner: &mut Writer,
        node: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let doc = &mut self.document;
        let output_node = doc.required(doc.root(), "output")?;
        let mut item = doc.required(node, "item")?;
        let opaque = is(doc, item, "type", "opaque")?;
        if opaque {
            let block = doc.required(item, "value")?;
            if !is(doc, item, "protocol", "anthropic")? || !is(doc, block, "type", "compaction")? {
                return Err(Error::Unsupported);
            }
            let native = encode::scratch(owner, |e| doc.write(block, e))?;
            let response = self.id.as_str();
            let id = format!("cmp_{}", response.strip_prefix("resp_").unwrap_or(response));
            let carried = encode::scratch(owner, |e| {
                e.bytes(b"{\"type\":\"compaction\",\"id\":")?;
                e.string(&id)?;
                e.bytes(b",\"encrypted_content\":\"")?;
                super::super::opaque::write_carrier(&native, e)?;
                e.bytes(b"\"}")
            })?;
            item = doc.import_json(owner, carried)?;
        } else {
            doc.detach(node, item)?;
            if doc.member(item, "id")?.is_none() {
                let index = doc.children(output_node)?.count() as u64;
                let prefix = ids::item_prefix(doc, item)?;
                let id =
                    ck_provider::codec::identity::answer_id(prefix, self.id, codec::media::local_id(b'i', index)?)?;
                doc.set_id(item, "id", id)?;
            }
        }
        doc.append(output_node, item)?;
        // The upstream returns its only block whole, even for a streamed trigger.
        if opaque && self.mode == BodyMode::Streaming {
            self.emit_item(owner, (item, 0), "response.output_item.added", output)?;
            self.emit_item(owner, (item, 0), "response.output_item.done", output)?;
        }
        Ok(())
    }
}
