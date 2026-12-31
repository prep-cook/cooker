use super::*;

impl State {
    pub(super) fn reports_error(&self, doc: &Document) -> Result<bool> {
        Ok(match doc.member(doc.root(), "error")? {
            Some(node) => !(self.copilot && matches!(doc.node(node)?.value, Value::Null)),
            None => false,
        })
    }

    pub(super) fn event(&mut self, owner: &mut Writer, source: &Source, event: &sse::Event) -> Result<()> {
        if self.terminal {
            return Err(Error::Closed);
        }
        let name = event.name(source)?;
        let error_event = name.is_some_and(|span| source.equals(span, b"error").unwrap_or(false));
        if !event.has_data(source)? {
            if error_event {
                return Err(Error::Schema);
            }
            if !event.fields().is_empty() {
                self.ensure_start(owner, None)?;
                self.emitter.emit(
                    owner,
                    Kind::Heartbeat,
                    Scope::default(),
                    |_| Ok(()),
                    |e| sse_provenance("chat", source, event, e),
                )?;
            }
            return Ok(());
        }
        let known = name.is_none() || name.is_some_and(|span| source.equals(span, b"message").unwrap_or(false));
        let lease = encode::scratch(owner, |e| event.write_data(source, |b| e.bytes(b)))?;
        let mut data = Source::new(owner)?;
        data.push_scratch(lease)?;
        if known && data.equals(data.whole(), b"[DONE]")? {
            return self.done(owner, Some((source, event)));
        }
        if !known && !error_event {
            self.ensure_start(owner, None)?;
            let length = data.len();
            match Document::parse(owner, data, length) {
                Ok(doc) => {
                    self.emitter.emit(
                        owner,
                        Kind::Opaque,
                        Scope::default(),
                        |e| {
                            e.bytes(b",\"format\":\"json\",\"value\":")?;
                            doc.write(doc.root(), e)
                        },
                        |e| sse_provenance("chat", source, event, e),
                    )?;
                }
                Err(Error::Json | Error::Truncated) => {
                    self.emitter.emit(
                        owner,
                        Kind::Opaque,
                        Scope::default(),
                        |e| {
                            e.bytes(b",\"format\":\"text\",\"value\":")?;
                            e.quoted_json(|e| event.write_data(source, |b| e.bytes(b)))
                        },
                        |e| sse_provenance("chat", source, event, e),
                    )?;
                }
                Err(error) => return Err(error),
            }
            return Ok(());
        }
        let length = data.len();
        // A reasoning alias needs a fragment list and its first piece before publication.
        let mut doc = Document::parse_with_spare(owner, data, length, 2)?;
        if error_event || self.reports_error(&doc)? {
            return self.upstream_error(owner, &doc);
        }
        self.document(owner, &mut doc, false, Some((source, event)))
    }

    pub(super) fn upstream_error(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        let node = doc.member(doc.root(), "error")?.unwrap_or(doc.root());
        let reported = crate::reported_error::ReportedError::from_document(doc, node, None, false)?;
        self.flush_audio(owner, true)?;
        self.emit_usage(owner, true)?;
        codec::upstream_failure_with(&mut self.emitter, owner, 502, "upstream", Some(&reported))?;
        self.terminal = true;
        Err(Error::Schema)
    }

    /// The chunk that keeps a record's root extensions and source framing once, however many
    /// choices and tool deltas the record splits into. A streamed record with neither, and no
    /// new response metadata, needs none.
    pub(super) fn metadata_chunk(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        wire: Option<(&Source, &sse::Event)>,
        changed: bool,
    ) -> Result<()> {
        const KNOWN: [&str; 8] = [
            "id",
            "model",
            "created",
            "object",
            "choices",
            "usage",
            "system_fingerprint",
            "service_tier",
        ];
        if let Some((source, event)) = wire
            && !changed
            && !extended(doc, &KNOWN)?
            && !sse_metadata(source, event)?
        {
            return Ok(());
        }
        self.emitter.emit(
            owner,
            Kind::Chunk,
            Scope::default(),
            |e| {
                base(self.base.as_ref().ok_or(Error::Schema)?, e)?;
                e.bytes(b",\"choices\":[]")
            },
            |e| {
                if let Some((source, event)) = wire {
                    sse_provenance("chat", source, event, e)?;
                }
                super::super::provenance::unknown(doc, doc.root(), &KNOWN, e)
            },
        )?;
        Ok(())
    }
}

/// Whether the record has a root member outside `known`.
fn extended(doc: &Document, known: &[&str]) -> Result<bool> {
    for member in doc.children(doc.root())? {
        let name = doc.node(member)?.name.ok_or(Error::Schema)?;
        let mut found = false;
        for key in known {
            found |= doc.name_is(name, key)?;
        }
        if !found {
            return Ok(true);
        }
    }
    Ok(false)
}
