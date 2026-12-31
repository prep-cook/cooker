use ck_stream::Writer;

use super::super::request::present;
use super::usage::{publish_tool, tool_report};
use super::{
    CODEX_ITEM, Deferred, IMAGE_CALL, ITEM, Image, Sse, State, TOP, Wire, filled, has_result, nonempty, pointer_prefix,
};
use crate::{
    boundary,
    codec::{
        Error, Result,
        chat::response::sse_provenance,
        document::{Document, Value},
        encode,
        event::{Kind, Scope},
        source::Source,
        sse,
        table::Table,
    },
};

impl State {
    fn start(
        &mut self,
        owner: &mut Writer,
        created: Option<(&Document, usize)>,
        extras: Option<&Document>,
    ) -> Result<()> {
        if self.started {
            return Ok(());
        }
        self.started = true;
        let protocol = self.wire.protocol();
        let now = crate::codec::unix_now();
        self.emitter.emit(
            owner,
            Kind::ResponseStart,
            Scope::default(),
            |e| {
                e.bytes(b",\"id\":\"images\",\"model\":\"\",\"created\":")?;
                match created {
                    Some((doc, node)) => {
                        doc.unsigned(node)?;
                        doc.write(node, e)
                    }
                    None => e.unsigned(now),
                }
            },
            |e| {
                e.bytes(b",\"synthetic\":[\"id\",\"model\"")?;
                if created.is_none() {
                    e.bytes(b",\"created\"")?;
                }
                e.bytes(b"]")?;
                if let Some(doc) = extras {
                    boundary::original(doc, protocol, &[(doc.root(), "", TOP)], e)?;
                }
                Ok(())
            },
        )?;
        Ok(())
    }

    pub(super) fn event(&mut self, owner: &mut Writer, source: &Source, event: &sse::Event) -> Result<()> {
        if self.terminal {
            return Err(Error::Closed);
        }
        if !event.has_data(source)? {
            return Ok(());
        }
        let known = match event.name(source)? {
            Some(name) => self.known_name(source, name)?,
            None => false,
        };
        let lease = encode::scratch(owner, |e| event.write_data(source, |b| e.bytes(b)))?;
        let mut data = Source::new(owner)?;
        data.push_scratch(lease)?;
        let length = data.len();
        let doc = match Document::parse(owner, data, length) {
            Ok(doc) => doc,
            // Data of an event this codec does not read need not be JSON.
            Err(Error::Json | Error::Truncated) if !known => return self.opaque(owner, source, event, None),
            Err(error) => return Err(error),
        };
        let root = doc.root();
        let kind = if matches!(doc.node(root)?.value, Value::Object) {
            if present(&doc, root, "error")?.is_some() {
                return self.failed(owner, &doc);
            }
            match doc.member(root, "type")? {
                Some(kind) => Some(kind),
                None if known => return Err(Error::Schema),
                None => None,
            }
        } else {
            None
        };
        let Some(kind) = kind else {
            return self.opaque(owner, source, event, Some(&doc));
        };
        boundary::string(&doc, kind)?;
        let is = |name: &str| doc.string_is(kind, name);
        let sse = Some((source, event));
        match self.wire {
            Wire::OpenAi => {
                let partial = is("image_generation.partial_image")? || is("image_edit.partial_image")?;
                if partial || is("image_generation.completed")? || is("image_edit.completed")? {
                    self.openai_event(owner, &doc, partial, sse)
                } else if is("error")? {
                    Err(Error::Schema)
                } else {
                    self.opaque(owner, source, event, Some(&doc))
                }
            }
            Wire::Codex => self.codex_event(owner, doc, sse),
            Wire::Xai => Err(Error::Unsupported),
        }
    }

    /// Whether the SSE event name is one the stream's dialect defines: its data must then be a
    /// complete JSON event.
    fn known_name(&self, source: &Source, name: crate::codec::source::Span) -> Result<bool> {
        match self.wire {
            Wire::OpenAi => {
                for known in [
                    &b"image_generation.partial_image"[..],
                    b"image_generation.completed",
                    b"image_edit.partial_image",
                    b"image_edit.completed",
                    b"error",
                ] {
                    if source.equals(name, known)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => {
                let mut head = [0u8; 9];
                let mut len = 0;
                source.visit(name, |bytes| {
                    let take = bytes.len().min(head.len() - len);
                    head[len..len + take].copy_from_slice(&bytes[..take]);
                    len += take;
                    Ok(())
                })?;
                Ok(&head[..len] == b"response." || source.equals(name, b"error")?)
            }
        }
    }

    /// An event this codec has no mapping for: `{name?, format, value}` with its SSE fields.
    fn opaque(
        &mut self,
        owner: &mut Writer,
        source: &Source,
        event: &sse::Event,
        doc: Option<&Document>,
    ) -> Result<()> {
        self.start(owner, None, None)?;
        let protocol = self.wire.protocol();
        let name = event.name(source)?;
        self.emitter.emit(
            owner,
            Kind::Opaque,
            Scope::default(),
            |e| {
                if let Some(name) = name {
                    e.bytes(b",\"name\":")?;
                    e.quoted_json(|e| e.span(source, name))?;
                }
                match doc {
                    Some(doc) => {
                        e.bytes(b",\"format\":\"json\",\"value\":")?;
                        doc.write(doc.root(), e)
                    }
                    None => {
                        e.bytes(b",\"format\":\"text\",\"value\":")?;
                        e.quoted_json(|e| event.write_data(source, |b| e.bytes(b)))
                    }
                }
            },
            |e| sse_provenance(protocol, source, event, e),
        )?;
        Ok(())
    }

    fn openai_event(&mut self, owner: &mut Writer, doc: &Document, partial: bool, sse: Option<Sse<'_>>) -> Result<()> {
        let root = doc.root();
        let created = present(doc, root, "created_at")?.map(|node| (doc, node));
        self.start(owner, created, None)?;
        if let Some(usage) = present(doc, root, "usage")? {
            self.usage(owner, doc, usage)?;
        }
        self.image(
            owner,
            &Image {
                doc,
                item: root,
                top: root,
                b64: present(doc, root, "b64_json")?,
                url: present(doc, root, "url")?,
                partial,
                created,
                sse,
                provenance: None,
                original: None,
                known: ITEM,
            },
        )
    }

    /// A buffered Images response: `created`, `data[]`, one `usage` and shared image settings.
    pub(super) fn buffered(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        let root = doc.root();
        if !matches!(doc.node(root)?.value, Value::Object) {
            return Err(Error::Schema);
        }
        let failed = present(doc, root, "error")?.is_some();
        match self.job.as_ref().map(|job| job.phase) {
            Some(Deferred::Accepted) => return self.job(owner, doc, "queued"),
            Some(Deferred::Pending) => return self.job(owner, doc, "running"),
            Some(Deferred::Polled) if failed => {
                // What the job used before it failed was spent. The client still reads the report
                // where xAI wrote it, among the members `job` keeps.
                self.start(owner, None, None)?;
                if let Some(usage) = present(doc, root, "usage")? {
                    self.usage(owner, doc, usage)?;
                }
                return self.job(owner, doc, "failed");
            }
            _ if failed => return Err(Error::Schema),
            _ => {}
        }
        let data = doc.required(root, "data")?;
        if !matches!(doc.node(data)?.value, Value::Array) || doc.children(data)?.next().is_none() {
            return Err(Error::Schema);
        }
        let created = present(doc, root, "created")?.map(|node| (doc, node));
        self.start(owner, created, Some(doc))?;
        if let Some(usage) = present(doc, root, "usage")? {
            self.usage(owner, doc, usage)?;
        }
        for item in doc.children(data)? {
            if !matches!(doc.node(item)?.value, Value::Object) {
                return Err(Error::Schema);
            }
            let (b64, url) = (filled(doc, item, "b64_json")?, filled(doc, item, "url")?);
            // An item with neither is no image; a response left with none fails at completion.
            if b64.is_none() && url.is_none() {
                continue;
            }
            self.image(
                owner,
                &Image {
                    doc,
                    item,
                    top: root,
                    b64,
                    url,
                    partial: false,
                    created: None,
                    sse: None,
                    provenance: None,
                    original: None,
                    known: ITEM,
                },
            )?;
        }
        if self.images == 0 {
            return Err(Error::Schema);
        }
        Ok(())
    }

    /// A deferred job's answer as one `image.job` operation, as a video job is one `video.job`:
    /// `job_id` (the answer's `request_id`, else the polled job, marked `id_implied`), `status`
    /// (`queued` once created, `running` while a poll answers 202, `failed` for an `error` body)
    /// and a failed job's `error` object. Every other member stays in `X.original`.
    fn job(&mut self, owner: &mut Writer, doc: &Document, status: &str) -> Result<()> {
        let root = doc.root();
        let job = self.job.as_mut().ok_or(Error::Schema)?;
        let wire = present(doc, root, "request_id")?;
        if let Some(node) = wire {
            nonempty(doc, node)?;
        }
        let error = if status == "failed" {
            let node = doc.required(root, "error")?;
            if !matches!(doc.node(node)?.value, Value::Object) {
                return Err(Error::Schema);
            }
            Some(node)
        } else {
            None
        };
        let id = match (wire, &job.id) {
            (Some(node), _) => {
                let mut id = String::new();
                let mut chars = doc.chars(node)?;
                while let Some(c) = chars.next_scalar()? {
                    id.push(c);
                }
                id
            }
            // The create's answer must name its job.
            (None, None) => return Err(Error::Schema),
            (None, Some(id)) => id.clone(),
        };
        if job.phase == Deferred::Accepted {
            job.ledger.accepted(&id);
        }
        let known: &[&str] = if error.is_some() {
            &["request_id", "error"]
        } else {
            &["request_id"]
        };
        self.start(owner, None, None)?;
        let protocol = self.wire.protocol();
        self.emitter.emit(
            owner,
            Kind::Operation,
            Scope::default(),
            |e| {
                e.bytes(b",\"kind\":\"image.job\",\"value\":{\"job_id\":")?;
                e.string(&id)?;
                e.bytes(b",\"status\":")?;
                e.string(status)?;
                if let Some(error) = error {
                    e.bytes(b",\"error\":")?;
                    doc.write(error, e)?;
                }
                e.bytes(b"}")
            },
            |e| {
                if wire.is_none() {
                    e.bytes(b",\"id_implied\":true")?;
                }
                boundary::original(doc, protocol, &[(root, "", known)], e)
            },
        )?;
        Ok(())
    }

    fn codex_event(&mut self, owner: &mut Writer, doc: Document, sse: Option<Sse<'_>>) -> Result<()> {
        let root = doc.root();
        let kind = doc.required(root, "type")?;
        let is = |name: &str| doc.string_is(kind, name);
        if is("response.created")? {
            let response = present(&doc, root, "response")?;
            let created = response.map(|r| present(&doc, r, "created_at")).transpose()?.flatten();
            self.start(owner, created.map(|node| (&doc, node)), None)
        } else if is("response.image_generation_call.partial_image")? {
            self.start(owner, None, None)?;
            self.image(
                owner,
                &Image {
                    doc: &doc,
                    item: root,
                    top: root,
                    b64: present(&doc, root, "partial_image_b64")?,
                    url: None,
                    partial: true,
                    created: None,
                    sse,
                    provenance: None,
                    original: None,
                    known: CODEX_ITEM,
                },
            )
        } else if is("response.output_item.done")? {
            let item = doc.required(root, "item")?;
            if boundary::is(&doc, item, "type", IMAGE_CALL)? && has_result(&doc, item)? {
                let provenance = encode::scratch(owner, |e| {
                    if let Some((source, event)) = sse {
                        sse_provenance(self.wire.protocol(), source, event, e)?;
                    }
                    Ok(())
                })?;
                self.calls.push((doc, provenance))?;
            }
            Ok(())
        } else if is("response.completed")? {
            self.codex_completed(owner, &doc, sse)
        } else if is("response.failed")? || is("response.incomplete")? || is("error")? {
            self.failed(owner, &doc)
        } else if doc.string_is(kind, "response.in_progress")?
            || doc.string_is(kind, "response.queued")?
            || doc.string_is(kind, "response.output_item.added")?
            || doc.string_is(kind, "response.image_generation_call.in_progress")?
            || doc.string_is(kind, "response.image_generation_call.generating")?
            || doc.string_is(kind, "response.image_generation_call.completed")?
        {
            Ok(())
        } else if let Some((source, event)) = sse {
            self.opaque(owner, source, event, Some(&doc))
        } else {
            Err(Error::Schema)
        }
    }

    /// The failure an event reports. The tokens a Codex response used until then were spent, so
    /// its usage is published first.
    fn failed(&mut self, owner: &mut Writer, doc: &Document) -> Result<()> {
        if self.wire == Wire::Codex {
            let root = doc.root();
            let response = present(doc, root, "response")?.unwrap_or(root);
            self.start(owner, None, None)?;
            self.codex_usage(owner, doc, response)?;
        }
        Err(Error::Schema)
    }

    /// The usage a Codex response reports: the model's, and the image tool's apart from it.
    fn codex_usage(&mut self, owner: &mut Writer, doc: &Document, response: usize) -> Result<()> {
        if let Some(usage) = present(doc, response, "usage")? {
            self.usage(owner, doc, usage)?;
        }
        if let Some(report) = tool_report(doc, response)? {
            let protocol = self.wire.protocol();
            publish_tool(
                &mut self.emitter,
                protocol,
                owner,
                doc,
                response,
                report,
                self.tool_model.as_deref(),
            )?;
        }
        Ok(())
    }

    fn codex_completed(&mut self, owner: &mut Writer, doc: &Document, sse: Option<Sse<'_>>) -> Result<()> {
        let root = doc.root();
        let response = doc.required(root, "response")?;
        let created = present(doc, response, "created_at")?.map(|node| (doc, node));
        self.start(owner, created, None)?;
        self.codex_usage(owner, doc, response)?;
        let calls = std::mem::replace(&mut self.calls, Table::new(owner)?);
        if !calls.is_empty() {
            for (call, provenance) in calls.iter() {
                let item = call.required(call.root(), "item")?;
                self.image(
                    owner,
                    &Image {
                        doc: call,
                        item,
                        top: item,
                        b64: present(call, item, "result")?,
                        url: None,
                        partial: false,
                        created,
                        sse: None,
                        provenance: Some(provenance),
                        original: Some(&[(call.root(), "", &["type", "item"]), (item, "/item", CODEX_ITEM)]),
                        known: CODEX_ITEM,
                    },
                )?;
            }
        } else if let Some(output) = present(doc, response, "output")? {
            let mut sse = sse;
            for (index, item) in doc.children(output)?.enumerate() {
                if boundary::is(doc, item, "type", IMAGE_CALL)? && has_result(doc, item)? {
                    let mut pointer = [0u8; 48];
                    let prefix = pointer_prefix(&mut pointer, "/response/output", index)?;
                    self.image(
                        owner,
                        &Image {
                            doc,
                            item,
                            top: item,
                            b64: present(doc, item, "result")?,
                            url: None,
                            partial: false,
                            created,
                            // One completion record supplies all these images; keep its fields once.
                            sse: sse.take(),
                            provenance: None,
                            original: Some(&[(item, prefix, CODEX_ITEM)]),
                            known: CODEX_ITEM,
                        },
                    )?;
                }
            }
        }
        if self.images == 0 {
            return Err(Error::Schema);
        }
        self.completed = true;
        Ok(())
    }
}
