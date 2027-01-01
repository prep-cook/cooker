use super::{Table, is, object, string, usage::Usage};
use crate::codec::{
    self, BodyMode, Error, Operation, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    event::{Emitter, Identity, Kind, LocalId, Scope},
    json, media,
    pieces::Pieces,
    source::Source,
    sse,
};
use ck_stream::Writer;

mod block;
mod buffered;
mod complete;
mod event;
mod fragment;
mod item;
mod timestamp;
mod tools;
pub(super) use fragment::suffix;
use fragment::{Logical, equal};
pub use tools::Server;

/// Receives a streamed `response.completed` event's `response` object once the ingress has
/// accepted it as the successful end of the stream; no failure ended the stream before it,
/// and its `status`, when present, is `completed`.
/// The document is the ingress's own parse and lives only for the call, so an observer adds
/// no stream storage of its own.
pub type Completed = Box<dyn FnMut(&Document, usize) + Send>;
type FinalUsage = Box<dyn FnOnce(&mut Emitter, &mut Writer) -> Result<()> + Send>;
/// Confirms a native reference on the first data event. `None` means it was not `response.created`.
type Opening = Box<dyn FnOnce(Option<(&Document, usize)>) -> bool + Send>;

pub struct Ingress {
    owner: u64,
    source: Option<Source>,
    scanner: Option<sse::Scanner>,
    buffered: Option<buffered::Buffered>,
    state: State,
    failed: bool,
}
impl Ingress {
    pub fn new(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        limit: u64,
    ) -> Result<Self> {
        if operation == Operation::CountTokens || (operation == Operation::Compact && mode == BodyMode::Streaming) {
            return Err(Error::Unsupported);
        }
        Self::with_mode(owner, identity, operation, mode, limit)
    }

    fn with_mode(
        owner: &mut Writer,
        identity: Identity,
        operation: Operation,
        mode: BodyMode,
        limit: u64,
    ) -> Result<Self> {
        Ok(Self {
            owner: owner.id(),
            source: if mode == BodyMode::Streaming {
                Some(Source::new(owner)?)
            } else {
                None
            },
            scanner: if mode == BodyMode::Streaming {
                Some(sse::Scanner::new(owner, limit)?)
            } else {
                None
            },
            buffered: if mode == BodyMode::Buffered {
                Some(buffered::Buffered::new(owner, limit)?)
            } else {
                None
            },
            state: State {
                emitter: Emitter::new(identity),
                identity,
                operation,
                streamed_compact: (operation == Operation::Compact && mode == BodyMode::Streaming).then_some(false),
                base: None,
                items: Table::new(owner)?,
                usage: Usage::default(),
                terminal: false,
                errored: false,
                interrupted: false,
                explicit_protocol_error: None,
                next_media: 0,
                audio: None,
                completed: None,
                final_usage: None,
                opening: None,
                private_reference: false,
                xai: false,
                client_declared_tools: 0,
                image_tool: None,
                classified: false,
                held: false,
                sentinel: false,
                compaction_trigger: None,
            },
            failed: false,
        })
    }

    /// A tool report can omit the name of the model that ran it.
    pub(crate) fn generation(
        owner: &mut Writer,
        identity: Identity,
        mode: BodyMode,
        limit: u64,
        image_tool: Option<String>,
    ) -> Result<Self> {
        let mut ingress = Self::new(owner, identity, Operation::Generate, mode, limit)?;
        ingress.state.image_tool = image_tool;
        Ok(ingress)
    }

    /// Some executors shape the upload after constructing the ingress.
    pub(crate) fn sent_tools(&mut self, request: &[u8]) {
        self.state.image_tool = crate::codec::images::response::usage::sent_tool(request);
    }

    /// A synthesized response can report usage from the actual upstream's protocol.
    pub(in crate::codec) fn with_final_usage(mut self, publish: FinalUsage) -> Self {
        self.state.final_usage = Some(publish);
        self
    }

    /// Observes the validated terminal response document without another parse or body copy.
    pub fn on_completed(&mut self, mut observer: Completed) {
        self.state.completed = Some(match self.state.completed.take() {
            Some(mut prior) => Box::new(move |doc, root| {
                prior(doc, root);
                observer(doc, root);
            }),
            None => observer,
        });
    }
    pub(crate) fn confirm_opening(&mut self, confirm: Opening) {
        self.state.opening = Some(confirm);
    }
    pub(crate) fn hide_private_reference(&mut self) {
        self.state.private_reference = true;
    }

    /// The executor classifies the upstream's failure events and ends the body with that error
    /// right after one: a failure event publishes the identity and usage of its `response` when
    /// they decode and ends the response, and its `error` record waits for
    /// [`codec::ResponseIngress::fail`], which writes the executor's status and scope. A body
    /// that ends instead gets the default 502.
    pub fn classified_failures(&mut self) {
        self.state.classified = true;
    }
    /// The upstream's contract (xAI, Meta) ends a successful stream with `data: [DONE]` after
    /// the terminal event: the `done` record says so, so a streamed Responses client gets it
    /// whether or not the upstream's sentinel was read before the completion boundary.
    pub fn done_sentinel(&mut self) {
        self.state.sentinel = true;
    }
    /// xAI's hosted X Search calls must not shadow tools declared by the client.
    pub fn xai(&mut self, request: &[u8]) {
        self.state.xai = true;
        crate::json::get(request, "tools").each(|_, tool| {
            for field in ["name", "function.name", "custom.name"] {
                let name = tool.get(field);
                for (index, hosted) in tools::X_SEARCH_NAMES.iter().enumerate() {
                    if name.str() == *hosted {
                        self.state.client_declared_tools |= 1 << index;
                    }
                }
            }
            true
        });
    }
    fn handle(&mut self, owner: &mut Writer, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            self.failed = true;
            if !matches!(error, Error::Storage(_)) {
                // What an interrupt cut short is no fault of the credential.
                let (status, scope) = if self.state.interrupted {
                    (499, "request")
                } else {
                    (502, "upstream")
                };
                self.failure(owner, status, scope)?;
            }
            return Err(error);
        }
        Ok(())
    }
    fn failure(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        self.state.failure(owner, status, scope, None)
    }
}
impl codec::ResponseIngress for Ingress {
    fn explicit_protocol_error(&self) -> Option<codec::ExplicitProtocolError> {
        self.state.explicit_protocol_error
    }
    fn body_failed(&mut self, owner: &mut Writer, error: &crate::exec::ExecError) -> Result<()> {
        self.fail_with(owner, error.status, "upstream", error.reported_error.as_deref())
    }
    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        self.fail_with(owner, status, scope, None)
    }
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        // SSE permits further blank lines after the terminal event.
        let blank = self.scanner.is_some() && bytes.iter().all(|b| matches!(b, b'\r' | b'\n'));
        let ignored = blank || self.state.errored;
        crate::boundary::enter(self.owner, owner, self.failed || (self.state.terminal && !ignored))?;
        if self.state.terminal {
            return Ok(());
        }
        let result = (|| {
            let Some(scanner) = &mut self.scanner else {
                let buffered = self.buffered.as_mut().ok_or(Error::Closed)?;
                return buffered.advance(owner, &mut self.state, bytes);
            };
            let source = self.source.as_mut().ok_or(Error::Closed)?;
            source.push_bytes(owner, bytes)?;
            let state = &mut self.state;
            let scan = scanner.advance(source, |event| until_error(state, owner, source, event));
            if stopped(state, scan)? {
                return Ok(());
            }
            source.release_before(scanner.consumed())?;
            Ok(())
        })();
        self.handle(owner, result)
    }
    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        crate::boundary::enter(self.owner, owner, self.failed)?;
        let result = (|| {
            if let Some(scanner) = &mut self.scanner {
                let source = self.source.as_ref().ok_or(Error::Closed)?;
                let state = &mut self.state;
                // Input after an upstream error is dropped unread, possibly mid-event.
                if !state.errored {
                    scanner.finish(source, |event| state.event(owner, source, event))?;
                }
                if !state.terminal {
                    return Err(Error::Truncated);
                }
            } else {
                let buffered = self.buffered.take().ok_or(Error::Closed)?;
                buffered.finish(owner, &mut self.state)?;
            }
            if self.state.held { Err(Error::Truncated) } else { Ok(()) }
        })();
        self.handle(owner, result)
    }
}
/// Maps one event, then stops the scan at an upstream `error` event: the bytes after it in the
/// same call are dropped unread, as later calls are, whatever their content.
fn until_error(state: &mut State, owner: &mut Writer, source: &Source, event: &sse::Event) -> Result<()> {
    state.event(owner, source, event)?;
    if state.errored { Err(Error::Closed) } else { Ok(()) }
}
/// The outcome of a scan that [`until_error`] may have stopped: `Ok(true)` when it stopped.
fn stopped(state: &State, scan: Result<()>) -> Result<bool> {
    match scan {
        Err(Error::Closed) if state.errored => Ok(true),
        scan => scan.map(|()| false),
    }
}
struct Block {
    index: u64,
    summary: bool,
    value: usize,
    closed: bool,
    /// A part type without a canonical mapping: its members stay attributes, never content.
    opaque: bool,
}
struct Item {
    index: u64,
    id: LocalId,
    tool: Option<LocalId>,
    doc: Document,
    /// The strings of `doc` whose deltas are still arriving.
    strings: Pieces,
    blocks: Table<Block>,
    closed: bool,
    arguments: Option<usize>,
    tool_closed: bool,
    arguments_done: bool,
    /// The closing snapshot marks the call incomplete: its arguments may be cut off.
    incomplete: bool,
    server: Option<Server>,
    code: Option<usize>,
    code_closed: bool,
    code_null: bool,
    results: Option<usize>,
    encrypted: bool,
    image: Option<[u8; 32]>,
}
struct State {
    emitter: Emitter,
    identity: Identity,
    operation: Operation,
    // Streamed compaction must report its item before completion.
    streamed_compact: Option<bool>,
    base: Option<Document>,
    items: Table<Item>,
    usage: Usage,
    terminal: bool,
    /// The upstream's `error` event ended the stream; the `response.failed` that repeats it,
    /// and anything after, is ignored.
    errored: bool,
    /// The upstream interrupted the response on the gateway's request.
    interrupted: bool,
    explicit_protocol_error: Option<codec::ExplicitProtocolError>,
    next_media: u64,
    audio: Option<super::audio::Ingress>,
    completed: Option<Completed>,
    final_usage: Option<FinalUsage>,
    opening: Option<Opening>,
    private_reference: bool,
    xai: bool,
    client_declared_tools: u8,
    image_tool: Option<String>,
    /// See [`Ingress::classified_failures`].
    classified: bool,
    /// A classified `response.failed` ended the response; its `error` record is not out yet.
    held: bool,
    /// See [`Ingress::done_sentinel`].
    sentinel: bool,
    compaction_trigger: Option<bool>,
}
impl Item {
    fn scope(&self, block: Option<u64>) -> Scope {
        Scope {
            choice_index: Some(0),
            item_id: Some(self.id),
            block_index: block,
            tool_call_id: self.tool,
            tool_index: self.tool.map(|_| self.index),
            ..Scope::default()
        }
    }
    fn custom(&self) -> Result<bool> {
        is(&self.doc, self.doc.root(), "type", "custom_tool_call")
    }
}
impl State {
    fn start(&mut self, owner: &mut Writer, doc: Option<(&Document, usize)>) -> Result<()> {
        let existed = self.base.is_some();
        let now = codec::unix_now();
        let base = super::mapped(owner, |e| {
            e.bytes(b"{")?;
            for (i, (name, native)) in [("id", "id"), ("model", "model"), ("created", "created_at")]
                .iter()
                .enumerate()
            {
                if i > 0 {
                    e.bytes(b",")?;
                }
                e.string(name)?;
                e.bytes(b":")?;
                if let Some((d, r)) = doc
                    && let Some(n) = d.member(r, native)?
                {
                    d.write(n, e)?;
                } else if let Some(base) = &self.base {
                    base.write(base.required(base.root(), name)?, e)?;
                } else if *name == "created" {
                    e.unsigned(now)?;
                } else {
                    e.string(if *name == "id" {
                        self.identity.stream_id.as_str()
                    } else {
                        ""
                    })?;
                }
            }
            serving(doc, self.base.as_ref(), e)?;
            e.bytes(b"}")
        })?;
        if !existed {
            self.emitter.emit(
                owner,
                Kind::ResponseStart,
                Scope::default(),
                |e| {
                    for name in ["id", "model", "created"].into_iter().chain(SERVING) {
                        super::member(&base, base.root(), name, e)?;
                    }
                    match doc {
                        Some((d, r)) => match d.member(r, "status")? {
                            Some(status) if string(d, status).is_ok() => {
                                e.bytes(b",\"status\":")?;
                                d.write(status, e)
                            }
                            _ => Ok(()),
                        },
                        None => Ok(()),
                    }
                },
                |e| {
                    e.bytes(b",\"source\":{\"protocol\":\"responses\"}")?;
                    let mut first = true;
                    for (name, native) in [("id", "id"), ("model", "model"), ("created", "created_at")] {
                        let supplied = match doc {
                            Some((d, r)) => d.member(r, native)?.is_some(),
                            None => false,
                        };
                        if !supplied {
                            e.bytes(if first { b",\"synthetic\":[" } else { b"," })?;
                            first = false;
                            e.string(name)?;
                        }
                    }
                    if !first {
                        e.bytes(b"]")?;
                    }
                    Ok(())
                },
            )?;
        }
        self.base = Some(base);
        Ok(())
    }
    fn unknown(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        known: &[&str],
        source: &Source,
        event: &sse::Event,
    ) -> Result<()> {
        let mut unknown = doc.member(doc.root(), "sequence_number")?.is_some();
        for field in doc.children(doc.root())? {
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            unknown |= !known
                .iter()
                .try_fold(false, |found, k| Ok::<_, Error>(found || doc.name_is(name, k)?))?;
        }
        if unknown
            || event.fields().iter().any(|f| {
                f.comment
                    || (!source.equals(f.name, b"data").unwrap_or(false)
                        && !source.equals(f.name, b"event").unwrap_or(false))
            })
        {
            self.emitter.emit(
                owner,
                Kind::Opaque,
                Scope::default(),
                |e| {
                    e.bytes(b",\"name\":\"responses.fields\",\"format\":\"json\",\"value\":")?;
                    object(doc, doc.root(), known, e)
                },
                |e| sse_source(source, event, Some(doc), e),
            )?;
        }
        Ok(())
    }
    fn find_event(&self, doc: &Document) -> Result<usize> {
        let root = doc.root();
        let index = doc.member(root, "output_index")?.map(|n| doc.unsigned(n)).transpose()?;
        for (at, item) in self.items.iter().enumerate() {
            if index == Some(item.index) {
                if let (Some(a), Some(b)) = (doc.member(root, "item_id")?, item.doc.member(item.doc.root(), "id")?)
                    && !equal(doc, a, &item.doc, b)?
                {
                    return Err(Error::Schema);
                }
                return Ok(at);
            }
        }
        Err(Error::Schema)
    }
}
/// Chat finish of a validated terminal response: a filtered or truncated incomplete result, a
/// call the client must run, or a stop. Server tools already ran and need no client call.
fn finish_reason(doc: &Document, root: usize, items: &[Item]) -> Result<&'static str> {
    if is(doc, root, "status", "incomplete")? {
        let filtered = match doc.member(root, "incomplete_details")? {
            Some(details) => is(doc, details, "reason", "content_filter")?,
            None => false,
        };
        return Ok(if filtered { "content_filter" } else { "length" });
    }
    if items.iter().any(|item| item.tool.is_some() && item.server.is_none()) {
        return Ok("tool_calls");
    }
    Ok("stop")
}
fn validate_arguments(owner: &mut Writer, item: &mut Item) -> Result<()> {
    if item.custom()? {
        return Ok(());
    }
    let Some(args) = item.arguments else {
        return Err(Error::Truncated);
    };
    item.strings.complete(owner, &mut item.doc)?;
    let lease = encode::scratch(owner, |e| {
        let mut chars = Logical::new(&item.doc, args)?;
        while let Some(c) = chars.next()? {
            e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
        }
        Ok(())
    })?;
    let mut source = Source::new(owner)?;
    source.push_scratch(lease)?;
    let len = source.len();
    Document::parse(owner, source, len)?;
    Ok(())
}
fn provenance(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"source\":{\"protocol\":\"responses\"")?;
    for name in ["sequence_number", "output_index", "content_index", "summary_index"] {
        super::member(doc, node, name, e)?;
    }
    e.bytes(b"}")
}
fn sse_source(source: &Source, event: &sse::Event, native: Option<&Document>, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"source\":{\"protocol\":\"responses\"")?;
    if let Some(doc) = native {
        if let Some(sequence) = doc.member(doc.root(), "sequence_number")? {
            e.bytes(b",\"sequence\":")?;
            doc.write(sequence, e)?;
        }
        for name in ["output_index", "content_index", "summary_index"] {
            super::member(doc, doc.root(), name, e)?;
        }
    }
    if let Some(name) = event.name(source)? {
        e.bytes(b",\"event\":")?;
        e.quoted_json(|e| e.span(source, name))?;
    } else if let Some(doc) = native
        && let Some(kind) = doc.member(doc.root(), "type")?
    {
        e.bytes(b",\"event\":")?;
        doc.write(kind, e)?;
    }
    e.bytes(b",\"sse\":[")?;
    let mut first = true;
    for f in event.fields() {
        if source.equals(f.name, b"data")? {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        e.bytes(b"{\"name\":")?;
        e.quoted_json(|e| e.span(source, f.name))?;
        e.bytes(b",\"value\":")?;
        e.quoted_json(|e| e.span(source, f.value))?;
        e.bytes(b",\"comment\":")?;
        e.bytes(if f.comment { b"true" } else { b"false" })?;
        e.bytes(b"}")?;
    }
    e.bytes(b"]}")
}
/// How the upstream served the response, as Chat chunks carry it.
const SERVING: [&str; 2] = ["service_tier", "system_fingerprint"];

/// Writes the [`SERVING`] strings `doc` supplies, else those `base` already has: a terminal
/// response replaces the tier its `response.created` asked for.
fn serving(doc: Option<(&Document, usize)>, base: Option<&Document>, e: &mut Encoder<'_, '_>) -> Result<()> {
    for name in SERVING {
        let supplied = match doc {
            Some((d, r)) => d
                .member(r, name)?
                .is_some_and(|n| string(d, n).is_ok())
                .then_some((d, r)),
            None => None,
        };
        if let Some((d, parent)) = supplied.or(base.map(|base| (base, base.root()))) {
            super::member(d, parent, name, e)?;
        }
    }
    Ok(())
}
fn chunk_base(base: &Document, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"object\":\"chat.completion.chunk\"")?;
    for name in ["id", "model", "created"].into_iter().chain(SERVING) {
        super::member(base, base.root(), name, e)?;
    }
    Ok(())
}
pub fn append_fragment(doc: &mut Document, parent: usize, name: &'static str, incoming: usize) -> Result<usize> {
    let target = match doc.member(parent, name)? {
        Some(node) => node,
        None => doc.set(parent, name, Value::Fragments)?,
    };
    doc.fragments(target)?;
    if let Some(parent) = doc.node(incoming)?.parent {
        doc.detach(parent, incoming)?;
    }
    doc.append(target, incoming)?;
    Ok(target)
}
