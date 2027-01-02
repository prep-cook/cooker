//! Web pages and the answer segments they support in a candidate's grounding metadata.
use super::{is, mapped};
use crate::codec::{
    Result,
    document::{Document, Value},
    encode::Encoder,
    table::Table,
};
use ck_stream::Writer;

#[derive(Clone, Copy)]
pub struct Page {
    pub url: usize,
    pub title: usize,
}

pub struct Citation {
    pub page: Page,
    pub text: Option<usize>,
    start: u64,
    end: Option<u64>,
}

pub struct Grounding<'a> {
    doc: &'a Document,
    queries: Option<usize>,
    pages: Table<Option<Page>>,
    pub citations: Table<Citation>,
}

impl<'a> Grounding<'a> {
    pub fn read(owner: &mut Writer, doc: &'a Document, x: usize) -> Result<Option<Self>> {
        let Some(source) = doc.member(x, "source")? else {
            return Ok(None);
        };
        if !is(doc, source, "protocol", "gemini")? {
            return Ok(None);
        }
        let value = doc.required(doc.root(), "value")?;
        let queries = doc
            .member(value, "webSearchQueries")?
            .filter(|&n| doc.node(n).is_ok_and(|n| n.first.is_some()));
        let mut pages = Table::new(owner)?;
        if let Some(chunks) = doc.member(value, "groundingChunks")? {
            for chunk in doc.children(chunks)? {
                // A non-web chunk still occupies its index in groundingChunkIndices.
                let page = match doc.member(chunk, "web")? {
                    Some(web) => match string(doc, web, "uri")? {
                        Some(url) if !doc.string_is(url, "")? => Some(Page {
                            url,
                            title: string(doc, web, "title")?.unwrap_or(url),
                        }),
                        _ => None,
                    },
                    None => None,
                };
                pages.push(page)?;
            }
        }
        if queries.is_none() && pages.iter().all(Option::is_none) {
            return Ok(None);
        }
        let mut citations = Table::new(owner)?;
        if let Some(supports) = doc.member(value, "groundingSupports")? {
            for support in doc.children(supports)? {
                let Some(indices) = doc.member(support, "groundingChunkIndices")? else {
                    continue;
                };
                let segment = doc.member(support, "segment")?.unwrap_or(support);
                let offset = |key| -> Result<_> { Ok(doc.member(segment, key)?.and_then(|n| doc.unsigned(n).ok())) };
                let start = offset("startIndex")?.unwrap_or(0);
                let end = offset("endIndex")?;
                let text = string(doc, segment, "text")?;
                for index in doc.children(indices)? {
                    if let Ok(i) = doc.unsigned(index)
                        && let Some(&Some(page)) = pages.get(i as usize)
                    {
                        citations.push(Citation { page, text, start, end })?;
                    }
                }
            }
        }
        Ok(Some(Self {
            doc,
            queries,
            pages,
            citations,
        }))
    }

    pub fn action(&self, owner: &mut Writer) -> Result<Document> {
        let doc = self.doc;
        mapped(owner, |e| {
            e.bytes(br#"{"type":"search""#)?;
            if let Some(queries) = self.queries
                && let Some(first) = doc.node(queries)?.first
            {
                e.bytes(br#","query":"#)?;
                doc.write(first, e)?;
                e.bytes(br#","queries":"#)?;
                doc.write(queries, e)?;
            }
            e.bytes(br#","sources":["#)?;
            for (i, page) in self.pages.iter().flatten().enumerate() {
                if i != 0 {
                    e.bytes(b",")?;
                }
                e.bytes(br#"{"type":"url","url":"#)?;
                doc.write(page.url, e)?;
                e.bytes(br#","title":"#)?;
                doc.write(page.title, e)?;
                e.bytes(b"}")?;
            }
            e.bytes(b"]}")
        })
    }

    pub fn annotation(
        &self,
        citation: &Citation,
        offsets: &Offsets,
        chat: bool,
        e: &mut Encoder<'_, '_>,
    ) -> Result<()> {
        e.bytes(br#"{"type":"url_citation","#)?;
        if chat {
            e.bytes(br#""url_citation":{"#)?;
        }
        e.bytes(br#""url":"#)?;
        self.doc.write(citation.page.url, e)?;
        e.bytes(br#","title":"#)?;
        self.doc.write(citation.page.title, e)?;
        e.bytes(br#","start_index":"#)?;
        e.unsigned(offsets.index(citation.start))?;
        e.bytes(br#","end_index":"#)?;
        e.unsigned(offsets.index(citation.end.unwrap_or(offsets.bytes)))?;
        e.bytes(if chat { b"}}" } else { b"}" })
    }
}

fn string(doc: &Document, object: usize, name: &str) -> Result<Option<usize>> {
    Ok(match doc.member(object, name)? {
        Some(n) if matches!(doc.node(n)?.value, Value::String(_)) => Some(n),
        _ => None,
    })
}

/// Segment offsets are UTF-8 bytes. Keep only changes in character width, so a
/// streaming client can get character indexes without keeping the answer text.
#[derive(Default)]
pub struct Offsets {
    bytes: u64,
    chars: u64,
    runs: Option<Table<(u64, u64, u64)>>,
}

impl Offsets {
    pub fn count(&mut self, owner: &mut Writer, doc: &Document, text: usize) -> Result<u64> {
        let mut chars = doc.chars(text)?;
        while let Some(c) = chars.next_scalar()? {
            let width = c.len_utf8() as u64;
            if width != self.runs.as_ref().and_then(|r| r.last()).map_or(1, |r| r.2) {
                if self.runs.is_none() {
                    self.runs = Some(Table::new(owner)?);
                }
                if let Some(runs) = &mut self.runs {
                    runs.push((self.bytes, self.chars, width))?;
                }
            }
            self.chars += 1;
            self.bytes += width;
        }
        Ok(self.chars)
    }

    fn index(&self, byte: u64) -> u64 {
        let byte = byte.min(self.bytes);
        let Some(runs) = &self.runs else { return byte };
        let i = runs.partition_point(|r| r.0 <= byte);
        if i == 0 {
            return byte;
        }
        let (start, chars, width) = runs[i - 1];
        chars + (byte - start) / width
    }
}
