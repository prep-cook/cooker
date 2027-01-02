use ck_provider::codec::chat::reduction::Reduction;
use ck_provider::codec::{
    self, BodyMode, Error, Operation, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    event::{Identity, Kind},
    identity::ResponseId,
    internal,
    table::Table,
};
use ck_stream::{Lease, ScratchLease, Writer};

pub struct Diagnostic {
    pub identity: Identity,
    pub kind: Kind,
    pub destination: &'static str,
    pub reason: &'static str,
}

pub struct Egress {
    owner: u64,
    mode: BodyMode,
    identity: Identity,
    /// The canonical stream this egress reads; it checks each record's identity and `seq`.
    binding: internal::Binding,
    terminal: bool,
    failed: bool,
    reduction: Reduction,
    id: ResponseId,
    /// A streamed record has shown the client the response id.
    shown: bool,
    /// Streamed choice indexes and whether each delivered its finish.
    finishes: Table<(u64, bool)>,
    /// Choice and tool indexes of every started tool call without its end.
    open_tools: Table<(u64, u64)>,
    /// Streamed choice indexes whose first delta, the only one with a `role`, was delivered.
    roles: Table<u64>,
    include_usage: bool,
    translated: bool,
    /// The force-mapped alias the client sees in place of the upstream model ([`Self::show_model`]).
    alias: Option<String>,
    diagnostic: fn(Diagnostic),
}
impl Egress {
    /// Shows `model`, a force-mapped alias, in every model member the client body has
    /// ([`crate::alias`]).
    pub fn show_model(&mut self, model: &str) {
        self.alias = Some(model.to_owned());
    }
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        include_usage: bool,
        diagnostic: fn(Diagnostic),
    ) -> Result<Self> {
        if operation != Operation::Generate {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            owner: owner.id(),
            mode,
            identity,
            binding: internal::Binding::new(owner, Some(identity)),
            terminal: false,
            failed: false,
            reduction: Reduction::new(owner)?.for_client(identity.request_id, mode == BodyMode::Streaming),
            id: ResponseId::new("chatcmpl-", owner.id())?,
            shown: false,
            finishes: Table::new(owner)?,
            open_tools: Table::new(owner)?,
            roles: Table::new(owner)?,
            include_usage,
            translated: false,
            alias: None,
            diagnostic,
        })
    }
    fn accept(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        mut output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if owner.id() != self.owner {
            return Err(Error::Position);
        }
        if self.terminal || self.failed {
            return Err(Error::Closed);
        }
        let (kind, doc) = self.binding.decode(owner, input)?;
        internal::refuse_uri_media(kind, &doc)?;
        let root = doc.root();
        let x = doc.required(root, "x_ck")?;
        if self.reduction.document.is_none() && !matches!(kind, Kind::ResponseStart | Kind::Error | Kind::Cancelled) {
            return Err(Error::Schema);
        }
        if self.mode == BodyMode::Buffered && kind == Kind::ResponseStart {
            self.translated = doc.member(x, "source")?.is_some() && chat_source(&doc, x)?.is_none();
        }
        if matches!(kind, Kind::ToolStart | Kind::ToolEnd) {
            track_tool(&mut self.open_tools, kind, &doc, x)?;
        }
        match kind {
            // A tool's or a job's usage is accounting, not this response's own.
            Kind::Usage if doc.member(root, "scope")?.is_some() => {}
            Kind::ResponseStart
            | Kind::Chunk
            | Kind::ToolStart
            | Kind::Usage
            | Kind::MediaStart
            | Kind::Data
            | Kind::MediaTranscript
            | Kind::MediaEnd
            | Kind::BlockEnd
            | Kind::Grounding
            | Kind::Annotation => self.deliver_projection(owner, kind, doc, x, &mut output)?,
            Kind::Opaque => self.deliver_opaque(owner, doc, x, &mut output)?,
            Kind::Done => self.deliver_done(owner, &doc, x, &mut output)?,
            Kind::Error | Kind::Cancelled => self.deliver_error(owner, kind, &doc, &mut output)?,
            Kind::ItemStart | Kind::ItemEnd | Kind::BlockStart | Kind::ToolEnd | Kind::Heartbeat => (),
            Kind::RequestStart | Kind::RequestField | Kind::RequestEnd | Kind::CountTokens | Kind::Compact => {
                return Err(Error::Unsupported);
            }
            _ => (self.diagnostic)(Diagnostic {
                identity: self.identity,
                kind,
                destination: "chat",
                reason: "no native carrier",
            }),
        }
        Ok(())
    }
    /// Delivers an event that projects onto a native chunk: streamed when deliverable, folded
    /// into the aggregate when buffered.
    fn deliver_projection(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        mut doc: Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        self.response_id(owner, kind, &mut doc)?;
        let deliverable = if kind == Kind::Chunk {
            if self.mode == BodyMode::Streaming {
                self.reduction.refresh_metadata(owner, &doc)?;
            }
            chunk_deliverable(&doc)?
        } else if kind == Kind::Usage {
            let usage = doc.required(root, "usage")?;
            // The opt-in controls only the aggregate chunk, not provider-native choice usage.
            (self.include_usage || doc.member(x, "choice_index")?.is_some())
                && matches!(doc.node(doc.required(usage, "final")?)?.value, Value::Bool(true))
        } else {
            true
        };
        let (projection, lost) = self.reduction.project(owner, kind, doc)?;
        if lost {
            (self.diagnostic)(Diagnostic {
                identity: self.identity,
                kind,
                destination: "chat",
                reason: "source field has no surviving native parent",
            });
        }
        if let Some(mut projection) = projection {
            if self.mode == BodyMode::Buffered {
                self.reduction.fold(owner, projection)?;
                return Ok(());
            }
            track_finishes(&mut self.finishes, &projection)?;
            if deliverable {
                assign_roles(&mut self.roles, &mut projection)?;
                output(encode::scratch(owner, |e| {
                    if kind == Kind::Chunk {
                        source_fields(&projection, x, e)?;
                    }
                    e.bytes(b"data: ")?;
                    crate::alias::write(&projection, projection.root(), self.alias.as_deref(), e)?;
                    e.bytes(b"\n\n")
                })?)?;
                self.shown = true;
            }
        }
        Ok(())
    }

    /// Gives the start and each chunk the id the client sees under [`ResponseId`]'s rule. A chunk
    /// whose id the rule rejects, or that has none, carries the selected id, issued or adopted.
    fn response_id(&mut self, owner: &mut Writer, kind: Kind, doc: &mut Document) -> Result<()> {
        let root = doc.root();
        match kind {
            Kind::ResponseStart => {
                if self.id.start(doc, root)?.is_none() {
                    doc.set_id(root, "id", self.id.issued().ok_or(Error::Schema)?)?;
                }
                return Ok(());
            }
            Kind::Chunk => {}
            _ => return Ok(()),
        }
        let current = self.reduction.document.as_ref().ok_or(Error::Schema)?;
        let selected = current.required(current.root(), "id")?;
        if let Some(id) = doc.member(root, "id")?
            && (ck_provider::codec::chat::response::equal(current, selected, doc, id)?
                || self.id.adopts(doc, id, self.shown)?)
        {
            return Ok(());
        }
        if let Some(issued) = self.id.issued() {
            return doc.set_id(root, "id", issued).map(drop);
        }
        let copy = ck_provider::codec::chat::response::mapped_document(owner, |e| {
            e.bytes(b"{\"id\":")?;
            current.write(selected, e)?;
            e.bytes(b"}")
        })?;
        let copy = doc.absorb(copy)?;
        let target = doc.set(root, "id", Value::Null)?;
        doc.transplant(target, doc.required(copy, "id")?)
    }

    /// Delivers a media attributes record as a native field, or another opaque record as its
    /// own SSE event when streaming.
    fn deliver_opaque(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        if doc.member(x, "media_id")?.is_some()
            && let Some(name) = doc.member(root, "name")?
            && doc.string_is(name, "chat.media.attributes")?
        {
            if let (Some(mut projection), _) = self.reduction.project(owner, Kind::Opaque, doc)? {
                if self.mode == BodyMode::Buffered {
                    self.reduction.fold(owner, projection)?;
                } else {
                    assign_roles(&mut self.roles, &mut projection)?;
                    output(encode::scratch(owner, |e| {
                        e.bytes(b"data: ")?;
                        crate::alias::write(&projection, projection.root(), self.alias.as_deref(), e)?;
                        e.bytes(b"\n\n")
                    })?)?;
                }
            }
        } else if self.mode == BodyMode::Streaming && chat_source(&doc, x)?.is_some() {
            output(encode::scratch(owner, |e| {
                source_fields(&doc, x, e)?;
                e.bytes(b"data: ")?;
                let value = doc.required(root, "value")?;
                if doc.string_is(doc.required(root, "format")?, "text")? {
                    let mut chars = doc.chars(value)?;
                    while let Some(c) = chars.next_scalar()? {
                        if c == '\n' {
                            e.bytes(b"\ndata: ")?;
                        } else {
                            e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
                        }
                    }
                } else {
                    crate::alias::write(&doc, value, self.alias.as_deref(), e)?;
                }
                e.bytes(b"\n\n")
            })?)?;
        } else {
            (self.diagnostic)(Diagnostic {
                identity: self.identity,
                kind: Kind::Opaque,
                destination: if self.mode == BodyMode::Streaming {
                    "chat"
                } else {
                    "chat.buffered"
                },
                reason: "no native event carrier",
            });
        }
        Ok(())
    }

    /// Ends the stream, or writes the aggregate once every buffered choice has finished.
    fn deliver_done(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        x: usize,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.reduction.has_open_media() {
            return Err(Error::Truncated);
        }
        if self.finishes.iter().any(|(_, finished)| !finished) || !self.open_tools.is_empty() {
            return Err(Error::Truncated);
        }
        self.terminal = true;
        if self.mode == BodyMode::Streaming {
            output(encode::scratch(owner, |e| {
                source_fields(doc, x, e)?;
                e.bytes(b"data: [DONE]\n\n")
            })?)?;
        } else {
            if doc.member(x, "source")?.is_some() {
                (self.diagnostic)(Diagnostic {
                    identity: self.identity,
                    kind: Kind::Done,
                    destination: "chat.buffered",
                    reason: "no native event carrier",
                });
            }
            self.reduction.complete(owner)?;
            let aggregate = self.reduction.document.as_mut().ok_or(Error::Schema)?;
            let choices = aggregate.required(aggregate.root(), "choices")?;
            let mut choice = aggregate.node(choices)?.first;
            while let Some(c) = choice {
                choice = aggregate.node(c)?.next;
                if matches!(
                    aggregate.node(aggregate.required(c, "finish_reason")?)?.value,
                    Value::Null
                ) {
                    return Err(Error::Truncated);
                }
                let message = aggregate.required(c, "message")?;
                if aggregate.member(message, "role")?.is_none() {
                    aggregate.set(message, "role", Value::Text("assistant"))?;
                }
                if self.translated {
                    complete_translated_message(aggregate, message)?;
                }
                if let Some(calls) = aggregate.member(message, "tool_calls")? {
                    let mut call = aggregate.node(calls)?.first;
                    while let Some(t) = call {
                        call = aggregate.node(t)?.next;
                        aggregate.remove(t, "index")?;
                    }
                }
            }
            output(encode::scratch(owner, |e| {
                crate::alias::write(aggregate, aggregate.root(), self.alias.as_deref(), e)
            })?)?;
        }
        Ok(())
    }

    fn deliver_error(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        doc: &Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = doc.root();
        self.terminal = true;
        output(encode::scratch(owner, |e| {
            if self.mode == BodyMode::Streaming {
                e.bytes(b"data: ")?;
            }
            let status = crate::boundary::error_status(kind, doc)?;
            let detail = crate::boundary::ClientError::new(doc)?;
            e.bytes(b"{\"error\":{\"message\":")?;
            if kind == Kind::Cancelled {
                e.string("Request cancelled")?;
            } else if detail.present() {
                detail.write("message", e, "Response failed")?;
            } else if let Some(message) = doc.member(root, "message")? {
                doc.write(message, e)?;
            } else {
                e.string("Response failed")?;
            }
            e.bytes(b",\"type\":")?;
            // Only canonical OpenAI types can override the HTTP classification.
            let mut category = error_type(status);
            if let Some(native) = doc.member(root, "type")? {
                for known in [
                    "server_error",
                    "authentication_error",
                    "permission_error",
                    "rate_limit_error",
                    "invalid_request_error",
                ] {
                    if doc.string_is(native, known)? {
                        category = known;
                        break;
                    }
                }
            }
            if detail.present() {
                category = error_type(detail.status(status)?);
            }
            detail.write("type", e, category)?;
            e.bytes(b",\"param\":")?;
            detail.param(e)?;
            e.bytes(b",\"code\":")?;
            if kind == Kind::Cancelled {
                e.string("stream.cancelled")?;
            } else if let Some(code) = if detail.present() {
                detail.field("code")?
            } else {
                doc.member(root, "code")?
            } {
                doc.write(code, e)?;
            } else {
                e.bytes(b"null")?;
            }
            e.bytes(b"}}")?;
            if self.mode == BodyMode::Streaming {
                e.bytes(b"\n\n")?;
            }
            Ok(())
        })?)?;
        Ok(())
    }
}
impl codec::ResponseEgress for Egress {
    fn advance(
        &mut self,
        owner: &mut Writer,
        input: Lease,
        output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let result = self.accept(owner, input, output);
        if result.is_err() {
            self.failed = true;
        }
        result
    }
    fn finish(&mut self) -> Result<()> {
        if self.terminal && !self.failed {
            Ok(())
        } else {
            Err(Error::Truncated)
        }
    }
}

fn raw_string(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut chars = doc.chars(node)?;
    while let Some(c) = chars.next_scalar()? {
        e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
    }
    Ok(())
}
/// A translated message has null content if no text arrived.
fn complete_translated_message(doc: &mut Document, message: usize) -> Result<()> {
    for field in ["content", "reasoning_content"] {
        let empty = match doc.member(message, field)? {
            None => true,
            Some(node) => match doc.node(node)?.value {
                Value::Null => true,
                Value::String(_) | Value::Text(_) | Value::Fragments => doc.string_is(node, "")?,
                _ => false,
            },
        };
        if empty && field == "content" {
            doc.set(message, field, Value::Null)?;
        } else if empty {
            doc.remove(message, field)?;
        }
    }
    Ok(())
}

/// The source of a record that came from a Chat upstream. Native events and SSE fields of
/// another protocol have no place in a Chat stream.
fn chat_source(doc: &Document, x: usize) -> Result<Option<usize>> {
    match doc.member(x, "source")? {
        Some(source) if doc.string_is(doc.required(source, "protocol")?, "chat")? => Ok(Some(source)),
        _ => Ok(None),
    }
}
fn source_fields(doc: &Document, x: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    if let Some(source) = chat_source(doc, x)?
        && let Some(fields) = doc.member(source, "sse")?
    {
        for field in doc.children(fields)? {
            let comment = matches!(doc.node(doc.required(field, "comment")?)?.value, Value::Bool(true));
            if !comment {
                raw_string(doc, doc.required(field, "name")?, e)?;
            }
            e.bytes(b": ")?;
            raw_string(doc, doc.required(field, "value")?, e)?;
            e.bytes(b"\n")?;
        }
    }
    Ok(())
}
fn chunk_deliverable(doc: &Document) -> Result<bool> {
    let choices = doc.required(doc.root(), "choices")?;
    if doc.node(choices)?.first.is_some() {
        return Ok(true);
    }
    for field in doc.children(doc.root())? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        let mut known = false;
        for key in [
            "x_ck",
            "id",
            "model",
            "created",
            "object",
            "system_fingerprint",
            "service_tier",
            "choices",
        ] {
            known |= doc.name_is(name, key)?;
        }
        if !known {
            return Ok(true);
        }
    }
    let x = doc.required(doc.root(), "x_ck")?;
    if doc.member(x, "original")?.is_some() {
        return Ok(true);
    }
    if let Some(source) = doc.member(x, "source")?
        && let Some(fields) = doc.member(source, "sse")?
    {
        return Ok(doc.node(fields)?.first.is_some());
    }
    Ok(false)
}

/// Opens a tool call on its start and closes it on its end; a duplicate start or an end
/// without a start is a lifecycle violation.
fn track_tool(open: &mut Table<(u64, u64)>, kind: Kind, doc: &Document, x: usize) -> Result<()> {
    let key = (
        doc.unsigned(doc.required(x, "choice_index")?)?,
        doc.unsigned(doc.required(x, "tool_index")?)?,
    );
    let position = open.iter().position(|tool| *tool == key);
    match (kind, position) {
        (Kind::ToolStart, None) => {
            open.push(key)?;
        }
        (Kind::ToolEnd, Some(position)) => {
            open.swap_remove(position);
        }
        _ => return Err(Error::Schema),
    }
    Ok(())
}

/// Records each choice of a streamed projection and whether it carries a finish, so that Done
/// requires every streamed choice to have finished, as the buffered aggregate does.
fn track_finishes(finishes: &mut Table<(u64, bool)>, projection: &Document) -> Result<()> {
    let Some(choices) = projection.member(projection.root(), "choices")? else {
        return Ok(());
    };
    for choice in projection.children(choices)? {
        let index = projection.unsigned(projection.required(choice, "index")?)?;
        let finished = match projection.member(choice, "finish_reason")? {
            Some(finish) => !matches!(projection.node(finish)?.value, Value::Null),
            None => false,
        };
        match finishes.iter_mut().find(|(seen, _)| *seen == index) {
            Some((_, done)) => *done |= finished,
            None => {
                finishes.push((index, finished))?;
            }
        }
    }
    Ok(())
}

/// Gives each choice's first delivered delta the assistant `role`, replacing a null one, and
/// removes it from later ones: the SDK accumulators concatenate a repeated role.
fn assign_roles(roles: &mut Table<u64>, projection: &mut Document) -> Result<()> {
    let Some(choices) = projection.member(projection.root(), "choices")? else {
        return Ok(());
    };
    let mut choice = projection.node(choices)?.first;
    while let Some(c) = choice {
        choice = projection.node(c)?.next;
        let Some(delta) = projection.member(c, "delta")? else {
            continue;
        };
        let index = projection.unsigned(projection.required(c, "index")?)?;
        if roles.contains(&index) {
            projection.remove(delta, "role")?;
        } else {
            roles.push(index)?;
            projection.set(delta, "role", Value::Text("assistant"))?;
        }
    }
    Ok(())
}

pub fn error_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        408 | 500.. => "server_error",
        _ => "invalid_request_error",
    }
}
