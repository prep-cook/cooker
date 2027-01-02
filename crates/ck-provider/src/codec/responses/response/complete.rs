use super::*;
use crate::{codec::images::response::usage as image_usage, reported_error::ReportedError};

impl Ingress {
    /// Only the upstream leg streams. The client still gets a buffered compact answer.
    pub(crate) fn compact_stream(owner: &mut Writer, identity: Identity, limit: u64) -> Result<Self> {
        let mut ingress = Self::with_mode(owner, identity, Operation::Compact, BodyMode::Streaming, limit)?;
        ingress.classified_failures();
        Ok(ingress)
    }

    pub(super) fn fail_with(
        &mut self,
        owner: &mut Writer,
        status: u16,
        scope: &'static str,
        detail: Option<&crate::reported_error::ReportedError>,
    ) -> Result<()> {
        crate::boundary::enter(
            self.owner,
            owner,
            self.failed || (self.state.terminal && !self.state.held),
        )?;
        self.failed = true;
        self.state.failure(owner, status, scope, detail)
    }
}

impl State {
    /// An interrupted response's `null` keeps the counts reported earlier.
    pub(super) fn update_usage(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<bool> {
        let Some(usage) = doc.member(root, "usage")? else {
            return Ok(false);
        };
        if self.interrupted && matches!(doc.node(usage)?.value, Value::Null) {
            return Ok(false);
        }
        self.usage.update(owner, doc, usage)?;
        Ok(true)
    }

    pub(super) fn lifecycle_usage(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if self.update_usage(owner, doc, root)? {
            self.usage.emit(owner, &mut self.emitter, false)?;
        }
        Ok(())
    }

    pub(super) fn failure(
        &mut self,
        owner: &mut Writer,
        status: u16,
        scope: &'static str,
        detail: Option<&crate::reported_error::ReportedError>,
    ) -> Result<()> {
        if !self.terminal || self.held {
            if self.summary.is_some() && self.usage.seen() {
                self.start(owner, None)?;
                // Invalid usage must not replace the failure the executor classified.
                if let Err(Error::Storage(error)) = self.usage.emit(owner, &mut self.emitter, true) {
                    return Err(Error::Storage(error));
                }
            }
            codec::upstream_failure_with(&mut self.emitter, owner, status, scope, detail)?;
            self.terminal = true;
            self.held = false;
        }
        Ok(())
    }

    pub(super) fn lifecycle_exclusions(&self) -> &'static [&'static str] {
        if self.streamed_compact.is_some() {
            &["output", "usage", "audio", "object"]
        } else if self.private_reference {
            &["output", "usage", "audio", "previous_response_id"]
        } else {
            &["output", "usage", "audio"]
        }
    }

    /// The done item, not the terminal output array, carries the compaction result.
    pub(super) fn compact_item(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        let item = doc.required(doc.root(), "item")?;
        if self.streamed_compact == Some(false) && is(doc, item, "type", "compaction")? {
            self.start(owner, None)?;
            self.publish_compact(owner, doc, item)?;
            self.streamed_compact = Some(true);
        }
        Ok(())
    }

    pub(super) fn complete_compact(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        root: usize,
        complete: bool,
    ) -> Result<()> {
        if complete && !is(doc, root, "status", "incomplete")? {
            return self.complete(owner, doc, root);
        }
        self.lifecycle(owner, doc, root)?;
        self.failure(owner, 502, "upstream", None)
    }

    fn publish_compact(&mut self, owner: &mut Writer, doc: &Document, item: usize) -> Result<()> {
        self.emitter
            .emit(
                owner,
                Kind::Compact,
                Scope::default(),
                |e| {
                    e.bytes(b",\"item\":")?;
                    doc.write(item, e)
                },
                |_| Ok(()),
            )
            .map(drop)
    }

    /// Validates the terminal response and reconciles it with what was published, then ends
    /// the stream with the final usage, the native response fields and `done`.
    pub(super) fn complete(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if is(doc, root, "status", "failed")?
            || doc
                .member(root, "error")?
                .is_some_and(|n| !matches!(doc.node(n).map(|n| n.value), Ok(Value::Null)))
        {
            return self.fail(owner, doc, root);
        }
        if let Err(error) = self.complete_content(owner, doc, root) {
            if self.interrupted {
                // Cut short on the gateway's request, it still owes the usage it reports.
                self.lifecycle(owner, doc, root)?;
                self.tool_usage(owner, doc, root)?;
            }
            return Err(error);
        }
        if let Some(publish) = self.final_usage.take() {
            publish(&mut self.emitter, owner)?;
        }
        self.update_usage(owner, doc, root)?;
        self.usage.emit(owner, &mut self.emitter, true)?;
        self.tool_usage(owner, doc, root)?;
        let skip = self.lifecycle_exclusions();
        self.emitter.emit(
            owner,
            Kind::Opaque,
            Scope::default(),
            |e| {
                e.bytes(b",\"name\":\"responses.response\",\"format\":\"json\",\"value\":")?;
                object(doc, root, skip, e)
            },
            |_| Ok(()),
        )?;
        let sentinel = self.sentinel;
        self.emitter.emit(
            owner,
            Kind::Done,
            Scope::default(),
            |_| Ok(()),
            |e| {
                if sentinel {
                    e.bytes(b",\"source\":{\"protocol\":\"responses\",\"sentinel\":\"[DONE]\"}")?;
                }
                Ok(())
            },
        )?;
        self.terminal = true;
        Ok(())
    }

    /// Publishes what the image tool used for terminal response `root`, apart from the model's
    /// usage. OpenAI reports zeros for a response that ran no such tool, which is no usage.
    fn tool_usage(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if let Some(report) = image_usage::tool_report(doc, root)?
            && image_usage::counts_tokens(doc, report)?
        {
            image_usage::publish_tool(
                &mut self.emitter,
                "responses",
                owner,
                doc,
                root,
                report,
                self.image_tool.as_deref(),
            )?;
        }
        Ok(())
    }

    /// Reconciles the terminal response's status, audio and output with what was published.
    fn complete_content(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if let Some(status) = doc.member(root, "status")?
            && !doc.string_is(status, "completed")?
            && !doc.string_is(status, "incomplete")?
        {
            return Err(Error::Truncated);
        }
        self.start(owner, Some((doc, root)))?;
        if self.streamed_compact.is_some() {
            return Ok(());
        }
        if self.compaction_trigger == Some(true) {
            // The native compact is buffered, so it has no upstream lifecycle events.
            self.emitter.emit(
                owner,
                Kind::Opaque,
                Scope::default(),
                |e| e.bytes(br#","name":"responses.response","format":"json","value":{"status":"in_progress"}"#),
                |e| e.bytes(br#","source":{"protocol":"responses","event":"response.in_progress"}"#),
            )?;
        }
        let output = doc.required(root, "output")?;
        if !matches!(doc.node(output)?.value, Value::Array) {
            return Err(Error::Schema);
        }
        self.complete_audio(owner, doc, root)?;
        if self.operation == Operation::Compact {
            for item in doc.children(output)? {
                self.publish_compact(owner, doc, item)?;
            }
        } else {
            self.complete_output(owner, doc, root, output)?;
        }
        Ok(())
    }

    /// Publishes what failed response `root` may tell the client, then fails the stream.
    pub(super) fn fail(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        self.publish_failed(owner, doc, root)?;
        let reported = reported_error(doc, root)?;
        let (status, scope) = if self.interrupted {
            (499, "request")
        } else {
            (502, "upstream")
        };
        self.failure(owner, status, scope, Some(&reported))?;
        Err(Error::Schema)
    }

    /// Publishes what failed response `root` may tell the client: its identity, usage and
    /// partial output, reconciled with what was streamed as a completion's is. Every other
    /// member, its error and any nonstandard diagnostic included, stays upstream; egress writes
    /// a sanitized error (crates/AGENTS.md, Security).
    pub(super) fn publish_failed(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if !matches!(doc.node(root)?.value, Value::Object) {
            return Err(Error::Schema);
        }
        if self.summary.is_some() {
            return self.update_usage(owner, doc, root).map(drop);
        }
        self.lifecycle(owner, doc, root)?;
        self.tool_usage(owner, doc, root)?;
        if self.operation != Operation::Compact
            && let Some(output) = doc.member(root, "output")?
        {
            self.reconcile_output(owner, doc, output)?;
        }
        self.emitter.emit(
            owner,
            Kind::Opaque,
            Scope::default(),
            |e| {
                e.bytes(b",\"name\":\"responses.response\",\"format\":\"json\",\"value\":{")?;
                let mut first = true;
                for name in ["id", "object", "created_at", "model"] {
                    if let Some(node) = doc.member(root, name)? {
                        if !first {
                            e.bytes(b",")?;
                        }
                        first = false;
                        e.string(name)?;
                        e.bytes(b":")?;
                        doc.write(node, e)?;
                    }
                }
                e.bytes(b"}")
            },
            |_| Ok(()),
        )?;
        Ok(())
    }

    /// Ends the stream with the upstream's own `error` event as the canonical upstream failure.
    /// The fallback is separate from the upstream detail the client may see.
    pub(super) fn upstream_error(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        let reported = reported_error(doc, root)?;
        self.emitter.emit(
            owner,
            Kind::Error,
            Scope::default(),
            |e| {
                e.bytes(b",\"code\":\"server_error\",\"status\":502,\"message\":\"Response failed\",")?;
                e.bytes(b"\"scope\":\"upstream\",\"type\":\"server_error\"")?;
                reported.write(e)
            },
            |_| Ok(()),
        )?;
        self.terminal = true;
        self.errored = true;
        Ok(())
    }

    fn complete_audio(&mut self, owner: &mut Writer, doc: &Document, root: usize) -> Result<()> {
        if let Some(native) = doc.member(root, "audio")? {
            if self.audio.is_none() {
                let id = media::local_id(b'm', self.next_media)?;
                self.next_media = self.next_media.checked_add(1).ok_or(Error::Limit)?;
                self.audio = Some(super::super::audio::Ingress::start(
                    owner,
                    &mut self.emitter,
                    id,
                    Some((doc, native)),
                )?);
            }
            self.audio
                .as_mut()
                .ok_or(Error::Schema)?
                .snapshot(owner, &mut self.emitter, doc, native)?;
        }
        if let Some(audio) = &mut self.audio {
            audio.finish(owner, &mut self.emitter)?;
        }
        Ok(())
    }

    /// Closes every output item against the snapshot and publishes the finish chunk.
    /// Reconciles every item of terminal `output` with what was published and closes it.
    fn reconcile_output(&mut self, owner: &mut Writer, doc: &Document, output: usize) -> Result<()> {
        for (index, item) in doc.children(output)?.enumerate() {
            let at = self.find_or_add(owner, doc, item, index as u64)?;
            self.snapshot_item(owner, at, doc, item, true)?;
        }
        Ok(())
    }

    fn complete_output(&mut self, owner: &mut Writer, doc: &Document, root: usize, output: usize) -> Result<()> {
        self.reconcile_output(owner, doc, output)?;
        if self.items.iter().any(|i| !i.closed) || self.items.len() != doc.children(output)?.count() {
            return Err(Error::Truncated);
        }
        // Broken arguments are a cut call only in an answer that did not finish.
        if !self.interrupted
            && self.items.iter().any(|item| item.invalid_arguments)
            && !is(doc, root, "status", "incomplete")?
        {
            return Err(Error::Truncated);
        }
        let base = self.base.as_ref().ok_or(Error::Schema)?;
        let reason = finish_reason(doc, root, &self.items)?;
        self.emitter.emit(
            owner,
            Kind::Chunk,
            Scope {
                choice_index: Some(0),
                ..Scope::default()
            },
            |e| {
                chunk_base(base, e)?;
                e.bytes(b",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":")?;
                e.string(reason)?;
                e.bytes(b"}]")
            },
            |e| {
                e.bytes(b",\"native_finish_reason\":")?;
                if let Some(n) = doc.member(root, "incomplete_details")? {
                    doc.write(n, e)
                } else if let Some(n) = doc.member(root, "status")? {
                    doc.write(n, e)
                } else {
                    e.string("completed")
                }
            },
        )?;
        Ok(())
    }
}

fn reported_error(doc: &Document, root: usize) -> Result<ReportedError> {
    let node = match doc.member(root, "error")? {
        Some(error) if matches!(doc.node(error)?.value, Value::Object) => error,
        _ => root,
    };
    ReportedError::from_document(doc, node, None, false)
}
