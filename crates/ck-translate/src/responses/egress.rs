use super::{Table, is, response::append_fragment, snapshot::equal};
use ck_provider::codec::{
    self, BodyMode, Error, Operation, Result,
    document::{Document, Value},
    encode::{self, Encoder},
    event::{Kind, LocalId},
    internal,
    pieces::Pieces,
};
use ck_stream::{ScratchLease, Writer};

mod delta;
mod envelope;
mod ids;
mod item;
mod media;
mod reasoning;
pub(super) mod search;

/// An event and the output item it belongs to, with that item's native index. `node` and `x` are
/// the event's: in the response document once absorbed, in its own for a piece ([`Egress::piece`]).
#[derive(Clone, Copy)]
struct At {
    node: usize,
    x: usize,
    item: usize,
    index: u64,
}

pub struct Egress<F: FnMut(&'static str, u64)> {
    owner: u64,
    id: LocalId,
    mode: BodyMode,
    document: Document,
    /// The strings of `document` that are still arriving, and its latest usage.
    strings: Pieces,
    terminal: bool,
    sequence: u64,
    /// The canonical stream this egress reads; it checks each record's `seq`.
    binding: internal::Binding,
    diagnostic: F,
    images: Table<super::image::Projection>,
    audio: Table<super::audio::Projection>,
    /// A message item from a source without native items, appended but not yet announced: it
    /// follows any reasoning item split out of it, and is dropped if it stays empty.
    pending: Option<usize>,
    /// `response.created` is owed: it waits for the source's own creation snapshot, or for the
    /// first event that needs a created response before it.
    owed: bool,
    /// The source is no Responses upstream: it has no lifecycle events or response snapshot, so
    /// progress is synthesized and response members come from its canonical records.
    foreign: bool,
    /// What the client sees instead of the source's values.
    shown: Shown,
}

/// Response fields the exchange decides instead of the source.
#[derive(Default)]
struct Shown {
    /// A force-mapped alias.
    model: Option<String>,
    previous: Option<LocalId>,
    /// The turn is stored for continuation: `store` is `true`.
    stored: bool,
    /// cooker runs the turn in the background: `background` is `true`.
    background: bool,
}
impl<F: FnMut(&'static str, u64)> Egress<F> {
    /// The egress for one exchange, live or resumed alike. `id` is the exchange's response id,
    /// the only id its client sees: a source id never replaces it.
    pub fn new(owner: &mut Writer, id: LocalId, operation: Operation, mode: BodyMode, diagnostic: F) -> Result<Self> {
        if operation == Operation::CountTokens || (operation == Operation::Compact && mode == BodyMode::Streaming) {
            return Err(Error::Unsupported);
        }
        // A failure can precede the source's start, which otherwise supplies the time.
        let now = codec::unix_now();
        let document = super::mapped(owner, |e| {
            e.bytes(b"{\"id\":")?;
            e.string(id.as_str())?;
            e.bytes(b",\"object\":")?;
            e.string(if operation == Operation::Compact {
                "response.compaction"
            } else {
                "response"
            })?;
            e.bytes(b",\"created_at\":")?;
            e.unsigned(now)?;
            e.bytes(b",\"model\":\"\",\"status\":\"in_progress\",\"output\":[]")?;
            // Members the `Response` schema always carries, at their API defaults; a Responses
            // source's own values replace them by merge.
            if operation != Operation::Compact {
                e.bytes(b",\"parallel_tool_calls\":true,\"tool_choice\":\"auto\",\"tools\":[]")?;
            }
            e.bytes(b"}")
        })?;
        Ok(Self {
            owner: owner.id(),
            id,
            mode,
            document,
            strings: Pieces::new(owner)?,
            terminal: false,
            sequence: 0,
            binding: internal::Binding::new(owner, None),
            diagnostic,
            images: Table::new(owner)?,
            audio: Table::new(owner)?,
            pending: None,
            owed: false,
            foreign: false,
            shown: Shown::default(),
        })
    }
    fn emit(
        &mut self,
        owner: &mut Writer,
        name: &str,
        payload: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        if self.mode == BodyMode::Buffered {
            return Ok(());
        }
        let seq = self.sequence;
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Limit)?;
        output(encode::scratch(owner, |e| {
            e.bytes(b"event: ")?;
            e.bytes(name.as_bytes())?;
            e.bytes(b"\ndata: {\"type\":")?;
            e.string(name)?;
            e.bytes(b",\"sequence_number\":")?;
            e.unsigned(seq)?;
            payload(e)?;
            e.bytes(b"}\n\n")
        })?)
    }
    pub(super) fn process(
        &mut self,
        owner: &mut Writer,
        kind: Kind,
        incoming: Document,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let root = incoming.root();
        let x = incoming.required(root, "x_ck")?;
        if let Some(choice) = incoming.member(x, "choice_index")? {
            let index = incoming.unsigned(choice)?;
            if index != 0 {
                (self.diagnostic)("choice", index);
                return Ok(());
            }
        }
        match kind {
            Kind::Heartbeat => return Ok(()),
            Kind::Chunk | Kind::ReasoningSignature => return self.piece(owner, kind, incoming, output),
            // A tool's or a job's usage is accounting, not this response's own.
            Kind::Usage if incoming.member(root, "scope")?.is_some() => return Ok(()),
            Kind::Usage => return self.usage(owner, incoming),
            Kind::Opaque => return self.opaque(owner, incoming, output),
            Kind::Annotation if self.foreign && !search::messages_citation(&incoming, x)? => {
                return self.unsupported(owner, output);
            }
            // These come with every piece from some providers, and leave the strings alone.
            Kind::UrlContext | Kind::Operation => return self.unsupported(owner, output),
            Kind::Grounding | Kind::CodeExecution if !native(&incoming, x)? => return self.unsupported(owner, output),
            // Any other record may read, move or replace a string.
            _ => self.strings.complete(owner, &mut self.document)?,
        }
        if self.foreign && matches!(kind, Kind::Done | Kind::Error | Kind::Cancelled) {
            self.finish_searches(owner, output)?;
        }
        match kind {
            Kind::Error | Kind::Cancelled => return self.failed(owner, kind, incoming, output),
            Kind::ResponseStart => return self.response_start(incoming),
            Kind::Done => return self.done(owner, incoming, output),
            _ => self.created(owner, output)?,
        }
        let node = self.document.absorb(incoming)?;
        if kind == Kind::MediaStart && is(&self.document, node, "kind", "audio")? {
            return self.audio_start(node);
        }
        if matches!(kind, Kind::Data | Kind::MediaTranscript | Kind::MediaEnd)
            && let Some(index) = self.audio_index(node)?
        {
            return self.audio_media(owner, kind, node, index, output);
        }
        match kind {
            Kind::Data | Kind::MediaEnd => return self.image_media(owner, kind, node, output),
            Kind::Compact => return self.compact(owner, node, output),
            Kind::ItemStart => return self.item_start(owner, node, output),
            _ => {}
        }
        let doc = &self.document;
        let x = doc.required(node, "x_ck")?;
        let (item, index) = find_item(doc, doc, x)?.ok_or(Error::Schema)?;
        let at = At { node, x, item, index };
        if search::split(doc, item)? {
            return self.search_event(owner, kind, at, output);
        }
        self.announce_for(owner, (kind, node, item), output)?;
        match kind {
            Kind::MediaStart => self.image_start(at),
            Kind::ToolStart => self.tool_start(owner, at, output),
            Kind::BlockStart => self.block_start(owner, at, output),
            Kind::ToolResult | Kind::Grounding | Kind::CodeExecution => self.execution(owner, kind, at, output),
            Kind::ReasoningRedacted => self.redacted(),
            Kind::Annotation => self.annotation(owner, at, output),
            Kind::BlockEnd => self.block_end(owner, at, output),
            Kind::ToolEnd => self.tool_end(owner, at, output),
            Kind::ItemEnd => self.item_end(owner, at, output),
            _ => {
                (self.diagnostic)("unsupported event", 0);
                Ok(())
            }
        }
    }
    /// A record that has no place in a response only makes the response begin.
    fn unsupported(&mut self, owner: &mut Writer, output: &mut impl FnMut(ScratchLease) -> Result<()>) -> Result<()> {
        self.created(owner, output)?;
        (self.diagnostic)("unsupported event", 0);
        Ok(())
    }
    fn finish_chunk(&mut self, chunk: &Document) -> Result<()> {
        let doc = &mut self.document;
        for choice in chunk.children(chunk.required(chunk.root(), "choices")?)? {
            if let Some(reason) = chunk.member(choice, "finish_reason")?
                && !matches!(chunk.node(reason)?.value, Value::Null)
            {
                let filtered = chunk.string_is(reason, "content_filter")?;
                if !filtered && !chunk.string_is(reason, "length")? {
                    doc.set(doc.root(), "status", Value::Text("completed"))?;
                    break;
                }
                doc.set(doc.root(), "status", Value::Text("incomplete"))?;
                // A native Responses source restores its own details later, by merge.
                if doc.member(doc.root(), "incomplete_details")?.is_none() {
                    let details = doc.set(doc.root(), "incomplete_details", Value::Object)?;
                    let reason = if filtered {
                        "content_filter"
                    } else {
                        "max_output_tokens"
                    };
                    doc.set(details, "reason", Value::Text(reason))?;
                }
                break;
            }
        }
        Ok(())
    }
}
impl<F: FnMut(&'static str, u64)> codec::ResponseEgress for Egress<F> {
    fn advance(
        &mut self,
        owner: &mut Writer,
        input: ck_stream::Lease,
        mut output: impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        ck_provider::boundary::enter(self.owner, owner, self.terminal)?;
        let (kind, doc) = self.binding.decode(owner, input)?;
        internal::refuse_uri_media(kind, &doc)?;
        self.process(owner, kind, doc, &mut output)
    }
    fn finish(&mut self) -> Result<()> {
        if self.terminal { Ok(()) } else { Err(Error::Truncated) }
    }
}
/// Writes `parent`'s `logprobs` member. An event whose schema requires the array (`required`)
/// gets an empty one when the source reported none.
fn write_logprobs(doc: &Document, parent: usize, required: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    let logprobs = doc.member(parent, "logprobs")?;
    if required && logprobs.is_none_or(|n| matches!(doc.node(n).map(|n| n.value), Ok(Value::Null))) {
        return e.bytes(b",\"logprobs\":[]");
    }
    super::member(doc, parent, "logprobs", e)
}
fn write_lease(lease: &ScratchLease, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut offset = 0;
    while offset < lease.len() {
        let chunk = lease.chunk(offset)?;
        e.bytes(chunk)?;
        offset += chunk.len();
    }
    Ok(())
}
/// Origin carrier of a call item split out of a message item.
const CALL_ITEM: &str = "responses.tool";
/// Origin carrier of a reasoning item split out of a message item.
const REASONING_ITEM: &str = "responses.reasoning";
/// Origin carrier of an opaque part: its members, whatever its type, carry no text semantics.
const OPAQUE_PART: &str = "responses.opaque";

/// Whether block start `node` opens readable, summary, encrypted or redacted reasoning.
fn reasoning(doc: &Document, node: usize) -> Result<bool> {
    Ok(is(doc, node, "kind", "reasoning_summary")?
        || is(doc, node, "kind", "thinking")?
        || is(doc, node, "kind", "reasoning")?)
}
/// Whether block start `node` opens redacted reasoning, which egress drops.
fn redacted(doc: &Document, node: usize) -> Result<bool> {
    Ok(is(doc, node, "kind", "redacted")?
        || doc
            .member(node, "attributes")?
            .map_or(Ok(false), |attributes| is(doc, attributes, "type", "redacted"))?)
}
/// Whether block start `node` gives its message no part: a call, which has its own item, or a
/// signature alone.
fn call_only(doc: &Document, node: usize) -> Result<bool> {
    Ok(doc.member(doc.required(node, "x_ck")?, "call_only")?.is_some())
}
/// Position of `item` in the response output.
fn position(doc: &Document, item: usize) -> Result<u64> {
    let output = doc.required(doc.root(), "output")?;
    let at = doc.children(output)?.position(|i| i == item).ok_or(Error::Position)?;
    Ok(at as u64)
}

/// The output item of the event with correlation `x` in document `event`: its own call item when
/// it has one, else the item named by `item_id`.
fn find_item(doc: &Document, event: &Document, x: usize) -> Result<Option<(usize, u64)>> {
    let output = doc.required(doc.root(), "output")?;
    let Some(local) = event.member(x, "item_id")? else {
        return Ok(None);
    };
    if let Some(block) = block_index(event, x)? {
        for (index, item) in doc.children(output)?.enumerate() {
            if let Some((origin, Some(REASONING_ITEM))) = doc.origin(item)?
                && equal(doc, doc.required(origin, "item_id")?, event, local)?
                && doc.unsigned(doc.required(origin, "block_index")?)? == block
            {
                return Ok(Some((item, index as u64)));
            }
        }
    }
    if let Some(call) = event.member(x, "tool_call_id")? {
        for (index, item) in doc.children(output)?.enumerate() {
            if let Some((origin, Some(CALL_ITEM))) = doc.origin(item)?
                && equal(doc, doc.required(origin, "tool_call_id")?, event, call)?
            {
                return Ok(Some((item, index as u64)));
            }
        }
    }
    for (index, item) in doc.children(output)?.enumerate() {
        if let Some((origin, carrier)) = doc.origin(item)?
            && carrier.is_none()
            && equal(doc, doc.required(origin, "item_id")?, event, local)?
        {
            return Ok(Some((item, native_index(doc, item, "output_index", index as u64)?)));
        }
    }
    Ok(None)
}
fn block_index(event: &Document, x: usize) -> Result<Option<u64>> {
    event
        .member(x, "block_index")?
        .map(|block| event.unsigned(block))
        .transpose()
}
/// The part of `item` that block `block` opened, whether it is a summary, and its native index.
fn find_part(doc: &Document, item: usize, block: Option<u64>) -> Result<Option<(usize, bool, u64)>> {
    let Some(block) = block else {
        return Ok(None);
    };
    for (name, summary) in [("content", false), ("summary", true)] {
        if let Some(parts) = doc.member(item, name)? {
            for (index, part) in doc.children(parts)?.enumerate() {
                if let Some((origin, _)) = doc.origin(part)?
                    && doc.unsigned(doc.required(origin, "block_index")?)? == block
                {
                    return Ok(Some((
                        part,
                        summary,
                        native_index(
                            doc,
                            part,
                            if summary { "summary_index" } else { "content_index" },
                            index as u64,
                        )?,
                    )));
                }
            }
        }
    }
    Ok(None)
}
fn item_fields(doc: &Document, item: usize, index: u64, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b",\"output_index\":")?;
    e.unsigned(index)?;
    e.bytes(b",\"item_id\":")?;
    doc.write(doc.required(item, "id")?, e)
}
fn write_part(doc: &Document, part: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    doc.write(part, e)
}
fn write_item(doc: &Document, item: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    let mut first = true;
    for field in doc.children(item)? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        if (doc.name_is(name, "content")? || doc.name_is(name, "summary")?)
            && matches!(doc.node(field)?.value, Value::Array)
        {
            e.bytes(b"[")?;
            for (i, part) in doc.children(field)?.enumerate() {
                if i > 0 {
                    e.bytes(b",")?;
                }
                write_part(doc, part, e)?;
            }
            e.bytes(b"]")?;
        } else {
            doc.write(field, e)?;
        }
    }
    e.bytes(b"}")
}
/// Writes the response object without members under the reserved `x_ck` prefix, which no
/// client sees.
fn write_response(doc: &Document, shown: &Shown, foreign: bool, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{")?;
    let mut first = true;
    for field in doc.children(doc.root())? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if super::opaque::reserved(doc, name)?
            || (doc.name_is(name, "previous_response_id")?
                && (shown.previous.is_some() || !matches!(doc.node(field)?.value, Value::Null)))
        {
            continue;
        }
        if !first {
            e.bytes(b",")?;
        }
        first = false;
        doc.write_name(name, e)?;
        e.bytes(b":")?;
        if let Some(model) = &shown.model
            && doc.name_is(name, "model")?
        {
            e.string(model)?;
        } else if (shown.stored && doc.name_is(name, "store")?)
            || (shown.background && doc.name_is(name, "background")?)
        {
            e.bytes(b"true")?;
        } else if doc.name_is(name, "output")? {
            e.bytes(b"[")?;
            for (j, item) in doc.children(field)?.enumerate() {
                if j > 0 {
                    e.bytes(b",")?;
                }
                write_item(doc, item, e)?;
            }
            e.bytes(b"]")?;
        } else {
            doc.write(field, e)?;
        }
    }
    if !is(doc, doc.root(), "object", "response.compaction")? {
        for (field, default) in [
            ("access_programs", b"null".as_slice()),
            ("error", b"null"),
            ("incomplete_details", b"null"),
            ("instructions", b"null"),
            ("metadata", b"null"),
            ("temperature", b"1.0"),
            ("top_p", b"1.0"),
        ] {
            if !(foreign && field == "access_programs") && doc.member(doc.root(), field)?.is_none() {
                e.bytes(b",")?;
                e.string(field)?;
                e.bytes(b":")?;
                e.bytes(default)?;
            }
        }
    }
    if let Some(previous) = shown.previous {
        e.bytes(b",\"previous_response_id\":")?;
        e.string(previous.as_str())?;
    }
    if shown.stored && doc.member(doc.root(), "store")?.is_none() {
        e.bytes(b",\"store\":true")?;
    }
    if shown.background && doc.member(doc.root(), "background")?.is_none() {
        e.bytes(b",\"background\":true")?;
    }
    e.bytes(b"}")
}

fn native_index(doc: &Document, node: usize, field: &str, fallback: u64) -> Result<u64> {
    if let Some((origin, _)) = doc.origin(node)?
        && let Some(source) = doc.member(origin, "source")?
        && is(doc, source, "protocol", "responses")?
        && let Some(index) = doc.member(source, field)?
    {
        return doc.unsigned(index);
    }
    Ok(fallback)
}

fn order_array(doc: &mut Document, array: usize, field: &str, owner: &mut Writer) -> Result<()> {
    let mut previous = None;
    let mut unordered = false;
    for (index, node) in doc.children(array)?.enumerate() {
        let index = native_index(doc, node, field, index as u64)?;
        unordered |= previous.is_some_and(|previous| previous >= index);
        previous = Some(index);
    }
    if !unordered {
        return Ok(());
    }
    let mut order = Table::new(owner)?;
    for (index, node) in doc.children(array)?.enumerate() {
        order.push((native_index(doc, node, field, index as u64)?, node))?;
    }
    order.sort_unstable_by_key(|entry| entry.0);
    if order.windows(2).any(|pair| pair[0].0 == pair[1].0) {
        return Err(Error::Schema);
    }
    while let Some(node) = doc.node(array)?.first {
        doc.detach(array, node)?;
    }
    for &(_, node) in order.iter() {
        doc.append(array, node)?;
    }
    Ok(())
}

/// Whether block start `node` opens a summary part: a summary, or an unmapped part that a
/// Responses source correlates to a summary index, which returns to the summary it came from.
fn summary_part(doc: &Document, node: usize, x: usize) -> Result<bool> {
    if is(doc, node, "kind", "reasoning_summary")? {
        return Ok(true);
    }
    Ok(match doc.member(x, "source")? {
        Some(source) if is(doc, node, "kind", "opaque")? => {
            is(doc, source, "protocol", "responses")? && doc.member(source, "summary_index")?.is_some()
        }
        _ => false,
    })
}

/// Gives a text part the empty members that native clients append deltas to. The native schema
/// requires `annotations` on `output_text`, so a part whose source omitted it gets the empty array.
fn initialize_part(doc: &mut Document, part: usize) -> Result<()> {
    let (field, annotated) = if is(doc, part, "type", "output_text")? {
        ("text", true)
    } else if is(doc, part, "type", "refusal")? {
        ("refusal", false)
    } else if is(doc, part, "type", "reasoning_text")? || is(doc, part, "type", "summary_text")? {
        ("text", false)
    } else {
        return Ok(());
    };
    if doc.member(part, field)?.is_none() {
        doc.set(part, field, Value::Text(""))?;
    }
    if annotated && doc.member(part, "annotations")?.is_none() {
        doc.set(part, "annotations", Value::Array)?;
    }
    Ok(())
}

/// Adds the Responses originals of event `x` to `target`.
fn restore_originals(doc: &mut Document, x: usize, target: usize) -> Result<()> {
    let Some(original) = doc.member(x, "original")? else {
        return Ok(());
    };
    let mut next = doc.node(original)?.first;
    while let Some(entry) = next {
        next = doc.node(entry)?.next;
        if !is(doc, entry, "protocol", "responses")? {
            continue;
        }
        let Value::String(pointer) = doc.node(doc.required(entry, "pointer")?)?.value else {
            return Err(Error::Schema);
        };
        let value = doc.remove(entry, "value")?.ok_or(Error::Schema)?;
        let field = doc.add(Some(doc.pointer_name(pointer)?), Value::Null)?;
        doc.transplant(field, value)?;
        // A later value of a started member is merged into it: omitted nested members keep
        // their started values.
        let carrier = doc.add(None, Value::Object)?;
        doc.append(carrier, field)?;
        doc.merge(target, carrier)?;
    }
    Ok(())
}

/// Whether the record whose `x_ck` is `x` comes from a Responses upstream.
pub(super) fn native(event: &Document, x: usize) -> Result<bool> {
    match event.member(x, "source")? {
        Some(source) => is(event, source, "protocol", "responses"),
        None => Ok(false),
    }
}
