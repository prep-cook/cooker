mod candidate;
mod part;
mod summary;
mod usage;

use super::Table;
use crate::codec::{
    self, BodyMode, Error, Operation, Result,
    client_tools::ClientTools,
    document::{Document, Node, Value},
    encode::Encoder,
    event::{Emitter, Identity, Kind, Scope},
    json,
    source::Source,
    sse,
};
use ck_stream::Writer;

/// Native streamGenerateContent supports SSE and a streamed JSON array.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Framing {
    Json,
    Sse,
    JsonArray,
}
// Both codecs use the canonical document media lifetime for one native Imagen entity.
pub const IMAGEN_DOCUMENT: &str = "application/vnd.google.imagen+json";
pub const IMAGEN_MEDIA_ID: &str = "imagen";
pub const IMAGEN_DOCUMENT_LIMIT: u64 = crate::gemini::MAX_LINE as u64;
pub const MALFORMED_FUNCTION_CALL: &str = "gemini.malformed_function_call";
pub const MALFORMED_FUNCTION_CALL_MESSAGE: &str = "Gemini response finished with MALFORMED_FUNCTION_CALL";

pub(crate) enum Imagen {
    Predictions,
    ServiceAccount(String),
}

pub struct Ingress {
    owner: u64,
    source: Option<Source>,
    json: Option<json::Scanner>,
    sse: Option<sse::Scanner>,
    framing: Framing,
    last_array: Option<usize>,
    state: State,
    summary: Option<codec::summary::Summary>,
    closed: bool,
}
/// `google.rpc.Code` names and the HTTP status each stands for.
const RPC_STATUSES: &[(&str, u64)] = &[
    ("CANCELLED", 499),
    ("UNKNOWN", 500),
    ("INVALID_ARGUMENT", 400),
    ("DEADLINE_EXCEEDED", 504),
    ("NOT_FOUND", 404),
    ("ALREADY_EXISTS", 409),
    ("PERMISSION_DENIED", 403),
    ("UNAUTHENTICATED", 401),
    ("RESOURCE_EXHAUSTED", 429),
    ("FAILED_PRECONDITION", 400),
    ("ABORTED", 409),
    ("OUT_OF_RANGE", 400),
    ("UNIMPLEMENTED", 501),
    ("INTERNAL", 500),
    ("UNAVAILABLE", 503),
    ("DATA_LOSS", 500),
];

pub(crate) fn rpc_status(name: &str) -> bool {
    RPC_STATUSES.iter().any(|(known, _)| *known == name)
}

struct Choice {
    index: u64,
    index_reported: bool,
    finished: bool,
    next_part: u64,
    next_tool: u64,
    /// The block that the next text or thought part may continue.
    open: Option<Open>,
}
#[derive(Clone, Copy)]
struct Open {
    item: u64,
    block: u64,
    thought: bool,
}
struct State {
    emitter: Emitter,
    identity: Identity,
    operation: Operation,
    base: Option<Document>,
    /// The native `createTime` last published, compared by spelling rather than by second.
    time: Option<Document>,
    usage: Option<Document>,
    choices: Table<Choice>,
    next_item: u64,
    blocked: bool,
    anthropic_client: bool,
    foreign: bool,
    preserve_candidate_index_presence: bool,
    native_imagen: Option<Imagen>,
    /// The client's tools behind the function names sent.
    tools: ClientTools,
    terminal: bool,
    /// Whether the base `id` and `model` are synthesized: no body has supplied them yet.
    synthetic: [bool; 2],
}
impl State {
    /// Ends the stream with the upstream's own `error` object: the attempt fails with its HTTP
    /// status (else the one its RPC status stands for, else 502), and the record keeps a known
    /// RPC status as its fallback code.
    fn upstream_error(&mut self, owner: &mut Writer, doc: &Document, error: usize) -> Result<()> {
        let mut rpc = None;
        let mut status = None;
        if matches!(doc.node(error)?.value, Value::Object) {
            if let Some(name) = doc.member(error, "status")?
                && matches!(doc.node(name)?.value, Value::String(_))
            {
                for &known in RPC_STATUSES {
                    if doc.string_is(name, known.0)? {
                        rpc = Some(known);
                    }
                }
            }
            if let Some(code) = doc.member(error, "code")? {
                status = doc.unsigned(code).ok().filter(|code| (400..600).contains(code));
            }
        }
        let status = status.or(rpc.map(|(_, status)| status)).unwrap_or(502);
        let reported = crate::reported_error::ReportedError::from_document(doc, error, Some(status as u16), true)?;
        self.emitter.emit(
            owner,
            Kind::Error,
            Scope::default(),
            |e| {
                e.bytes(b",\"code\":")?;
                e.string(rpc.map_or("api_error", |(name, _)| name))?;
                e.bytes(b",\"status\":")?;
                e.unsigned(status)?;
                e.bytes(b",\"message\":\"Response failed\",\"scope\":\"upstream\"")?;
                reported.write(e)
            },
            |_| Ok(()),
        )?;
        self.terminal = true;
        Ok(())
    }
}
impl Ingress {
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        limit: u64,
    ) -> Result<Self> {
        Self::with_framing(
            owner,
            identity,
            operation,
            if mode == BodyMode::Buffered {
                Framing::Json
            } else {
                Framing::Sse
            },
            limit,
        )
    }
    pub fn with_framing(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        framing: Framing,
        limit: u64,
    ) -> Result<Self> {
        if operation == Operation::Compact || (operation == Operation::CountTokens && framing != Framing::Json) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            owner: owner.id(),
            source: Some(Source::new(owner)?),
            json: if framing != Framing::Sse {
                Some(json::Scanner::new(owner, limit)?)
            } else {
                None
            },
            sse: if framing == Framing::Sse {
                Some(sse::Scanner::new(owner, limit)?)
            } else {
                None
            },
            framing,
            last_array: None,
            state: State {
                emitter: Emitter::new(identity),
                identity,
                operation,
                base: None,
                time: None,
                usage: None,
                choices: Table::new(owner)?,
                next_item: 0,
                blocked: false,
                anthropic_client: false,
                foreign: false,
                preserve_candidate_index_presence: false,
                native_imagen: None,
                tools: ClientTools::default(),
                terminal: false,
                synthetic: [true; 2],
            },
            summary: None,
            closed: false,
        })
    }
    /// The Anthropic-facing relay treats a malformed function call with no actual call as a 502.
    pub(crate) fn for_anthropic_client(mut self, anthropic: bool) -> Self {
        self.state.anthropic_client = anthropic;
        self
    }
    /// AI Studio's browser response preserves the presence of native candidate indices.
    pub(crate) fn preserve_candidate_index_presence(mut self) -> Self {
        self.state.preserve_candidate_index_presence = true;
        self
    }

    pub(crate) fn for_native_imagen(mut self, native: Option<Imagen>) -> Self {
        self.state.native_imagen = native;
        self
    }

    /// Turns calls of the functions that stand for `tools` back into the client's calls.
    pub(crate) fn with_tools(mut self, tools: ClientTools, foreign: bool) -> Self {
        self.state.foreign = foreign;
        self.state.tools = tools;
        self
    }

    /// A local summary still consumes the upstream's buffered Gemini body.
    pub(crate) fn with_summary(mut self, model: String, mode: BodyMode) -> Self {
        self.summary = Some(codec::summary::Summary {
            model,
            mode,
            operation: Operation::Generate,
        });
        self
    }

    fn result(&mut self, owner: &mut Writer, result: Result<()>) -> Result<()> {
        self.closed = self.state.terminal || result.is_err();
        if self.state.terminal && !matches!(result, Err(Error::Storage(_))) {
            return Ok(());
        }
        if let Err(error) = &result
            && !matches!(error, Error::Storage(_))
        {
            codec::upstream_failure(&mut self.state.emitter, owner, 502, "upstream")?;
        }
        result
    }
    fn array_prefix(&mut self, owner: &mut Writer) -> Result<()> {
        let source = self.source.as_ref().ok_or(Error::Closed)?;
        let scanner = self.json.as_ref().ok_or(Error::Closed)?;
        if scanner.nodes().is_empty() {
            return Ok(());
        }
        let root = scanner.pending_node(source, 0)?;
        if root.kind != json::Kind::Array {
            return Err(Error::Schema);
        }
        let mut next = match self.last_array {
            Some(n) => scanner.pending_node(source, n)?.next,
            None => root.first,
        };
        while let Some(n) = next {
            let Some(node) = scanner.completed_node(source, n)? else {
                break;
            };
            let doc = super::mapped(owner, |e| e.span(source, node.span))?;
            self.state.body(owner, &doc)?;
            self.last_array = Some(n);
            next = node.next;
        }
        Ok(())
    }
    fn fail_with(
        &mut self,
        owner: &mut Writer,
        status: u16,
        scope: &'static str,
        reported: Option<&crate::reported_error::ReportedError>,
    ) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        codec::upstream_failure_with(&mut self.state.emitter, owner, status, scope, reported)
    }
}
impl codec::ResponseIngress for Ingress {
    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        self.fail_with(owner, status, scope, None)
    }
    fn body_failed(&mut self, owner: &mut Writer, error: &crate::exec::ExecError) -> Result<()> {
        self.fail_with(owner, error.status, "upstream", error.reported_error.as_deref())
    }
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            let source = self.source.as_mut().ok_or(Error::Closed)?;
            source.push_bytes(owner, bytes)?;
            if let Some(scanner) = &mut self.sse {
                scanner.advance(source, |event| self.state.event(owner, source, event))?;
                source.release_before(scanner.consumed())?;
            } else {
                self.json.as_mut().ok_or(Error::Closed)?.advance(source)?;
                if self.framing == Framing::JsonArray {
                    self.array_prefix(owner)?;
                }
            }
            Ok(())
        })();
        self.result(owner, result)
    }
    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            if let Some(scanner) = &mut self.sse {
                let source = self.source.as_ref().ok_or(Error::Closed)?;
                scanner.finish(source, |event| self.state.event(owner, source, event))?;
            } else {
                self.json
                    .as_mut()
                    .ok_or(Error::Closed)?
                    .finish(self.source.as_ref().ok_or(Error::Closed)?)?;
                if self.framing == Framing::JsonArray {
                    self.array_prefix(owner)?;
                } else {
                    let doc = Document::from_scanned(
                        owner,
                        self.source.take().ok_or(Error::Closed)?,
                        self.json.take().ok_or(Error::Closed)?,
                    )?;
                    if let Some(summary) = self.summary.take() {
                        return summary::finish(summary, owner, &mut self.state, &doc);
                    }
                    self.state.body(owner, &doc)?;
                }
            }
            if self.state.terminal {
                return Ok(());
            }
            if self.state.base.is_none()
                || (self.state.operation == Operation::Generate
                    && self.state.native_imagen.is_none()
                    && !self.state.blocked
                    && (self.state.choices.is_empty() || self.state.choices.iter().any(|c| !c.finished)))
            {
                return Err(Error::Truncated);
            }
            // A blocked response ends without a candidate finish.
            for slot in 0..self.state.choices.len() {
                self.state.close(owner, slot)?;
            }
            if let Some(usage) = &self.state.usage {
                usage::emit(&mut self.state.emitter, owner, usage, true)?;
            }
            self.state
                .emitter
                .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
            Ok(())
        })();
        self.result(owner, result)?;
        self.closed = true;
        Ok(())
    }
}
impl State {
    fn event(&mut self, owner: &mut Writer, source: &Source, event: &sse::Event) -> Result<()> {
        if self.terminal {
            return Ok(());
        }
        if !event.has_data(source)? {
            if self.base.is_none() {
                return Ok(());
            }
            self.emitter.emit(
                owner,
                Kind::Heartbeat,
                Scope::default(),
                |_| Ok(()),
                |e| sse_source(source, event, e),
            )?;
            return Ok(());
        }
        // An event under another name is not a response body; it travels whole as text.
        if let Some(name) = event.name(source)?
            && !source.equals(name, b"message")?
        {
            if self.base.is_none() {
                let empty = super::mapped(owner, |e| e.bytes(b"{}"))?;
                self.start(owner, &empty)?;
            }
            self.emitter.emit(
                owner,
                Kind::Opaque,
                Scope::default(),
                |e| {
                    e.bytes(b",\"name\":\"gemini.event\",\"format\":\"text\",\"value\":")?;
                    e.quoted_json(|e| event.write_data(source, |bytes| e.bytes(bytes)))
                },
                |e| sse_source(source, event, e),
            )?;
            return Ok(());
        }
        let doc = super::mapped(owner, |e| event.write_data(source, |bytes| e.bytes(bytes)))?;
        // Metadata-only envelopes must not start or annotate a native answer.
        let root = doc.root();
        if matches!(doc.node(root)?.value, Value::Object)
            && let Some(response) = doc.member(root, "response")?
            && let Node {
                value: Value::Object,
                first: None,
                ..
            } = doc.node(response)?
            && doc.member(root, "error")?.is_none()
        {
            return Ok(());
        }
        // The event's other fields precede its body, so SSE egress writes them with its data.
        if event
            .fields()
            .iter()
            .any(|f| f.comment || !source.equals(f.name, b"data").unwrap_or(false))
        {
            if self.base.is_none() {
                self.start(owner, &doc)?;
            }
            self.emitter.emit(
                owner,
                Kind::Opaque,
                Scope::default(),
                |e| e.bytes(b",\"name\":\"gemini.sse\",\"format\":\"json\",\"value\":{}"),
                |e| sse_source(source, event, e),
            )?;
        }
        self.body(owner, &doc)
    }
    fn chunk(
        &mut self,
        owner: &mut Writer,
        scope: Scope,
        delta: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        finish: Option<&str>,
        logprobs: Option<(&Document, usize)>,
        provenance: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<()> {
        let base = self.base.as_ref().ok_or(Error::Schema)?;
        let missing_index = self.missing_index(scope);
        self.emitter.emit(
            owner,
            Kind::Chunk,
            scope,
            |e| {
                super::members(base, base.root(), &[], e)?;
                e.bytes(b",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":")?;
                e.unsigned(scope.choice_index.ok_or(Error::Schema)?)?;
                e.bytes(b",\"delta\":")?;
                delta(e)?;
                e.bytes(b",\"finish_reason\":")?;
                if let Some(reason) = finish {
                    e.string(reason)?;
                } else {
                    e.bytes(b"null")?;
                }
                if let Some((doc, n)) = logprobs {
                    e.bytes(b",\"logprobs\":")?;
                    doc.write(n, e)?;
                }
                e.bytes(b"}]")
            },
            |e| {
                e.bytes(b",\"source\":{\"protocol\":\"gemini\"}")?;
                synthetic(self.synthetic, false, missing_index, e)?;
                provenance(e)
            },
        )?;
        Ok(())
    }

    fn missing_index(&self, scope: Scope) -> bool {
        self.preserve_candidate_index_presence
            && scope.choice_index.is_some_and(|index| {
                self.choices
                    .iter()
                    .any(|choice| choice.index == index && !choice.index_reported)
            })
    }
}
fn sse_source(source: &Source, event: &sse::Event, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"source\":{\"protocol\":\"gemini\",\"sse\":[")?;
    let mut first = true;
    for field in event.fields() {
        if source.equals(field.name, b"data")? {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        e.bytes(b"{\"name\":")?;
        e.quoted_json(|e| e.span(source, field.name))?;
        e.bytes(b",\"value\":")?;
        e.quoted_json(|e| e.span(source, field.value))?;
        e.bytes(b",\"comment\":")?;
        e.bytes(if field.comment { b"true" } else { b"false" })?;
        e.bytes(b"}")?;
    }
    e.bytes(b"]}")
}
/// Lists the synthesized response fields and, for scoped records, the candidate ordinal.
fn synthetic(fields: [bool; 2], created: bool, missing_index: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut first = true;
    for (name, set) in [
        ("id", fields[0]),
        ("model", fields[1]),
        ("created", created),
        ("choice_index", missing_index),
    ] {
        if set {
            e.bytes(if first { b",\"synthetic\":[" } else { b"," })?;
            first = false;
            e.string(name)?;
        }
    }
    if !first {
        e.bytes(b"]")?;
    }
    Ok(())
}

pub(crate) enum FinishCause {
    Stop,
    Limit,
    Filter,
    MalformedCall,
    Other,
}

impl FinishCause {
    fn classify<E>(mut is: impl FnMut(&str) -> std::result::Result<bool, E>) -> std::result::Result<Self, E> {
        const FILTERED: &[&str] = &[
            "SAFETY",
            "RECITATION",
            "BLOCKLIST",
            "PROHIBITED_CONTENT",
            "SPII",
            "IMAGE_SAFETY",
            "IMAGE_PROHIBITED_CONTENT",
            "IMAGE_RECITATION",
        ];
        Ok(if is("STOP")? || is("")? {
            Self::Stop
        } else if is("MAX_TOKENS")? {
            Self::Limit
        } else if FILTERED.iter().try_fold(false, |found, name| Ok(found || is(name)?))? {
            Self::Filter
        } else if is("MALFORMED_FUNCTION_CALL")? {
            Self::MalformedCall
        } else {
            Self::Other
        })
    }

    pub(crate) fn from_wire(reason: &[u8]) -> Self {
        Self::classify(|value| Ok::<_, std::convert::Infallible>(reason.eq_ignore_ascii_case(value.as_bytes())))
            .unwrap()
    }

    /// Chat has no finish reason for a malformed call. The native reason travels separately.
    pub(crate) fn chat(self, called: bool) -> &'static str {
        match self {
            Self::Limit => "length",
            Self::Filter => "content_filter",
            Self::Stop if called => "tool_calls",
            _ => "stop",
        }
    }
}
