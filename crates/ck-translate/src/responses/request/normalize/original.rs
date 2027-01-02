use super::super::PROVEN;
use ck_provider::codec::{
    Error, Result,
    document::{Document, Name, Value},
    encode,
};
use ck_stream::Writer;

/// Records in `x_ck.original` that `target` stands for the Responses member `name`: the
/// `instructions` message, or the item type of an item kept opaque. Unlike an in-memory carrier,
/// the entry is published with its binding, so it survives the canonical records.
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

/// Removes `_ck_proven`, the member the Responses egress sets on an item the server proves it
/// produced, from the root, every input item and every content part the client sent, before
/// any branch moves or copies their members.
pub(super) fn drop_proof(doc: &mut Document, root: usize) -> Result<()> {
    doc.remove(root, PROVEN)?;
    let Some(input) = doc.member(root, "input")? else {
        return Ok(());
    };
    if !matches!(doc.node(input)?.value, Value::Array) {
        return Ok(());
    }
    let mut item = doc.node(input)?.first;
    while let Some(i) = item {
        item = doc.node(i)?.next;
        if !matches!(doc.node(i)?.value, Value::Object) {
            continue;
        }
        doc.remove(i, PROVEN)?;
        if let Some(content) = doc.member(i, "content")?
            && matches!(doc.node(content)?.value, Value::Array)
        {
            let mut part = doc.node(content)?.first;
            while let Some(p) = part {
                part = doc.node(p)?.next;
                if matches!(doc.node(p)?.value, Value::Object) {
                    doc.remove(p, PROVEN)?;
                }
            }
        }
    }
    Ok(())
}

/// Ordinary answers contribute only content. Hosted items and refusals also need the
/// original fields of their surrounding items, as in the client's full input.
pub(super) fn keep_metadata(doc: &Document, input: usize) -> Result<bool> {
    let mut keep = false;
    for item in doc.children(input)? {
        let kind = doc.required(item, "type")?;
        if doc.string_is(kind, "compaction")? && doc.member(item, "encrypted_content")?.is_none() {
            return Err(Error::Unsupported);
        }
        if doc.string_is(kind, "message")? {
            for part in doc.children(doc.required(item, "content")?)? {
                keep |= !super::is(doc, part, "type", "output_text")?;
            }
        } else if ck_provider::codec::responses::response::Server::from_item(doc, item)?.is_some()
            || !(doc.string_is(kind, "reasoning")?
                || doc.string_is(kind, "function_call")?
                || doc.string_is(kind, "custom_tool_call")?)
        {
            keep = true;
        }
    }
    Ok(keep)
}
