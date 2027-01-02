use super::{At, Document, Encoder, Error, RequestView, Result, part_value};
use crate::codec::anthropic::content::document_group;

/// Write one native block and return how many following parts it consumed. Positions
/// of interleaved calls and signed blocks count all the expanded parts.
pub(super) fn block(view: RequestView<'_>, part: usize, at: At, index: u64, e: &mut Encoder<'_, '_>) -> Result<u64> {
    let doc = view.document;
    let Some(entry) = document_group(doc, part)? else {
        part_value(view, part, at, index, None, e)?;
        return Ok(0);
    };
    let count = doc.unsigned(doc.required(entry, "blocks")?)?;
    let mut next = Some(part);
    let mut take = || {
        let child = next.ok_or(Error::Schema)?;
        next = doc.node(child)?.next;
        Ok::<_, Error>(child)
    };
    e.bytes(br#"{"type":"document""#)?;
    let mut headers = 0;
    for key in ["title", "context"] {
        if doc.member(entry, key)?.is_some() {
            e.bytes(b",")?;
            e.string(key)?;
            e.bytes(b":")?;
            doc.write(doc.required(take()?, "text")?, e)?;
            headers += 1;
        }
    }
    members(doc, doc.required(entry, "document")?, e)?;
    e.bytes(br#","source":{"type":"content","content":"#)?;
    if doc.member(entry, "string")?.is_some() {
        doc.write(doc.required(take()?, "text")?, e)?;
    } else {
        e.bytes(b"[")?;
        for offset in headers..count {
            if offset != headers {
                e.bytes(b",")?;
            }
            part_value(view, take()?, at, index + offset, None, e)?;
        }
        e.bytes(b"]")?;
    }
    members(doc, doc.required(entry, "source")?, e)?;
    e.bytes(b"}}")?;
    Ok(count - 1)
}

pub(super) fn members(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    for field in doc.children(node)? {
        let name = doc.node(field)?.name.ok_or(Error::Schema)?;
        if !doc.name_is(name, "type")? {
            e.bytes(b",")?;
            doc.write_name(name, e)?;
            e.bytes(b":")?;
            doc.write(field, e)?;
        }
    }
    Ok(())
}
