//! A hosted search grounds the answer, not a client function call.
use super::super::is;
use super::*;
use ck_provider::codec::anthropic::index::Index;
use std::hash::Hasher;

/// A streamed text run can start before the first search or citation.
#[derive(Default)]
pub(super) struct Segments {
    next_part: u64,
    text_end: Option<u64>,
}

impl Segments {
    pub(super) fn for_source(event: &Document, source: Option<usize>) -> Result<Option<Self>> {
        if let Some(source) = source
            && is(event, source, "protocol", "anthropic")?
        {
            return Ok(Some(Self::default()));
        }
        Ok(None)
    }
}

pub(super) struct Grounding {
    doc: Document,
    urls: Table<usize>,
    index: Index,
}

impl Egress {
    /// Only the public page metadata survives the result block. The result may contain
    /// encrypted page data that belongs to the upstream alone.
    pub(super) fn search(&mut self, owner: &mut Writer, kind: Kind, event: &Document, x: usize) -> Result<bool> {
        let root = event.root();
        if kind == Kind::Annotation {
            if is(event, root, "kind", "citations")? || is(event, root, "kind", "citation")? {
                let value = event.required(root, "value")?;
                if matches!(event.node(value)?.value, Value::Array) {
                    for citation in event.children(value)? {
                        self.citation(owner, event, citation)?;
                    }
                } else if matches!(event.node(value)?.value, Value::Object) {
                    self.citation(owner, event, value)?;
                }
            }
            return Ok(false);
        }
        if event.member(x, "tool_call_id")?.is_none() || event.member(x, "block_index")?.is_none() {
            return Ok(false);
        }
        let Ok(index) = self.block(event) else { return Ok(false) };
        if kind == Kind::ToolStart
            && is(event, root, "kind", "server")?
            && is(event, root, "name", "web_search")?
            && event.member(root, "namespace")?.is_none()
        {
            self.blocks[index].web_search = true;
        }
        if !self.blocks[index].web_search {
            return Ok(false);
        }
        match kind {
            Kind::ToolEnd => {
                if let Some(query) = event.member(x, "web_search_query")? {
                    let grounding = self.grounding(owner)?;
                    let queries = grounding.list("webSearchQueries")?;
                    let value = encode::scratch(owner, |e| event.write(query, e))?;
                    let node = grounding.doc.import_json(owner, value)?;
                    grounding.doc.append(queries, node)?;
                }
            }
            Kind::ToolResult => {
                let value = event.required(root, "value")?;
                if matches!(event.node(value)?.value, Value::Array) {
                    for page in event.children(value)? {
                        if is(event, page, "type", "web_search_result")? {
                            self.page(owner, event, page, false)?;
                        }
                    }
                }
            }
            Kind::BlockEnd => {
                self.blocks.swap_remove(index);
            }
            _ => (),
        }
        Ok(true)
    }

    fn citation(&mut self, owner: &mut Writer, event: &Document, value: usize) -> Result<()> {
        if is(event, value, "type", "web_search_result_location")? {
            self.page(owner, event, value, true)?;
        }
        Ok(())
    }

    fn page(&mut self, owner: &mut Writer, event: &Document, value: usize, citation: bool) -> Result<()> {
        let Some(url) = event.member(value, "url")? else {
            return Ok(());
        };
        let page = encode::scratch(owner, |e| {
            e.bytes(br#"{"web":{"uri":"#)?;
            event.write(url, e)?;
            if let Some(title) = event.member(value, "title")?
                && matches!(event.node(title)?.value, Value::String(_))
            {
                e.bytes(br#","title":"#)?;
                event.write(title, e)?;
            }
            e.bytes(b"}}")
        })?;
        let grounding = self.grounding(owner)?;
        let page = grounding.doc.import_json(owner, page)?;
        let chunk = grounding.chunk(owner, page, citation)?;
        if citation {
            let block = self.block(event)?;
            let support = self.blocks[block].support;
            let grounding = self.grounding(owner)?;
            let support = grounding.support(support, chunk)?;
            self.blocks[block].support = Some(support);
        }
        Ok(())
    }

    fn grounding(&mut self, owner: &mut Writer) -> Result<&mut Grounding> {
        match &mut self.grounding {
            Some(grounding) => Ok(grounding),
            slot @ None => Ok(slot.insert(Box::new(Grounding {
                doc: mapped(owner, |e| e.bytes(b"{}"))?,
                urls: Table::new(owner)?,
                index: Index::new(owner)?,
            }))),
        }
    }

    /// Buffered blocks stay separate. Stream clients join consecutive text chunks, even
    /// across a search, since the call and result emit no parts.
    pub(super) fn finish_segment(&mut self, block: usize) -> Result<()> {
        let Some(cursor) = &mut self.segments else {
            return Ok(());
        };
        let block = &self.blocks[block];
        let part = &block.document;
        let text = self.body.is_none() && !block.thought && part.member(part.root(), "text")?.is_some();
        let mut index = cursor.next_part;
        let mut start = 0;
        if text && let Some(end) = cursor.text_end {
            index -= 1;
            start = end;
        }
        let end = if text || block.support.is_some() {
            start + block.streamed_bytes + text_bytes(part)?
        } else {
            0
        };
        cursor.next_part = index + 1;
        cursor.text_end = text.then_some(end);
        if let Some(support) = block.support {
            let doc = &mut self.grounding.as_mut().ok_or(Error::Schema)?.doc;
            let segment = doc.set(support, "segment", Value::Object)?;
            if index != 0 {
                doc.set(segment, "partIndex", Value::Unsigned(index))?;
            }
            doc.set(segment, "startIndex", Value::Unsigned(start))?;
            doc.set(segment, "endIndex", Value::Unsigned(end))?;
        }
        Ok(())
    }

    pub(super) fn finish_search(
        &mut self,
        owner: &mut Writer,
        output: &mut impl FnMut(ScratchLease) -> Result<()>,
    ) -> Result<()> {
        let Some(grounding) = self.grounding.take() else {
            return Ok(());
        };
        let doc = grounding.doc;
        let slot = self.choice(0, false)?;
        self.candidate_field(owner, output, slot, "groundingMetadata", |e| doc.write(doc.root(), e))
    }
}

impl Grounding {
    fn list(&mut self, field: &'static str) -> Result<usize> {
        let root = self.doc.root();
        match self.doc.member(root, field)? {
            Some(list) => Ok(list),
            None => self.doc.set(root, field, Value::Array),
        }
    }

    /// Preserve result order. A citation without a matching result supplies its own chunk.
    fn chunk(&mut self, owner: &mut Writer, page: usize, citation: bool) -> Result<usize> {
        let url = self.doc.required(self.doc.required(page, "web")?, "uri")?;
        let hash = {
            let mut hash = self.index.hasher();
            let mut chars = self.doc.chars(url)?;
            while let Some(c) = chars.next_scalar()? {
                hash.write_u32(c.into());
            }
            hash.finish()
        };
        if citation && let Some(i) = self.index.find(hash, |i| self.doc.equal_strings(self.urls[i], url))? {
            return Ok(i);
        }
        let chunks = self.list("groundingChunks")?;
        self.doc.append(chunks, page)?;
        let i = self.urls.push(url)?;
        self.index.insert(owner, hash, i)?;
        Ok(i)
    }

    fn support(&mut self, support: Option<usize>, chunk: usize) -> Result<usize> {
        let support = if let Some(support) = support {
            support
        } else {
            let list = self.list("groundingSupports")?;
            let support = self.doc.add(None, Value::Object)?;
            self.doc.append(list, support)?;
            self.doc.set(support, "groundingChunkIndices", Value::Array)?;
            support
        };
        let indices = self.doc.required(support, "groundingChunkIndices")?;
        let index = self.doc.add(None, Value::Unsigned(chunk as u64))?;
        self.doc.append(indices, index)?;
        Ok(support)
    }
}

pub(super) fn text_bytes(part: &Document) -> Result<u64> {
    let mut chars = part.chars(part.required(part.root(), "text")?)?;
    let mut bytes = 0;
    while let Some(c) = chars.next_scalar()? {
        bytes += c.len_utf8() as u64;
    }
    Ok(bytes)
}

#[test]
fn native_deltas_skip_web_search_offsets() {
    use ck_stream::{Config, ManualClock, Store};
    let directory = std::env::temp_dir().join(format!("ck-grounding-{}", uuid::Uuid::new_v4()));
    let mut config = Config::new(directory.clone());
    config.pool_bytes = Some(8 * ck_stream::FRAME_BYTES);
    config.max_event_bytes = ck_stream::FRAME_BYTES;
    config.header_slots = 4;
    config.workers = 1;
    let mut store = Store::with_clock(config, std::sync::Arc::new(ManualClock::default())).unwrap();
    let bytes = {
        let mut owner = store.create().unwrap();
        let mut stream = Egress::with_framing(&mut owner, Operation::Generate, Framing::Sse, |_| {}).unwrap();
        let event = |owner: &mut Writer| {
            mapped(owner, |e| e.bytes(br#"{"kind":"text","text":"abc","x_ck":{"source":{"protocol":"gemini"},"item_id":"i","choice_index":0,"block_index":0}}"#)).unwrap()
        };
        let start = event(&mut owner);
        stream.start(&mut owner, &start).unwrap();
        stream.block_start(&mut owner, start).unwrap();
        for _ in 0..2 {
            let delta = event(&mut owner);
            let text = delta.required(delta.root(), "text").unwrap();
            stream.text(&mut owner, delta, text, false, &mut |_| Ok(())).unwrap();
        }
        stream.blocks[0].streamed_bytes
    };
    store.shutdown().unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    assert_eq!(bytes, 0);
}
