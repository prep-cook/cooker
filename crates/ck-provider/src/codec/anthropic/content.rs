use super::is;
use crate::codec::{
    Error, Result,
    document::{Document, Value},
    encode::Encoder,
};

pub(super) fn history(doc: &Document, node: usize) -> Result<Option<usize>> {
    let x = doc.required(doc.root(), "x_ck")?;
    let Some(order) = doc.member(x, "anthropic_order")? else {
        return Ok(None);
    };
    for entry in doc.origins(node)? {
        if doc.node(entry)?.parent == Some(order) {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

pub(super) fn system(doc: &Document, message: usize) -> Result<bool> {
    Ok(super::is(doc, message, "role", "system")? || super::is(doc, message, "role", "developer")?)
}

/// A file from a Chat client can carry arbitrary extra fields. Only Messages ingress
/// sets the text marker that changes how a document is written.
pub(crate) fn text_document(doc: &Document, part: usize) -> Result<bool> {
    Ok(is(doc, part, "type", "document")?
        && crate::boundary::from_protocol(doc, "anthropic")?
        && doc.member(doc.required(part, "source")?, "anthropic_text")?.is_some())
}

pub(crate) fn document_group(doc: &Document, part: usize) -> Result<Option<usize>> {
    if let Some(entry) = history(doc, part)?
        && doc.member(entry, "document")?.is_some()
    {
        return Ok(Some(entry));
    }
    Ok(None)
}

/// Emit title and context before the source. A plain-text source finishes the document;
/// otherwise the caller still writes the file part.
pub(crate) fn write_document_text(doc: &Document, part: usize, kind: &str, e: &mut Encoder<'_, '_>) -> Result<bool> {
    let x = doc.required(doc.root(), "x_ck")?;
    if !is(doc, x, "original_protocol", "anthropic")? {
        return Ok(false);
    }
    let original = doc.required(x, "original")?;
    for entry in doc.origins(part)? {
        if doc.node(entry)?.parent != Some(original) {
            continue;
        }
        let Value::String(pointer) = doc.node(doc.required(entry, "pointer")?)?.value else {
            return Err(Error::Schema);
        };
        let name = doc.pointer_name(pointer)?;
        let value = doc.required(entry, "value")?;
        if (doc.name_is(name, "title")? || doc.name_is(name, "context")?)
            && !matches!(doc.node(value)?.value, Value::Null)
        {
            write_text(doc, value, kind, e)?;
            e.bytes(b",")?;
        }
    }
    let source = doc.required(part, "source")?;
    if doc.member(source, "anthropic_text")?.is_none() {
        return Ok(false);
    }
    write_text(doc, doc.required(source, "ref")?, kind, e)?;
    Ok(true)
}

fn write_text(doc: &Document, text: usize, kind: &str, e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"{\"type\":")?;
    e.string(kind)?;
    e.bytes(b",\"text\":")?;
    doc.write(text, e)?;
    e.bytes(b"}")
}
