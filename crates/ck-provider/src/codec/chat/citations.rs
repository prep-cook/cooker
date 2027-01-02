//! Web citations of another protocol as Chat `url_citation` annotations.
use super::*;
use crate::codec::gemini::grounding::{Grounding, Offsets};
use std::ops::Range;

type Part = (LocalId, u64);

struct Citations {
    doc: Document,
    pages: Table<(usize, usize)>,
}

/// Chat joins text blocks, but citations refer to the characters of one block.
pub(super) struct TextParts {
    ranges: Table<(Part, Range<u64>)>,
    lengths: Table<(u64, u64, Offsets)>,
    messages: bool,
    pending: Table<(Part, Table<Citations>)>,
}

impl TextParts {
    pub(super) fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            ranges: Table::new(owner)?,
            lengths: Table::new(owner)?,
            messages: false,
            pending: Table::new(owner)?,
        })
    }

    pub(super) fn begin(&mut self, doc: &Document, x: usize) -> Result<()> {
        // Buffered text chunks need not repeat the source protocol.
        if let Some(source) = doc.member(x, "source")? {
            self.messages = doc.string_is(doc.required(source, "protocol")?, "anthropic")?;
        }
        Ok(())
    }

    pub(super) fn count(&mut self, owner: &mut Writer, doc: &Document, x: usize) -> Result<()> {
        let scoped = if self.messages {
            true
        } else {
            let Some(source) = doc.member(x, "source")? else {
                return Ok(());
            };
            let protocol = doc.required(source, "protocol")?;
            let scoped = doc.string_is(protocol, "responses")?;
            if !scoped && !doc.string_is(protocol, "gemini")? {
                return Ok(());
            }
            scoped
        };
        let Some(choice) = doc.node(doc.required(doc.root(), "choices")?)?.first else {
            return Ok(());
        };
        let Some(content) = doc.member(doc.required(choice, "delta")?, "content")? else {
            return Ok(());
        };
        let index = doc.unsigned(doc.required(choice, "index")?)?;
        let slot = match self.lengths.iter().position(|&(i, ..)| i == index) {
            Some(slot) => slot,
            None => self.lengths.push((index, 0, Offsets::default()))?,
        };
        let (_, length, offsets) = &mut self.lengths[slot];
        if !scoped {
            *length = offsets.count(owner, doc, content)?;
            return Ok(());
        }
        let start = *length;
        let mut chars = doc.chars(content)?;
        while chars.next_scalar()?.is_some() {
            *length += 1;
        }
        if let Some(key) = part(doc, x)? {
            if let Some((_, range)) = self.ranges.iter_mut().rev().find(|(id, _)| *id == key) {
                range.end = *length;
            } else {
                self.ranges.push((key, start..*length))?;
            }
        }
        Ok(())
    }

    fn span(&self, choice: u64, key: Option<Part>) -> Range<u64> {
        if let Some((_, range)) = self.ranges.iter().find(|(id, _)| Some(*id) == key) {
            return range.clone();
        }
        // Without a block reference the citation applies to this choice's text so far.
        0..self
            .lengths
            .iter()
            .find(|(i, ..)| *i == choice)
            .map_or(0, |entry| entry.1)
    }
}

impl Reduction {
    pub(super) fn project_annotation(
        &mut self,
        owner: &mut Writer,
        doc: Document,
        x: usize,
    ) -> Result<Option<Document>> {
        let kind = doc.required(doc.root(), "kind")?;
        let value = doc.required(doc.root(), "value")?;
        if doc.string_is(kind, "chat")? {
            let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
            return self.native_field(owner, doc, value, "annotations", choice).map(Some);
        }
        let pages = web_citations(owner, &doc, kind, value)?;
        if pages.is_empty() {
            return Ok(None);
        }
        let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
        let key = part(&doc, x)?;
        let citations = Citations { doc, pages };
        // A citation can arrive before the text it covers. Only hold the citations, not the text.
        if self.parts.messages
            && let Some(key) = key
        {
            let pending = &mut self.parts.pending;
            let slot = match pending.iter().position(|(id, _)| *id == key) {
                Some(slot) => slot,
                None => pending.push((key, Table::new(owner)?))?,
            };
            pending[slot].1.push(citations)?;
            return Ok(None);
        }
        self.annotation_chunk(owner, choice, key, &[citations]).map(Some)
    }

    pub(super) fn finish_citations(
        &mut self,
        owner: &mut Writer,
        doc: &Document,
        x: usize,
    ) -> Result<Option<Document>> {
        if self.parts.pending.is_empty() {
            return Ok(None);
        }
        let key = part(doc, x)?;
        let Some(slot) = self.parts.pending.iter().position(|(id, _)| Some(*id) == key) else {
            return Ok(None);
        };
        let (_, pending) = self.parts.pending.swap_remove(slot);
        let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
        self.annotation_chunk(owner, choice, key, &pending).map(Some)
    }

    fn annotation_chunk(
        &self,
        owner: &mut Writer,
        choice: u64,
        key: Option<Part>,
        citations: &[Citations],
    ) -> Result<Document> {
        let span = self.parts.span(choice, key);
        self.annotations(owner, choice, |e| {
            let mut first = true;
            for Citations { doc, pages } in citations {
                for &(citation, url) in pages.iter() {
                    if !first {
                        e.bytes(b",")?;
                    }
                    first = false;
                    write_citation(doc, citation, url, &span, e)?;
                }
            }
            Ok(())
        })
    }

    pub(super) fn project_grounding(&self, owner: &mut Writer, doc: &Document, x: usize) -> Result<Option<Document>> {
        let Some(web) = Grounding::read(owner, doc, x)? else {
            return Ok(None);
        };
        let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
        let Some((_, _, offsets)) = self.parts.lengths.iter().find(|(i, ..)| *i == choice) else {
            return Ok(None);
        };
        if web.citations.is_empty() {
            return Ok(None);
        }
        self.annotations(owner, choice, |e| {
            for (i, citation) in web.citations.iter().enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                web.annotation(citation, offsets, true, e)?;
            }
            Ok(())
        })
        .map(Some)
    }

    fn annotations(
        &self,
        owner: &mut Writer,
        choice: u64,
        write: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    ) -> Result<Document> {
        mapped_document(owner, |e| {
            e.bytes(b"{")?;
            chunk_base(self.document.as_ref().ok_or(Error::Schema)?, e)?;
            e.bytes(br#","choices":[{"index":"#)?;
            e.unsigned(choice)?;
            e.bytes(br#","delta":{"annotations":["#)?;
            write(e)?;
            e.bytes(br#"]},"finish_reason":null}]}"#)
        })
    }
}

/// The citations of a foreign annotation that name a web page, each with its URL member.
fn web_citations(owner: &mut Writer, doc: &Document, kind: usize, value: usize) -> Result<Table<(usize, usize)>> {
    let mut found = Table::new(owner)?;
    if doc.string_is(kind, "citation")? {
        push_typed(&mut found, doc, value)?;
    } else if doc.string_is(kind, "citations")? {
        // Messages sends null for a text block without citations.
        for citation in doc.children(value)? {
            push_typed(&mut found, doc, citation)?;
        }
    } else if doc.string_is(kind, "citationMetadata")? && matches!(doc.node(value)?.value, Value::Object) {
        // Byte offsets cannot serve as character indexes.
        for name in ["citationSources", "citations"] {
            if let Some(sources) = doc.member(value, name)? {
                for source in doc.children(sources)? {
                    push_web(&mut found, doc, source, "uri")?;
                }
            }
        }
    }
    Ok(found)
}

/// A Responses or Messages citation names a web page only under these types: a file citation
/// may have a `url` too.
fn push_typed(found: &mut Table<(usize, usize)>, doc: &Document, citation: usize) -> Result<()> {
    if matches!(doc.node(citation)?.value, Value::Object)
        && let Some(kind) = text(doc, citation, "type")?
        && (doc.string_is(kind, "url_citation")? || doc.string_is(kind, "web_search_result_location")?)
    {
        push_web(found, doc, citation, "url")?;
    }
    Ok(())
}

fn push_web(found: &mut Table<(usize, usize)>, doc: &Document, citation: usize, name: &str) -> Result<()> {
    if matches!(doc.node(citation)?.value, Value::Object)
        && let Some(url) = text(doc, citation, name)?
        && !doc.string_is(url, "")?
    {
        found.push((citation, url))?;
    }
    Ok(())
}

fn write_citation(
    doc: &Document,
    citation: usize,
    url: usize,
    span: &Range<u64>,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    e.bytes(br#"{"type":"url_citation","url_citation":{"#)?;
    for (name, fallback) in [("start_index", span.start), ("end_index", span.end)] {
        let index = doc.member(citation, name)?.and_then(|node| doc.unsigned(node).ok());
        e.string(name)?;
        e.bytes(b":")?;
        e.unsigned(index.and_then(|i| i.checked_add(span.start)).unwrap_or(fallback))?;
        e.bytes(b",")?;
    }
    e.bytes(b"\"url\":")?;
    doc.write(url, e)?;
    if let Some(title) = text(doc, citation, "title")? {
        e.bytes(b",\"title\":")?;
        doc.write(title, e)?;
    }
    e.bytes(b"}}")
}

/// Member `name` of `object` when it is a string.
fn text(doc: &Document, object: usize, name: &str) -> Result<Option<usize>> {
    Ok(match doc.member(object, name)? {
        Some(node) if matches!(doc.node(node)?.value, Value::String(_)) => Some(node),
        _ => None,
    })
}

/// The item and block a record belongs to.
fn part(doc: &Document, x: usize) -> Result<Option<Part>> {
    let (Some(item), Some(block)) = (doc.member(x, "item_id")?, doc.member(x, "block_index")?) else {
        return Ok(None);
    };
    let block = doc.unsigned(block)?;
    Ok(local_id(doc, item)?.map(|item| (item, block)))
}
