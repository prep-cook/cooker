//! Project stored responses into canonical input messages. Replay entries bind signatures,
//! redacted blocks and encrypted reasoning to the account that produced them. Hosted items
//! keep their position among the messages. [`truncate`] removes the history a compaction replaces.
use super::egress::{self, Egress};
use ck_provider::codec::{
    BodyMode, Error, Operation, Result,
    document::{Document, Value},
    event::{Kind, LocalId},
    identity, internal,
    provenance::{self, Producer},
    table::Table,
};
use ck_stream::{Reader, Writer};

/// A canonical content part a stored block becomes.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Part {
    Text,
    Refusal,
    Search,
    Reasoning,
    Summary,
    Encrypted,
    Redacted,
    Compaction,
}

impl Part {
    fn name(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Refusal => "refusal",
            Self::Reasoning => "reasoning",
            Self::Summary => "reasoning_summary",
            Self::Encrypted => "encrypted",
            Self::Redacted => "redacted",
            Self::Compaction | Self::Search => "opaque",
        }
    }
}

/// One output item. Consecutive message items of one role share a message, so a Gemini
/// candidate, whose parts arrive as items of their own, stays one turn.
struct Item {
    local: Option<LocalId>,
    role: &'static str,
    compaction: bool,
    /// A `message` item, which may share its message with the item before it.
    message: bool,
    /// The message this item's content goes to.
    group: usize,
}

/// A client call or a search result has no public content part of its own.
struct Block {
    item: usize,
    block: u64,
    part: Option<Part>,
    /// Native members not represented by the part, including text citations.
    attributes: Option<usize>,
    /// Staged text fragments, a public search item or the complete compaction payload.
    data: usize,
    /// The replay kind and staging fragments of the block's signature.
    signature: Option<(&'static str, usize)>,
}

struct Call {
    item: usize,
    local: LocalId,
    block: Option<u64>,
    /// Staging copies of the client-facing call id and the name.
    id: usize,
    name: usize,
    namespace: Option<usize>,
    custom: bool,
    incomplete: bool,
    arguments: usize,
}

/// A replay entry of the projection: which message and slot it belongs to, and what it binds.
struct Entry {
    message: usize,
    slot: Slot,
    /// Bind the replay entry to its entire message instead of a particular part.
    whole: bool,
    carrier: Option<&'static str>,
    kind: &'static str,
    signature: Option<usize>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Slot {
    Part(usize),
    Call(usize),
    SearchBlocks,
}

/// Appends the stored response that `reader` reads from its start to `doc`, a Responses
/// client's canonical request. `stored` is an allocation handle of the stored response stream;
/// `owner` is the writer of `doc`'s stream. `answer` is the response id shown to the client.
/// Opaque members are tagged with `producer`.
///
/// Only choice 0 of a complete response is projected. Native items use the same output
/// ordering and input normalization as an explicit replay by the client.
pub fn project(
    owner: &mut Writer,
    doc: &mut Document,
    stored: &mut Writer,
    reader: &mut Reader,
    producer: Producer<'_>,
    answer: LocalId,
    input: &[usize],
) -> Result<()> {
    let mut reduction = Reduction {
        answer,
        native: None,
        staging: Document::streaming(stored)?,
        items: Table::new(stored)?,
        blocks: Table::new(stored)?,
        calls: Table::new(stored)?,
        searches: Table::new(stored)?,
    };
    loop {
        let (kind, event) = internal::next(stored, reader)?;
        match kind {
            Kind::Done => break,
            Kind::Error | Kind::Cancelled => return Err(Error::Schema),
            _ => reduction.record(stored, kind, event)?,
        }
    }
    reduction.splice(owner, doc, stored, producer, input)
}

/// Drops every message before the last compaction item except system and developer messages:
/// the compaction item stands for them, and Anthropic refuses messages before it.
pub fn truncate(owner: &mut Writer, doc: &mut Document) -> Result<()> {
    let messages = doc.required(doc.root(), "messages")?;
    let mut last = None;
    for message in doc.children(messages)? {
        if compacts(doc, message)? {
            last = Some(message);
        }
    }
    let Some(last) = last else {
        return Ok(());
    };
    let mut before = true;
    doc.retain_children(messages, |doc, message| {
        before &= message != last;
        if !before {
            return Ok(true);
        }
        let role = doc.required(message, "role")?;
        Ok(doc.string_is(role, "system")? || doc.string_is(role, "developer")?)
    })?;
    provenance::prune(owner, doc, |_| false)
}

/// Whether `message` is a compaction item: a replay entry marked `compaction` is bound to it or
/// to one of its parts.
fn compacts(doc: &Document, message: usize) -> Result<bool> {
    if marked(doc, message)? {
        return Ok(true);
    }
    if let Some(content) = doc.member(message, "content")? {
        for part in doc.children(content)? {
            if marked(doc, part)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn marked(doc: &Document, node: usize) -> Result<bool> {
    let replay = doc.member(doc.required(doc.root(), "x_ck")?, "replay")?;
    for entry in doc.origins(node)? {
        if replay.is_some() && doc.node(entry)?.parent == replay && provenance::compaction(doc, entry)? {
            return Ok(true);
        }
    }
    Ok(false)
}

type Native = Egress<fn(&'static str, u64)>;

struct Reduction {
    answer: LocalId,
    /// Native items can interleave. The client codec already collects their results,
    /// image fragments and final snapshots by output index.
    native: Option<Native>,
    /// Holds copies of the stored records' texts, in the stored stream's generation.
    staging: Document,
    items: Table<Item>,
    blocks: Table<Block>,
    calls: Table<Call>,
    searches: Table<hosted::Search>,
}

impl Reduction {
    fn record(&mut self, stored: &mut Writer, kind: Kind, mut event: Document) -> Result<()> {
        let x = event.required(event.root(), "x_ck")?;
        if let Some(choice) = event.member(x, "choice_index")?
            && event.unsigned(choice)? != 0
        {
            return Ok(());
        }
        if kind == Kind::ItemStart && self.native.is_none() && egress::native(&event, x)? {
            self.native = Some(Native::new(
                stored,
                self.answer,
                Operation::Generate,
                BodyMode::Buffered,
                |_, _| {},
            )?);
        }
        if let Some(output) = &mut self.native {
            return output.process(stored, kind, event, &mut |_| Ok(()));
        }
        let event = &mut event;
        if let Some(id) = event.member(x, "tool_call_id")? {
            let local = identity::local(event, id)?;
            if let Some(index) = self.searches.iter().position(|s| s.local == local) {
                return self.search_event(stored, kind, event, x, index);
            }
        }
        match kind {
            Kind::ItemStart => self.item(event, x),
            Kind::BlockStart => self.block(event, x),
            Kind::Chunk => self.chunk(event, x, None),
            Kind::ReasoningSignature => self.signature(event, x),
            Kind::ReasoningRedacted => {
                let block = self.find_block(event, x)?;
                let data = event.required(event.root(), "data")?;
                self.copy_into(event, &[(self.blocks[block].data, data)])
            }
            Kind::ToolStart => self.tool(event, x),
            Kind::Annotation => self.annotation(event, x),
            Kind::ItemEnd => self.finished_item(event, x),
            Kind::ToolEnd if super::is(event, event.root(), "status", "incomplete")? => {
                let call = self.find_call(event, x)?;
                self.calls[call].incomplete = true;
                Ok(())
            }
            Kind::Compact => self.compact(event),
            // Lifecycle, accounting and metadata records carry nothing a request sends back.
            Kind::ResponseStart
            | Kind::BlockEnd
            | Kind::ToolEnd
            | Kind::Usage
            | Kind::Heartbeat
            | Kind::Grounding
            | Kind::UrlContext
            | Kind::Opaque => Ok(()),
            _ => Err(Error::Unsupported),
        }
    }

    fn item(&mut self, event: &Document, x: usize) -> Result<()> {
        let local = identity::local(event, event.required(x, "item_id")?)?;
        let kind = event.required(event.root(), "kind")?;
        let compaction = event.string_is(kind, "compaction")?;
        if !compaction
            && !["message", "reasoning", "function_call", "custom_tool_call"]
                .into_iter()
                .try_fold(false, |any, name| Ok::<_, Error>(any || event.string_is(kind, name)?))?
        {
            return Err(Error::Unsupported);
        }
        let role = match event.member(event.root(), "role")? {
            Some(role) => role_name(event, role)?,
            None => "assistant",
        };
        let message = event.string_is(kind, "message")?;
        self.push_item(Some(local), role, compaction, message)?;
        Ok(())
    }

    fn push_item(
        &mut self,
        local: Option<LocalId>,
        role: &'static str,
        compaction: bool,
        message: bool,
    ) -> Result<usize> {
        let group = match self.items.last() {
            Some(last) if message && last.message && last.role == role => last.group,
            Some(last) => last.group + 1,
            None => 0,
        };
        self.items.push(Item {
            local,
            role,
            compaction,
            message,
            group,
        })
    }

    fn block(&mut self, event: &mut Document, x: usize) -> Result<()> {
        let item = self.find_item(event, x)?;
        let block = event.unsigned(event.required(x, "block_index")?)?;
        let root = event.root();
        let kind = event.required(root, "kind")?;
        let encrypted = match event.member(root, "attributes")? {
            Some(attributes) => match event.member(attributes, "type")? {
                Some(kind) => event.string_is(kind, "encrypted")?,
                None => false,
            },
            None => false,
        };
        let part = if event.string_is(kind, "text")? {
            Some(Part::Text)
        } else if event.string_is(kind, "thinking")? || event.string_is(kind, "reasoning")? {
            Some(if encrypted { Part::Encrypted } else { Part::Reasoning })
        } else if event.string_is(kind, "reasoning_summary")? {
            Some(Part::Summary)
        } else if event.string_is(kind, "redacted")? {
            Some(Part::Redacted)
        } else if event.string_is(kind, "refusal")? {
            Some(Part::Refusal)
        } else if event.string_is(kind, "function")? || event.string_is(kind, "server")? {
            None
        } else {
            return Err(Error::Unsupported);
        };
        let attributes = hosted::attributes(&mut self.staging, event, x)?;
        let text = self.staging.add(None, Value::Fragments)?;
        self.blocks.push(Block {
            item,
            block,
            part,
            attributes,
            data: text,
            signature: None,
        })?;
        Ok(())
    }

    /// Appends a chunk's content, reasoning and call argument deltas to their blocks and calls.
    fn chunk(&mut self, event: &mut Document, x: usize, search: Option<usize>) -> Result<()> {
        let Some(delta) = delta(event)? else {
            return Ok(());
        };
        let mut copies = [(0, 0); 4];
        let mut count = 0;
        for key in ["content", "reasoning_content", "refusal"] {
            if let Some(text) = event.member(delta, key)?
                && !matches!(event.node(text)?.value, Value::Null)
            {
                copies[count] = (self.blocks[self.find_block(event, x)?].data, text);
                count += 1;
            }
        }
        if let Some(calls) = event.member(delta, "tool_calls")? {
            for call in event.children(calls)? {
                if let Some(function) = event.member(call, "function")?
                    && let Some(arguments) = event.member(function, "arguments")?
                {
                    let target = match search {
                        Some(target) => target,
                        None => self.calls[self.find_call(event, x)?].arguments,
                    };
                    *copies.get_mut(count).ok_or(Error::Schema)? = (target, arguments);
                    count += 1;
                }
            }
        }
        self.copy_into(event, &copies[..count])
    }

    fn signature(&mut self, event: &mut Document, x: usize) -> Result<()> {
        let block = self.find_block(event, x)?;
        let root = event.root();
        let kind = event.required(root, "kind")?;
        let kind = ["anthropic", "gemini", "responses_encrypted"]
            .into_iter()
            .find(|name| event.string_is(kind, name).unwrap_or(false))
            .ok_or(Error::Schema)?;
        let fragments = match self.blocks[block].signature {
            Some((existing, fragments)) if existing == kind => fragments,
            Some(_) => return Err(Error::Schema),
            None => {
                let fragments = self.staging.add(None, Value::Fragments)?;
                self.blocks[block].signature = Some((kind, fragments));
                fragments
            }
        };
        let fragment = event.required(root, "fragment")?;
        self.copy_into(event, &[(fragments, fragment)])
    }

    fn tool(&mut self, event: &mut Document, x: usize) -> Result<()> {
        let item = self.find_item(event, x)?;
        let root = event.root();
        let local = identity::local(event, event.required(x, "tool_call_id")?)?;
        let kind = event.required(root, "kind")?;
        let custom = event.string_is(kind, "custom")?;
        if egress::search::start(event, root, x)? {
            return self.search(event, x, item, local);
        }
        if !custom && !event.string_is(kind, "function")? {
            return Err(Error::Unsupported);
        }
        let block = event.member(x, "block_index")?.map(|b| event.unsigned(b)).transpose()?;
        let source_id = identity::source_call(event, x)?;
        let name = event.required(root, "name")?;
        let namespace = event.member(root, "namespace")?;
        let adopted = self.staging.adopt_record(event)?;
        let id = match source_id {
            Some(id) => self.staging.copy_adopted(event, id, adopted, None)?,
            None => {
                let issued = identity::answer_id("call_", self.answer, local)?;
                let root = self.staging.root();
                let id = self.staging.set_id(root, "id", issued)?;
                self.staging.detach(root, id)?;
                id
            }
        };
        let name = self.staging.copy_adopted(event, name, adopted, None)?;
        let namespace = namespace
            .map(|namespace| self.staging.copy_adopted(event, namespace, adopted, None))
            .transpose()?;
        let arguments = self.staging.add(None, Value::Fragments)?;
        self.calls.push(Call {
            item,
            local,
            block,
            id,
            name,
            namespace,
            custom,
            incomplete: false,
            arguments,
        })?;
        Ok(())
    }

    /// A final snapshot can supply the first native call id.
    fn finished_item(&mut self, event: &mut Document, x: usize) -> Result<()> {
        let item = self.find_item(event, x)?;
        if self.items[item].compaction {
            let attrs = event.required(event.root(), "attributes")?;
            return self.encrypted_compaction(event, item, attrs);
        }
        if let Some(attrs) = event.member(event.root(), "attributes")?
            && let Some(id) = event.member(attrs, "call_id")?
            && event.member(x, "tool_call_id")?.is_some()
        {
            let target = self.find_call(event, x)?;
            if matches!(self.staging.node(self.calls[target].id)?.value, Value::Id(_)) {
                let adopted = self.staging.adopt_record(event)?;
                self.calls[target].id = self.staging.copy_adopted(event, id, adopted, None)?;
            }
        }
        Ok(())
    }

    /// A compact output item: a compaction item, or a message the compaction kept.
    fn compact(&mut self, event: &mut Document) -> Result<()> {
        let item = event.required(event.root(), "item")?;
        let kind = event.required(item, "type")?;
        if event.string_is(kind, "compaction")? {
            let index = self.compact_item("assistant", true)?;
            return self.encrypted_compaction(event, index, item);
        }
        if event.string_is(kind, "opaque")? && super::is(event, item, "protocol", "anthropic")? {
            let value = event.required(item, "value")?;
            if !super::is(event, value, "type", "compaction")? {
                return Err(Error::Unsupported);
            }
            let index = self.compact_item("assistant", true)?;
            let adopted = self.staging.adopt_record(event)?;
            let data = self.staging.copy_adopted(event, value, adopted, None)?;
            return self.complete_block(index, Part::Compaction, data);
        }
        if !event.string_is(kind, "message")? {
            return Err(Error::Unsupported);
        }
        let role = role_name(event, event.required(item, "role")?)?;
        let index = self.compact_item(role, false)?;
        let mut copies = [(0, 0); 8];
        let mut count = 0;
        for part in event.children(event.required(item, "content")?)? {
            let text = event.required(part, "text")?;
            let fragments = self.staging.add(None, Value::Fragments)?;
            self.complete_block(index, Part::Text, fragments)?;
            *copies.get_mut(count).ok_or(Error::Unsupported)? = (fragments, text);
            count += 1;
        }
        self.copy_into(event, &copies[..count])
    }

    fn encrypted_compaction(&mut self, event: &mut Document, index: usize, item: usize) -> Result<()> {
        let data = event.member(item, "encrypted_content")?.ok_or(Error::Unsupported)?;
        let adopted = self.staging.adopt_record(event)?;
        let signature = self.staging.copy_adopted(event, data, adopted, None)?;
        self.complete_block(index, Part::Encrypted, signature)
    }

    fn compact_item(&mut self, role: &'static str, compaction: bool) -> Result<usize> {
        self.push_item(None, role, compaction, !compaction)
    }

    fn complete_block(&mut self, item: usize, part: Part, data: usize) -> Result<()> {
        let signature = (part == Part::Encrypted).then_some(("responses_encrypted", data));
        let block = self.blocks.iter().filter(|b| b.item == item).count() as u64;
        self.blocks.push(Block {
            item,
            block,
            part: Some(part),
            attributes: None,
            data,
            signature,
        })?;
        Ok(())
    }

    /// Adopts the record once and appends a copy of each `(fragments, text)` text.
    fn copy_into(&mut self, event: &mut Document, copies: &[(usize, usize)]) -> Result<()> {
        if copies.is_empty() {
            return Ok(());
        }
        let adopted = self.staging.adopt_record(event)?;
        for &(fragments, text) in copies {
            let copy = self.staging.copy_adopted(event, text, adopted, None)?;
            self.staging.append(fragments, copy)?;
        }
        Ok(())
    }

    fn find_item(&self, event: &Document, x: usize) -> Result<usize> {
        let local = identity::local(event, event.required(x, "item_id")?)?;
        self.items
            .iter()
            .rposition(|item| item.local == Some(local))
            .ok_or(Error::Schema)
    }

    fn find_block(&self, event: &Document, x: usize) -> Result<usize> {
        let item = self.find_item(event, x)?;
        let block = event.unsigned(event.required(x, "block_index")?)?;
        self.blocks
            .iter()
            .rposition(|b| b.item == item && b.block == block)
            .ok_or(Error::Schema)
    }

    fn find_call(&self, event: &Document, x: usize) -> Result<usize> {
        let local = identity::local(event, event.required(x, "tool_call_id")?)?;
        self.calls.iter().rposition(|c| c.local == local).ok_or(Error::Schema)
    }
}

mod cut_calls;
mod hosted;
mod splice;

mod expand;
pub use expand::{Stored, expand};

/// The first choice's `delta` of a chunk, if any.
fn delta(event: &Document) -> Result<Option<usize>> {
    let Some(choices) = event.member(event.root(), "choices")? else {
        return Ok(None);
    };
    match event.children(choices)?.next() {
        Some(choice) => event.member(choice, "delta"),
        None => Ok(None),
    }
}

fn role_name(doc: &Document, role: usize) -> Result<&'static str> {
    ["assistant", "user", "system", "developer"]
        .into_iter()
        .find(|name| doc.string_is(role, name).unwrap_or(false))
        .ok_or(Error::Schema)
}
