//! Gemini response egress. Each open part keeps its own small document, so a streamed response
//! holds only its open parts; a buffered response also keeps the body it returns at `done`.

mod block;
mod candidate;
mod imagen;
mod media;
mod part;
mod render;
mod search;

use super::{Table, mapped, response::Framing};
use ck_provider::codec::{
    self, BodyMode, Error, Operation, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    event::{Identity, Kind, LocalId},
    internal,
    pieces::Pieces,
};
use ck_stream::{Lease, ScratchLease, Writer};
use render::{candidate, fields, identity_fields, merged};

#[derive(Clone, Copy, Debug)]
pub enum Diagnostic {
    /// The event has no Gemini carrier, or carries another protocol's native payload.
    UnsupportedEvent(Kind),
    SseMetadata,
}
pub struct Egress {
    owner: u64,
    operation: Operation,
    framing: Framing,
    /// `responseId`, `modelVersion` and `createTime` from the response start.
    identity: Option<Document>,
    /// The buffered response body; streamed output writes each record as it completes.
    body: Option<Document>,
    /// The latest value of each member of `body` that a later record replaces.
    latest: Pieces,
    /// Streamed response members (usage, prompt feedback, extras), written with the last record.
    top: Option<Document>,
    choices: Table<Choice>,
    /// Open parts only; a part leaves the table when its block ends.
    blocks: Table<block::Block>,
    /// Streamed parts queued behind a call outside any block until that call ends.
    parked: Table<part::Parked>,
    /// Open server calls, which have no client-executed Gemini function carrier, and open previews
    /// of an image, which the finished one replaces.
    left_out: Table<LocalId>,
    grounding: Option<Box<search::Grounding>>,
    segments: Option<search::Segments>,
    /// Counts streamed content as it arrives, so a failure writes held parts in that order.
    arrival: u64,
    terminal: bool,
    failed: bool,
    array_started: bool,
    /// SSE fields were written without data; the next record completes their event.
    open_event: bool,
    /// The canonical stream this egress reads; it checks each record's `seq`, and the identity
    /// given to [`Self::new`].
    binding: internal::Binding,
    /// The force-mapped alias the client sees in place of the upstream model ([`Self::show_model`]).
    alias: Option<String>,
    imagen: Option<Box<imagen::Body>>,
    diagnostic: fn(Diagnostic),
}
struct Choice {
    index: u64,
    index_reported: bool,
    /// The candidate object in the buffered body.
    node: Option<usize>,
    finished: bool,
    /// Streamed output holds the last completed part and the candidate members that follow it,
    /// so every record carries content and the last one also carries the finish.
    part: Option<Document>,
    /// When the held part's content arrived.
    arrival: u64,
    fields: Option<Document>,
}
impl Egress {
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        diagnostic: fn(Diagnostic),
    ) -> Result<Self> {
        let framing = if mode == BodyMode::Buffered {
            Framing::Json
        } else {
            Framing::Sse
        };
        Self::for_response(owner, identity, operation, framing, diagnostic)
    }

    pub fn for_response(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        framing: Framing,
        diagnostic: fn(Diagnostic),
    ) -> Result<Self> {
        let mut egress = Self::with_framing(owner, operation, framing, diagnostic)?;
        egress.binding = internal::Binding::new(owner, Some(identity));
        Ok(egress)
    }
    /// Shows `model`, a force-mapped alias, in every model member the client body has
    /// ([`crate::alias`]).
    pub fn show_model(&mut self, model: &str) {
        self.alias = Some(model.to_owned());
    }
    pub fn with_framing(
        owner: &mut Writer,
        operation: Operation,
        framing: Framing,
        diagnostic: fn(Diagnostic),
    ) -> Result<Self> {
        if operation == Operation::Compact || (operation == Operation::CountTokens && framing != Framing::Json) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            owner: owner.id(),
            operation,
            framing,
            identity: None,
            body: match framing {
                Framing::Json => Some(mapped(owner, |e| e.bytes(b"{\"candidates\":[]}"))?),
                Framing::Sse | Framing::JsonArray => None,
            },
            latest: Pieces::new(owner)?,
            top: None,
            choices: Table::new(owner)?,
            blocks: Table::new(owner)?,
            parked: Table::new(owner)?,
            left_out: Table::new(owner)?,
            grounding: None,
            segments: None,
            arrival: 0,
            terminal: false,
            failed: false,
            array_started: false,
            open_event: false,
            binding: internal::Binding::new(owner, None),
            alias: None,
            imagen: None,
            diagnostic,
        })
    }
    fn accept(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        event: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.identity.is_none() && !matches!(kind, Kind::ResponseStart | Kind::Error | Kind::Cancelled) {
            return Err(Error::Schema);
        }
        let root = event.root();
        let x = event.required(root, "x_ck")?;
        if self.segments.is_some() && self.search(owner, kind, &event, x)? {
            return Ok(());
        }
        let (id, end) = match event.member(x, "tool_call_id")? {
            Some(id) => (Some(id), Kind::ToolEnd),
            None => (event.member(x, "media_id")?, Kind::MediaEnd),
        };
        if let Some(id) = id {
            let id = local(&event, id)?;
            if (kind == Kind::ToolStart && super::is(&event, root, "kind", "server")?)
                || (kind == Kind::MediaStart && media::preview(&event)?)
            {
                self.left_out.push(id)?;
            }
            if let Some(at) = self.left_out.iter().position(|open| *open == id) {
                if kind == end {
                    self.left_out.swap_remove(at);
                }
                (self.diagnostic)(Diagnostic::UnsupportedEvent(kind));
                return Ok(());
            }
        }
        if kind == Kind::MediaStart && imagen::is_start(&event)? {
            if self.operation != Operation::Generate || self.imagen.is_some() || !self.choices.is_empty() {
                return Err(Error::Schema);
            }
            self.imagen = Some(Box::new(imagen::Body::new(owner)?));
            return Ok(());
        }
        if let Some(body) = &mut self.imagen {
            match kind {
                Kind::Data => return body.advance(owner, &event),
                Kind::MediaEnd => return body.finish(&event),
                Kind::Usage => return Ok(()), // Already present in the native entity.
                _ => (),
            }
        }
        match kind {
            Kind::ResponseStart => self.start(owner, &event)?,
            Kind::ItemStart | Kind::ItemEnd | Kind::Heartbeat => (),
            Kind::BlockStart => self.block_start(owner, event)?,
            Kind::Chunk => self.chunk(owner, event, output)?,
            Kind::ReasoningSignature => self.signature(owner, event, output)?,
            Kind::ToolStart => self.tool_start(owner, event, output)?,
            Kind::ToolEnd => self.tool_end(owner, &event, output)?,
            Kind::ToolResult | Kind::CodeExecution | Kind::MediaTranscript => self.part_value(kind, event)?,
            Kind::MediaStart => self.media_start(owner, event, output)?,
            Kind::Data => self.data(event)?,
            Kind::MediaEnd => self.media_end(owner, &event, output)?,
            Kind::BlockEnd => self.block_end(owner, &event, output)?,
            Kind::Grounding | Kind::UrlContext | Kind::Annotation => self.annotation(owner, kind, &event, output)?,
            // A tool's or a job's usage is accounting, not this response's own.
            Kind::Usage if event.member(root, "scope")?.is_some() => (),
            Kind::Usage => self.usage(owner, &event)?,
            Kind::CountTokens => self.count(owner, &event)?,
            Kind::Opaque => self.opaque(owner, &event, output)?,
            Kind::Done => self.done(owner, output)?,
            Kind::Error | Kind::Cancelled => self.error(owner, kind, &event, output)?,
            _ => (self.diagnostic)(Diagnostic::UnsupportedEvent(kind)),
        }
        Ok(())
    }
    /// Keeps the native identity of the response; synthesized values have no native field.
    fn start(&mut self, owner: &mut Writer, event: &Document) -> Result<()> {
        if self.identity.is_some() {
            return Err(Error::Schema);
        }
        let root = event.root();
        let x = event.required(root, "x_ck")?;
        let source = event.member(x, "source")?;
        self.segments = search::Segments::for_source(event, source)?;
        let timestamp = source.map(|s| event.member(s, "timestamp")).transpose()?.flatten();
        let mut fields = [None; 3];
        for (slot, (canonical, native)) in fields.iter_mut().zip([("id", "responseId"), ("model", "modelVersion")]) {
            if !synthetic(event, x, canonical)? {
                *slot = event.member(root, canonical)?.map(|node| (native, node));
            }
        }
        fields[2] = timestamp.map(|node| ("createTime", node));
        self.identity = Some(mapped(owner, |e| {
            e.bytes(b"{")?;
            let mut first = true;
            for &(name, node) in fields.iter().flatten() {
                if !first {
                    e.bytes(b",")?;
                }
                first = false;
                e.string(name)?;
                e.bytes(b":")?;
                event.write(node, e)?;
            }
            e.bytes(b"}")
        })?);
        Ok(())
    }
    /// Takes a native chunk's `id`, `model` and source timestamp into the identity when they
    /// differ from it, so an identity the upstream supplied after the response start reaches
    /// the client.
    fn refresh(&mut self, owner: &mut Writer, event: &Document, x: usize) -> Result<()> {
        let root = event.root();
        let identity = self.identity.as_ref().ok_or(Error::Schema)?;
        let source = event.member(x, "source")?;
        let mut supplied = [None; 3];
        for (slot, canonical) in supplied.iter_mut().zip(["id", "model", "timestamp"]) {
            *slot = match canonical {
                "timestamp" => source.map(|s| event.member(s, canonical)).transpose()?.flatten(),
                _ if synthetic(event, x, canonical)? => None,
                _ => event.member(root, canonical)?,
            };
        }
        let names = ["responseId", "modelVersion", "createTime"];
        let mut changed = false;
        for (name, node) in names.into_iter().zip(supplied) {
            if let Some(node) = node {
                changed |= match identity.member(identity.root(), name)? {
                    Some(current) => !super::same(identity, current, event, node)?,
                    None => true,
                };
            }
        }
        if !changed {
            return Ok(());
        }
        let refreshed = mapped(owner, |e| {
            e.bytes(b"{")?;
            let mut first = true;
            for (name, node) in names.into_iter().zip(supplied) {
                if let Some(node) = node {
                    e.bytes(if std::mem::replace(&mut first, false) {
                        b""
                    } else {
                        b","
                    })?;
                    e.string(name)?;
                    e.bytes(b":")?;
                    event.write(node, e)?;
                }
            }
            for node in identity.children(identity.root())? {
                let name = identity.node(node)?.name.ok_or(Error::Schema)?;
                if names.into_iter().zip(supplied).try_fold(false, |found, (key, n)| {
                    Ok::<_, Error>(found || (n.is_some() && identity.name_is(name, key)?))
                })? {
                    continue;
                }
                e.bytes(if std::mem::replace(&mut first, false) {
                    b""
                } else {
                    b","
                })?;
                identity.write_name(name, e)?;
                e.bytes(b":")?;
                identity.write(node, e)?;
            }
            e.bytes(b"}")
        })?;
        self.identity = Some(refreshed);
        Ok(())
    }
    /// Writes one streamed record: the members `write` adds, then the response identity, which
    /// Gemini repeats in every streamed response. `write` clears the flag once it writes a member.
    fn record(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
        write: impl Fn(&mut bool, &mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        let identity = self.identity.take().ok_or(Error::Schema)?;
        let alias = self.alias.take();
        let result = self.emit(owner, output, |e| {
            e.bytes(b"{")?;
            let mut first = true;
            write(&mut first, e)?;
            identity_fields(&identity, alias.as_deref(), &mut first, e)?;
            e.bytes(b"}")
        });
        self.alias = alias;
        self.identity = Some(identity);
        result
    }
    /// Writes `write`'s bytes as one output record in the client framing.
    fn emit(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
        write: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        let prefix: &[u8] = match (self.framing, self.array_started) {
            (Framing::Sse, _) => b"data: ",
            (Framing::JsonArray, false) => b"[",
            (Framing::JsonArray, true) => b",",
            (Framing::Json, _) => b"",
        };
        let suffix: &[u8] = if self.framing == Framing::Sse { b"\n\n" } else { b"" };
        output(encode::scratch(owner, |e| {
            e.bytes(prefix)?;
            write(e)?;
            e.bytes(suffix)
        })?)?;
        self.array_started = true;
        self.open_event = false;
        Ok(())
    }
    fn choice(&mut self, index: u64, index_reported: bool) -> Result<usize> {
        if let Some(slot) = self.choices.iter().position(|c| c.index == index) {
            let choice = &mut self.choices[slot];
            if index_reported && !choice.index_reported {
                if let (Some(body), Some(node)) = (&mut self.body, choice.node) {
                    body.set(node, "index", Value::Unsigned(index))?;
                }
                choice.index_reported = true;
            }
            return Ok(slot);
        }
        let node = match &mut self.body {
            Some(body) => {
                let node = body.add(None, Value::Object)?;
                body.append(body.required(body.root(), "candidates")?, node)?;
                if index_reported {
                    body.set(node, "index", Value::Unsigned(index))?;
                }
                let content = body.set(node, "content", Value::Object)?;
                body.set(content, "role", Value::Text("model"))?;
                body.set(content, "parts", Value::Array)?;
                Some(node)
            }
            None => None,
        };
        self.choices.push(Choice {
            index,
            index_reported,
            node,
            finished: false,
            part: None,
            arrival: 0,
            fields: None,
        })
    }
    /// The open choice of a record's `choice_index`.
    fn open_choice(&mut self, index: u64, index_reported: bool) -> Result<usize> {
        let slot = self.choice(index, index_reported)?;
        if self.choices[slot].finished {
            return Err(Error::Schema);
        }
        Ok(slot)
    }
    fn done(&mut self, owner: &mut Writer, output: &mut impl FnMut(ScratchLease) -> Result<()>) -> Result<()> {
        if !self.blocks.is_empty()
            || (self.operation == Operation::Generate && self.choices.iter().any(|c| !c.finished))
        {
            return Err(Error::Truncated);
        }
        self.finish_search(owner, output)?;
        if let Some(body) = self.imagen.take() {
            let alias = self.alias.take();
            self.emit(owner, output, |e| body.write(alias.as_deref(), e))?;
            if self.framing == Framing::JsonArray {
                output(encode::scratch(owner, |e| e.bytes(b"]"))?)?;
            }
            self.terminal = true;
            return Ok(());
        }
        match self.framing {
            Framing::Json => {
                let mut body = self.body.take().ok_or(Error::Schema)?;
                if self.operation == Operation::CountTokens {
                    self.emit(owner, output, |e| body.write(body.root(), e))?;
                } else {
                    self.latest.complete(owner, &mut body)?;
                    self.record(owner, output, |first, e| fields(&body, body.root(), &[], first, e))?;
                }
            }
            Framing::JsonArray => {
                self.last(owner, output)?;
                let close: &[u8] = if self.array_started { b"]" } else { b"[]" };
                output(encode::scratch(owner, |e| e.bytes(close))?)?;
            }
            Framing::Sse => {
                self.last(owner, output)?;
                if self.open_event {
                    output(encode::scratch(owner, |e| e.bytes(b"\n"))?)?;
                }
            }
        }
        self.terminal = true;
        Ok(())
    }
    /// Writes a streamed choice's held part, with its candidate members when `fields` is set.
    fn flush(
        &mut self,
        owner: &mut Writer,
        slot: usize,
        fields: bool,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let choice = &mut self.choices[slot];
        let index = choice.index_reported.then_some(choice.index);
        let part = choice.part.take();
        let members = if fields { choice.fields.take() } else { None };
        self.record(owner, output, |first, e| {
            *first = false;
            e.bytes(b"\"candidates\":[")?;
            candidate(e, index, part.as_ref(), members.as_ref())?;
            e.bytes(b"]")
        })
    }
    /// Writes the last streamed record: every held candidate with its finish, and the response
    /// members, as Gemini sends them together in its final chunk.
    fn last(&mut self, owner: &mut Writer, output: &mut impl FnMut(ScratchLease) -> Result<()>) -> Result<()> {
        let held = |c: &Choice| c.part.is_some() || c.fields.is_some();
        if self.identity.is_none() || (self.top.is_none() && !self.choices.iter().any(held)) {
            return Ok(());
        }
        let choices = std::mem::replace(&mut self.choices, Table::new(owner)?);
        let top = self.top.take();
        self.record(owner, output, |first, e| {
            for c in choices.iter().filter(|c| held(c)) {
                e.bytes(if std::mem::replace(first, false) {
                    b"\"candidates\":["
                } else {
                    b","
                })?;
                candidate(
                    e,
                    c.index_reported.then_some(c.index),
                    c.part.as_ref(),
                    c.fields.as_ref(),
                )?;
            }
            if !*first {
                e.bytes(b"]")?;
            }
            match &top {
                Some(top) => fields(top, top.root(), &[], first, e),
                None => Ok(()),
            }
        })
    }
    fn error(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        event: &Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.body.is_none() {
            self.release_parked(owner, output)?;
            self.last(owner, output)?;
        }
        let detail = crate::boundary::ClientError::new(event)?;
        let status = detail.status(crate::boundary::error_status(kind, event)?)?;
        self.emit(owner, output, |e| {
            e.bytes(b"{\"error\":{\"code\":")?;
            e.unsigned(status.into())?;
            e.bytes(b",\"message\":")?;
            let fallback = if kind == Kind::Cancelled {
                "Request cancelled"
            } else {
                codec::upstream_timeout_message(status.into()).unwrap_or("Incomplete upstream response")
            };
            detail.write("message", e, fallback)?;
            e.bytes(b",\"status\":")?;
            detail.write("rpc_status", e, gemini_status(status))?;
            e.bytes(b"}}")
        })?;
        if self.framing == Framing::JsonArray {
            output(encode::scratch(owner, |e| e.bytes(b"]"))?)?;
        }
        self.terminal = true;
        Ok(())
    }
}
impl codec::ResponseEgress for Egress {
    fn advance(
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
        let result = self
            .binding
            .decode(owner, input)
            .and_then(|(kind, event)| self.accept(owner, kind, event, &mut output));
        self.failed = result.is_err();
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
/// Writes the members of `parent` not named in `skip`, separated by commas; `first` tells
/// whether the enclosing object has no member yet.
use ck_provider::codec::identity::local;
/// Whether the record marks its canonical field `name` as synthesized.
fn synthetic(doc: &Document, x: usize, name: &str) -> Result<bool> {
    let Some(fields) = doc.member(x, "synthetic")? else {
        return Ok(false);
    };
    for field in doc.children(fields)? {
        if doc.string_is(field, name)? {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Whether the record's payload came from a Gemini source, so its native value has a carrier.
fn native(doc: &Document, x: usize) -> Result<bool> {
    match doc.member(x, "source")? {
        Some(source) => super::is(doc, source, "protocol", "gemini"),
        None => Ok(false),
    }
}

/// The Google API status name for an HTTP status.
pub fn gemini_status(status: u16) -> &'static str {
    match status {
        400 | 422 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        402 | 413 | 429 => "RESOURCE_EXHAUSTED",
        403 => "PERMISSION_DENIED",
        404 | 410 => "NOT_FOUND",
        409 => "ABORTED",
        408 | 504 => "DEADLINE_EXCEEDED",
        499 => "CANCELLED",
        501 => "UNIMPLEMENTED",
        502 | 503 | 529 => "UNAVAILABLE",
        _ => "INTERNAL",
    }
}
