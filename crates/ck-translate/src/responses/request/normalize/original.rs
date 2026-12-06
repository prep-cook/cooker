// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/request/normalize.rs
use ck_provider::codec::{
    Error, Result,
    document::{Document, Name, Value},
    encode,
};
use ck_stream::Writer;

/// Records in `x_ck.original` that `target` stands for the Responses member `name`: the
/// `instructions` message, or the item type of an item kept opaque. Unlike an in-memory carrier,
/// the entry is published with its binding, so it survives the canonical records (§4).
pub(super) fn mark(doc: &mut Document, original: usize, target: usize, name: &'static str, value: Value) -> Result<()> {
    let field = doc.add(Some(Name::Static(name)), value)?;
    preserve(doc, original, target, field)
}
/// Keeps the detached member `value` of `target` in `x_ck.original` under its own name, which
/// [`pointers`] turns into the entry's pointer once normalization is done.
pub(super) fn preserve(doc: &mut Document, original: usize, target: usize, value: usize) -> Result<()> {
    doc.node(value)?.name.ok_or(Error::Schema)?;
    let entry = doc.add(None, Value::Object)?;
    doc.append(original, entry)?;
    doc.set(entry, "protocol", Value::Text("responses"))?;
    doc.append(entry, value)?;
    doc.bind_origin(entry, target, None)
}
/// Gives every `x_ck.original` entry the pointer of the member it keeps and names that member
/// `value`. All pointers share one imported array, as provenance bindings do: an import per
/// entry cost each entry its own source and scratch lease.
pub(super) fn pointers(doc: &mut Document, owner: &mut Writer, original: usize) -> Result<()> {
    if doc.node(original)?.first.is_none() {
        return Ok(());
    }
    let lease = encode::scratch(owner, |e| {
        e.bytes(b"[")?;
        for (i, entry) in doc.children(original)?.enumerate() {
            if i > 0 {
                e.bytes(b",")?;
            }
            let field = doc.children(entry)?.last().ok_or(Error::Schema)?;
            let name = doc.node(field)?.name.ok_or(Error::Schema)?;
            e.bytes(b"\"/")?;
            let mut chars = doc.name_chars(name)?;
            while let Some(c) = chars.next_scalar()? {
                match c {
                    '~' => e.bytes(b"~0")?,
                    '/' => e.bytes(b"~1")?,
                    _ => e.escaped(c.encode_utf8(&mut [0; 4]))?,
                }
            }
            e.bytes(b"\"")?;
        }
        e.bytes(b"]")
    })?;
    let pointers = doc.import_json(owner, lease)?;
    let mut next = doc.node(original)?.first;
    while let Some(entry) = next {
        next = doc.node(entry)?.next;
        let field = doc.children(entry)?.last().ok_or(Error::Schema)?;
        let pointer = doc.node(pointers)?.first.ok_or(Error::Schema)?;
        doc.detach(pointers, pointer)?;
        doc.rename(pointer, "pointer")?;
        doc.detach(entry, field)?;
        doc.append(entry, pointer)?;
        doc.rename(field, "value")?;
        doc.append(entry, field)?;
    }
    Ok(())
}
pub(super) fn preserve_unknown(doc: &mut Document, original: usize, target: usize, known: &[&str]) -> Result<()> {
    let mut next = doc.node(target)?.first;
    while let Some(child) = next {
        next = doc.node(child)?.next;
        let name = doc.node(child)?.name.ok_or(Error::Schema)?;
        let mut keep = false;
        for field in known {
            keep |= doc.name_is(name, field)?;
        }
        if !keep {
            doc.detach(target, child)?;
            preserve(doc, original, target, child)?;
        }
    }
    Ok(())
}
