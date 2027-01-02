use super::{Block, LocalId, Part, Reduction, egress::search, identity};
use ck_provider::{
    boundary::is,
    codec::{
        Error, Result,
        document::{Document, Name, Value},
        encode::{self, Encoder},
        event::Kind,
    },
};
use ck_stream::Writer;

pub(super) struct Search {
    pub local: LocalId,
    public: usize,
    call: Option<usize>,
    arguments: usize,
    result: Option<usize>,
}

pub(super) fn attributes(doc: &mut Document, event: &mut Document, x: usize) -> Result<Option<usize>> {
    if let Some(source) = event.member(x, "source")?
        && is(event, source, "protocol", "anthropic")?
        && let Some(attrs) = event.member(event.root(), "attributes")?
    {
        let adopted = doc.adopt_record(event)?;
        return doc.copy_adopted(event, attrs, adopted, None).map(Some);
    }
    Ok(None)
}

impl Reduction {
    /// A citation may precede its text. Keep it on the block it names, not the last text seen.
    pub(super) fn annotation(&mut self, event: &mut Document, x: usize) -> Result<()> {
        let root = event.root();
        let many = is(event, root, "kind", "citations")?;
        if !many && !is(event, root, "kind", "citation")? {
            return Ok(());
        }
        let Some(attrs) = self.blocks[self.find_block(event, x)?].attributes else {
            return Ok(());
        };
        let doc = &mut self.staging;
        let value = event.required(root, "value")?;
        let adopted = doc.adopt_record(event)?;
        if many {
            let copy = doc.copy_adopted(event, value, adopted, Some(Name::Static("citations")))?;
            doc.append(attrs, copy)
        } else {
            let list = match doc.member(attrs, "citations")? {
                Some(list) => list,
                None => doc.set(attrs, "citations", Value::Array)?,
            };
            let copy = doc.copy_adopted(event, value, adopted, None)?;
            doc.append(list, copy)
        }
    }

    /// A search splits a message. Later blocks still refer to the same local item.
    pub(super) fn search(&mut self, event: &mut Document, x: usize, item: usize, call: LocalId) -> Result<()> {
        let local = self.items[item].local;
        let index = self.push_item(None, "assistant", false, false)?;
        let block = self.find_block(event, x)?;
        let doc = &mut self.staging;
        let public = doc.add(None, Value::Object)?;
        doc.set_id(public, "id", identity::answer_id("ws_", self.answer, call)?)?;
        // Without a result, the search failed.
        doc.set(public, "status", Value::Text("failed"))?;
        search::initialize(doc, public)?;
        let block = &mut self.blocks[block];
        if let Some(attrs) = block.attributes
            && let Some(id) = identity::source_call(event, x)?
        {
            let adopted = doc.adopt_record(event)?;
            let id = doc.copy_adopted(event, id, adopted, Some(Name::Static("id")))?;
            doc.append(attrs, id)?;
            doc.set(attrs, "name", Value::Text("web_search"))?;
        }
        self.searches.push(Search {
            local: call,
            public,
            call: block.attributes,
            arguments: block.data,
            result: None,
        })?;
        block.item = index;
        block.part = Some(Part::Search);
        block.data = public;
        self.push_item(local, "assistant", false, true)?;
        Ok(())
    }

    pub(super) fn search_event(
        &mut self,
        stored: &mut Writer,
        kind: Kind,
        event: &mut Document,
        x: usize,
        index: usize,
    ) -> Result<()> {
        let search = &mut self.searches[index];
        let doc = &mut self.staging;
        match kind {
            Kind::Chunk => {
                let arguments = search.arguments;
                return self.chunk(event, x, Some(arguments));
            }
            Kind::ToolEnd => {
                // A query cut off by the output limit is no JSON; without its input the search is not replayed.
                let cut = is(event, event.root(), "status", "incomplete")?;
                if let Some(query) = event.member(x, "web_search_query")? {
                    let adopted = doc.adopt_record(event)?;
                    let query = doc.copy_adopted(event, query, adopted, Some(Name::Static("query")))?;
                    doc.append(doc.required(search.public, "action")?, query)?;
                }
                if let Some(call) = search.call
                    && !cut
                    && doc.node(search.arguments)?.first.is_some()
                {
                    let lease = arguments(stored, doc, search.arguments)?;
                    let input = doc.import_json(stored, lease)?;
                    doc.rename(input, "input")?;
                    doc.append(call, input)?;
                }
            }
            Kind::BlockStart => {
                // A result need not immediately follow its call. Keep it at its actual
                // position without giving it a second public search item.
                let block = event.unsigned(event.required(x, "block_index")?)?;
                search.result = attributes(doc, event, x)?;
                let previous = self.blocks.last().ok_or(Error::Schema)?;
                self.blocks.push(Block {
                    item: previous.item,
                    block,
                    part: None,
                    attributes: search.result,
                    data: search.public,
                    signature: None,
                })?;
            }
            Kind::ToolResult => {
                let content = event.required(event.root(), "value")?;
                if !search::result_failed(event, content)? {
                    doc.set(search.public, "status", Value::Text("completed"))?;
                }
                if let Some(result) = search.result {
                    search.result = keep_result(stored, doc, result, event, x, content).ok();
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// A later signature covers all earlier searches. Replay the entire answer or none of it.
    pub(super) fn native_search(&self) -> Result<bool> {
        if self.searches.is_empty() {
            return Ok(false);
        }
        for block in self.blocks.iter() {
            if block.attributes.is_none() {
                return Ok(false);
            }
            if block.part == Some(Part::Reasoning) {
                let Some(("anthropic", signature)) = block.signature else {
                    return Ok(false);
                };
                if self.staging.string_is(signature, "")? {
                    return Ok(false);
                }
            }
        }
        for search in self.searches.iter() {
            let (Some(call), Some(result)) = (search.call, search.result) else {
                return Ok(false);
            };
            if self.staging.member(call, "id")?.is_none()
                || self.staging.member(call, "input")?.is_none()
                || self.staging.member(result, "content")?.is_none()
                || !is(&self.staging, result, "type", "web_search_tool_result")?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Keep only the missing members. Text, thinking, signatures and client calls are
    /// already in the projected message. Their block types record the original order.
    pub(super) fn write_blocks(&self, group: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
        e.bytes(b",\"search_blocks\":[")?;
        for (index, block) in self
            .blocks
            .iter()
            .filter(|b| self.items[b.item].group == group)
            .enumerate()
        {
            if index > 0 {
                e.bytes(b",")?;
            }
            self.staging.write(block.attributes.ok_or(Error::Schema)?, e)?;
        }
        e.bytes(b"]")
    }
}

pub(super) fn arguments(owner: &mut Writer, doc: &Document, fragments: usize) -> Result<ck_stream::ScratchLease> {
    encode::scratch(owner, |e| {
        let mut chars = doc.chars(fragments)?;
        while let Some(c) = chars.next_scalar()? {
            e.bytes(c.encode_utf8(&mut [0; 4]).as_bytes())?;
        }
        Ok(())
    })
}

/// Store one validated JSON value as text. Keeping a tree per hit would charge every
/// field against the next request's metadata. The request publisher splits long text
/// into media records. Failure here leaves the public search intact.
fn keep_result(
    stored: &mut Writer,
    doc: &mut Document,
    result: usize,
    event: &mut Document,
    x: usize,
    content: usize,
) -> Result<usize> {
    let ids = event.required(event.required(x, "source")?, "ids")?;
    let id = event.required(ids, "tool_use_id")?;
    let error = event.member(event.root(), "is_error")?;
    let lease = encode::scratch(stored, |e| e.quoted_json(|e| event.write(content, e)))?;
    let payload = doc.import_json(stored, lease)?;
    doc.rename(payload, "content")?;
    doc.append(result, payload)?;
    let adopted = doc.adopt_record(event)?;
    let id = doc.copy_adopted(event, id, adopted, Some(Name::Static("tool_use_id")))?;
    doc.append(result, id)?;
    if let Some(error) = error {
        let error = doc.copy_adopted(event, error, adopted, Some(Name::Static("is_error")))?;
        doc.append(result, error)?;
    }
    Ok(result)
}
