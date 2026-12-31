use ck_stream::{Position, Record, Writer};

use super::{
    Error, Result, ValidatedRequest,
    document::{Digest, Document, Value},
    encode::{self, Encoder},
    media::{self, Media},
    provenance::Tail,
    source::Span,
};

/// Trusted gateway identity. Provider IDs remain position-backed provenance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LocalId {
    bytes: [u8; 64],
    len: u8,
}
impl LocalId {
    pub fn new(value: &str) -> Result<Self> {
        if value.is_empty() || value.len() > 64 || !value.is_ascii() {
            return Err(Error::Schema);
        }
        let mut bytes = [0; 64];
        bytes[..value.len()].copy_from_slice(value.as_bytes());
        Ok(Self {
            bytes,
            len: value.len() as u8,
        })
    }
    pub fn as_str(&self) -> &str {
        // Construction accepts ASCII only; the remaining bytes are not exposed.
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Request,
    Response,
}

#[derive(Clone, Copy, Debug)]
pub struct Identity {
    pub request_id: LocalId,
    pub stream_id: LocalId,
    pub attempt: u64,
    pub direction: Direction,
}

/// Correlation contains only bounded local identities and scalar indexes.
#[derive(Clone, Copy, Debug, Default)]
pub struct Scope {
    pub choice_index: Option<u64>,
    pub item_id: Option<LocalId>,
    pub block_index: Option<u64>,
    pub tool_call_id: Option<LocalId>,
    pub tool_index: Option<u64>,
    pub media_id: Option<LocalId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum Kind {
    Chunk,
    RequestStart,
    RequestField,
    RequestEnd,
    ResponseStart,
    ItemStart,
    ItemEnd,
    BlockStart,
    BlockEnd,
    ReasoningSignature,
    ReasoningRedacted,
    ToolStart,
    ToolEnd,
    ToolResult,
    Annotation,
    Grounding,
    CodeExecution,
    UrlContext,
    Usage,
    CountTokens,
    Compact,
    MediaStart,
    Data,
    MediaTranscript,
    MediaEnd,
    Operation,
    Opaque,
    Heartbeat,
    Done,
    Error,
    Cancelled,
}
impl Kind {
    pub fn name(self) -> Option<&'static str> {
        Some(match self {
            Self::Chunk => return None,
            Self::RequestStart => "x_ck.request.start",
            Self::RequestField => "x_ck.request.field",
            Self::RequestEnd => "x_ck.request.end",
            Self::ResponseStart => "x_ck.response.start",
            Self::ItemStart => "x_ck.item.start",
            Self::ItemEnd => "x_ck.item.end",
            Self::BlockStart => "x_ck.block.start",
            Self::BlockEnd => "x_ck.block.end",
            Self::ReasoningSignature => "x_ck.reasoning.signature",
            Self::ReasoningRedacted => "x_ck.reasoning.redacted",
            Self::ToolStart => "x_ck.tool.start",
            Self::ToolEnd => "x_ck.tool.end",
            Self::ToolResult => "x_ck.tool.result",
            Self::Annotation => "x_ck.annotation",
            Self::Grounding => "x_ck.grounding",
            Self::CodeExecution => "x_ck.code_execution",
            Self::UrlContext => "x_ck.url_context",
            Self::Usage => "x_ck.usage",
            Self::CountTokens => "x_ck.count_tokens",
            Self::Compact => "x_ck.compact",
            Self::MediaStart => "x_ck.media.start",
            Self::Data => "x_ck.data",
            Self::MediaTranscript => "x_ck.media.transcript",
            Self::MediaEnd => "x_ck.media.end",
            Self::Operation => "x_ck.operation",
            Self::Opaque => "x_ck.opaque",
            Self::Heartbeat => "x_ck.heartbeat",
            Self::Done => "x_ck.done",
            Self::Error => "x_ck.error",
            Self::Cancelled => "x_ck.cancelled",
        })
    }
    fn terminal(self) -> bool {
        matches!(self, Self::Done | Self::Error | Self::Cancelled)
    }
}

/// Writes a `request.field` value: the registered media reference, an empty container whose
/// children follow as their own fields, or the node's scalar. Returns whether it wrote the
/// scalar, the only value a field binding rebinds.
pub fn write_field_value(
    doc: &Document,
    node: usize,
    registered: Option<Media>,
    e: &mut Encoder<'_, '_>,
) -> Result<bool> {
    if let Some(media) = registered {
        media::write_reference(media, e)?;
        return Ok(false);
    }
    match doc.node(node)?.value {
        Value::Object => e.bytes(b"{}")?,
        Value::Array => e.bytes(b"[]")?,
        _ => {
            doc.write(node, e)?;
            return Ok(true);
        }
    }
    Ok(false)
}

/// Where a published `request.field` wrote its pointer string and its scalar value, as offsets
/// from the record's start.
#[derive(Clone, Copy, Debug)]
pub struct FieldSpans {
    pub(crate) pointer: Span,
    /// The pointer's last segment and its digest, when that segment is a member name.
    pub(crate) name: Option<(Span, Digest)>,
    pub(crate) value: Option<Span>,
}

/// Pointer bytes the fields of one request may take together. Every pointer repeats the names of
/// all its ancestors, so a long name over many values would multiply a small request in the
/// stream pool. Real requests stay far below.
const MAX_POINTER_BYTES: u64 = 16 << 20;

/// Writes the trusted envelope and complete SSE records without heap payloads.
///
/// One emitter owns one fresh canonical Writer. Raw framing scratch must never
/// be appended to that Writer. Payload and provenance closures are trusted codec
/// code: each writes zero or more comma-prefixed JSON members and must not write
/// envelope identity fields or duplicate keys. Wire fields go through validated
/// spans, not verbatim root-object insertion. Protocol codecs own choice/item/
/// tool/media lifecycle and payload schema validation; this type owns sequence,
/// stream identity, start/end fencing and terminal publication.
pub struct Emitter {
    identity: Identity,
    /// What every event holds between its two sequence numbers; the identity alone decides it.
    head: Vec<u8>,
    sequence: u64,
    end: Option<Position>,
    started: bool,
    request_ended: bool,
    request: Option<(u64, super::Operation)>,
    terminal: bool,
    pointer_bytes: u64,
}
impl Emitter {
    pub fn new(identity: Identity) -> Self {
        Self {
            identity,
            head: head(identity),
            sequence: 0,
            end: None,
            started: false,
            request_ended: false,
            request: None,
            terminal: false,
            pointer_bytes: 0,
        }
    }

    pub fn emit(
        &mut self,
        output: &mut Writer,
        kind: Kind,
        scope: Scope,
        payload: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        provenance: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<Record> {
        if matches!(kind, Kind::RequestStart | Kind::RequestEnd) {
            return Err(Error::Schema);
        }
        self.publish(output, kind, scope, payload, provenance)
    }

    /// Publishes one `request.field` and returns its record with the record-relative spans of
    /// its pointer and value, so ingress binds the field without reading the record back.
    /// `value` returns whether it wrote the node's own scalar; an empty container or a media
    /// reference leaves no value span.
    pub fn emit_field(
        &mut self,
        output: &mut Writer,
        pointer: impl Fn(&mut Encoder<'_, '_>) -> Result<Option<Tail>>,
        value: impl Fn(&mut Encoder<'_, '_>) -> Result<bool>,
    ) -> Result<(Record, FieldSpans)> {
        let spans = std::cell::Cell::new(None);
        let record = self.emit(
            output,
            Kind::RequestField,
            Scope::default(),
            |e| {
                e.bytes(b",\"pointer\":")?;
                let start = e.mark();
                let tail = pointer(e)?;
                let pointer = Span { start, end: e.mark() };
                let name = tail.map(|tail| {
                    // The segment ends before the closing quote.
                    let end = pointer.end - 1;
                    let start = end - tail.len;
                    (Span { start, end }, tail.name.pointer_digest(tail.escaped))
                });
                e.bytes(b",\"value\":")?;
                let start = e.mark();
                let scalar = value(e)?;
                let value = scalar.then(|| Span { start, end: e.mark() });
                spans.set(Some(FieldSpans { pointer, name, value }));
                Ok(())
            },
            |_| Ok(()),
        )?;
        let spans = spans.get().ok_or(Error::Schema)?;
        self.pointer_bytes = self.pointer_bytes.saturating_add(spans.pointer.len());
        if self.pointer_bytes > MAX_POINTER_BYTES {
            return Err(Error::Limit);
        }
        Ok((record, spans))
    }

    pub fn request_start(&mut self, output: &mut Writer, request: super::RequestView<'_>) -> Result<Record> {
        request.document.check_owner(output)?;
        let record = self.publish(
            output,
            Kind::RequestStart,
            Scope::default(),
            |encoder| {
                encoder.bytes(b",\"operation\":")?;
                encoder.string(request.operation.name())
            },
            |_| Ok(()),
        )?;
        self.request = Some((request.document.id(), request.operation));
        Ok(record)
    }

    /// Only a successful capability fence can publish request.end.
    pub fn request_end(&mut self, output: &mut Writer, request: &ValidatedRequest<'_>) -> Result<Record> {
        request.view().document.check_owner(output)?;
        if self.request != Some((request.view().document.id(), request.view().operation)) {
            return Err(Error::Position);
        }
        self.publish(output, Kind::RequestEnd, Scope::default(), |_| Ok(()), |_| Ok(()))
    }

    fn publish(
        &mut self,
        output: &mut Writer,
        kind: Kind,
        scope: Scope,
        payload: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        provenance: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<Record> {
        if self.terminal {
            return Err(Error::Closed);
        }
        let position = output.committed();
        if self
            .end
            .map_or(position.frame != 0 || position.offset != 0, |end| end != position)
        {
            return Err(Error::Position);
        }
        let start = match self.identity.direction {
            Direction::Request => Kind::RequestStart,
            Direction::Response => Kind::ResponseStart,
        };
        if kind != Kind::Error && kind != Kind::Cancelled {
            if !self.started && kind != start {
                return Err(Error::Schema);
            }
            if self.started && matches!(kind, Kind::RequestStart | Kind::ResponseStart) {
                return Err(Error::Schema);
            }
            if self.identity.direction == Direction::Response
                && matches!(kind, Kind::RequestStart | Kind::RequestField | Kind::RequestEnd)
            {
                return Err(Error::Schema);
            }
            if self.identity.direction == Direction::Request
                && (kind == Kind::ResponseStart
                    || (kind == Kind::Done && !self.request_ended)
                    || (self.request_ended && kind != Kind::Done))
            {
                return Err(Error::Schema);
            }
        }
        let next = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        let record = encode::publish_record(output, kind as u32, 0, kind == Kind::Data, |encoder| {
            self.encode_event(encoder, kind, scope, &payload, &provenance)
        })?;
        self.sequence = next;
        self.end = Some(record.end);
        self.started |= kind == start;
        self.request_ended |= kind == Kind::RequestEnd;
        self.terminal = kind.terminal();
        Ok(record)
    }

    pub fn data_capacity(&self, scope: Scope, index: u64, offset: u64) -> Result<usize> {
        let framing = encode::measure(|e| {
            self.encode_event(
                e,
                Kind::Data,
                scope,
                &|e| {
                    e.bytes(b",\"index\":")?;
                    e.unsigned(index)?;
                    e.bytes(b",\"offset\":")?;
                    e.unsigned(offset)?;
                    e.bytes(b",\"bytes\":\"\"")
                },
                &|_| Ok(()),
            )
        })?;
        let available = 50_000usize.checked_sub(framing).ok_or(Error::EventTooLarge)?;
        let decoded = (available / 4 * 3).min(super::DATA_CHUNK_BYTES);
        if decoded == 0 {
            return Err(Error::EventTooLarge);
        }
        Ok(decoded)
    }

    fn encode_event(
        &self,
        encoder: &mut Encoder<'_, '_>,
        kind: Kind,
        scope: Scope,
        payload: &impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        provenance: &impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        if let Some(name) = kind.name() {
            encoder.bytes(b"event: ")?;
            encoder.bytes(name.as_bytes())?;
            encoder.bytes(b"\n")?;
        }
        encoder.bytes(b"id: ")?;
        encoder.unsigned(self.sequence)?;
        encoder.bytes(&self.head)?;
        encoder.unsigned(self.sequence)?;
        encoder.bytes(match self.identity.direction {
            Direction::Request => b",\"direction\":\"request\"".as_slice(),
            Direction::Response => b",\"direction\":\"response\"".as_slice(),
        })?;
        write_scope(encoder, scope)?;
        provenance(encoder)?;
        encoder.bytes(b"}")?;
        payload(encoder)?;
        encoder.bytes(b"}\n\n")
    }
}

fn head(identity: Identity) -> Vec<u8> {
    let write = |e: &mut Encoder<'_, '_>| {
        e.bytes(b"\ndata: {\"x_ck\":{\"v\":1,\"request_id\":")?;
        e.string(identity.request_id.as_str())?;
        e.bytes(b",\"stream_id\":")?;
        e.string(identity.stream_id.as_str())?;
        e.bytes(b",\"attempt\":")?;
        e.unsigned(identity.attempt)?;
        e.bytes(b",\"seq\":")
    };
    // Two bounded ids and a number written to a vector cannot fail.
    encode::owned(write, |_| true).unwrap().unwrap()
}

fn write_scope(encoder: &mut Encoder<'_, '_>, scope: Scope) -> Result<()> {
    for (name, value) in [
        ("choice_index", scope.choice_index),
        ("block_index", scope.block_index),
        ("tool_index", scope.tool_index),
    ] {
        if let Some(value) = value {
            encoder.bytes(b",")?;
            encoder.string(name)?;
            encoder.bytes(b":")?;
            encoder.unsigned(value)?;
        }
    }
    for (name, value) in [
        ("item_id", scope.item_id),
        ("tool_call_id", scope.tool_call_id),
        ("media_id", scope.media_id),
    ] {
        if let Some(value) = value {
            encoder.bytes(b",")?;
            encoder.string(name)?;
            encoder.bytes(b":")?;
            encoder.string(value.as_str())?;
        }
    }
    Ok(())
}
