//! Web citations of another protocol as Chat `url_citation` annotations.
use super::*;

/// Where each text part of a Responses answer starts in the Chat message, which joins them. A
/// Responses citation counts characters (Unicode scalar values) from the start of its own part.
pub(super) struct TextParts {
    /// Item, block and start of every part that has published text.
    starts: Table<(LocalId, u64, u64)>,
    length: u64,
}

impl TextParts {
    pub(super) fn new(owner: &mut Writer) -> Result<Self> {
        Ok(Self {
            starts: Table::new(owner)?,
            length: 0,
        })
    }

    /// Counts the message text of one chunk. Only Responses citations carry indexes that count
    /// characters, so chunks of other protocols are not read.
    pub(super) fn count(&mut self, doc: &Document, x: usize) -> Result<()> {
        let Some(source) = doc.member(x, "source")? else {
            return Ok(());
        };
        if !doc.string_is(doc.required(source, "protocol")?, "responses")? {
            return Ok(());
        }
        let Some(choice) = doc.node(doc.required(doc.root(), "choices")?)?.first else {
            return Ok(());
        };
        let Some(content) = doc.member(doc.required(choice, "delta")?, "content")? else {
            return Ok(());
        };
        if let Some((item, block)) = part(doc, x)?
            && !self.starts.iter().any(|entry| (entry.0, entry.1) == (item, block))
        {
            self.starts.push((item, block, self.length))?;
        }
        let mut chars = doc.chars(content)?;
        while chars.next_scalar()?.is_some() {
            self.length += 1;
        }
        Ok(())
    }

    /// The start of the part an annotation belongs to; a part without text starts at the end.
    fn start(&self, doc: &Document, x: usize) -> Result<u64> {
        let part = part(doc, x)?;
        Ok(self
            .starts
            .iter()
            .find(|entry| part == Some((entry.0, entry.1)))
            .map_or(self.length, |entry| entry.2))
    }
}

impl Reduction {
    /// Publishes a native Chat annotation as it is and the web citations of another protocol as
    /// `url_citation` annotations. Any other annotation has no Chat form and is left out: it must
    /// not cost the client the answer.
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
        let citations = web_citations(owner, &doc, kind, value)?;
        if citations.is_empty() {
            return Ok(None);
        }
        let choice = doc.unsigned(doc.required(x, "choice_index")?)?;
        let start = self.parts.start(&doc, x)?;
        mapped_document(owner, |e| {
            e.bytes(b"{")?;
            chunk_base(self.document.as_ref().ok_or(Error::Schema)?, e)?;
            e.bytes(b",\"choices\":[{\"index\":")?;
            e.unsigned(choice)?;
            e.bytes(b",\"delta\":{\"annotations\":[")?;
            for (position, &(citation, url)) in citations.iter().enumerate() {
                if position != 0 {
                    e.bytes(b",")?;
                }
                write_citation(&doc, citation, url, start, e)?;
            }
            e.bytes(b"]},\"finish_reason\":null}]}")
        })
        .map(Some)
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
        // The Gemini API and Vertex AI name the list differently. Their `startIndex` and `endIndex`
        // count bytes, which Chat's indexes do not, so only the page is kept.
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

/// Writes one citation in Chat's nested form, without the members its source lacks.
fn write_citation(doc: &Document, citation: usize, url: usize, start: u64, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"type\":\"url_citation\",\"url_citation\":{")?;
    for name in ["start_index", "end_index"] {
        let index = doc.member(citation, name)?.and_then(|node| doc.unsigned(node).ok());
        if let Some(index) = index.and_then(|index| index.checked_add(start)) {
            e.string(name)?;
            e.bytes(b":")?;
            e.unsigned(index)?;
            e.bytes(b",")?;
        }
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
fn part(doc: &Document, x: usize) -> Result<Option<(LocalId, u64)>> {
    let (Some(item), Some(block)) = (doc.member(x, "item_id")?, doc.member(x, "block_index")?) else {
        return Ok(None);
    };
    let block = doc.unsigned(block)?;
    Ok(local_id(doc, item)?.map(|item| (item, block)))
}
