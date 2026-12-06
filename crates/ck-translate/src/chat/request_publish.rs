// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/codec/chat/request_publish.rs
use super::*;

#[derive(Clone, Copy)]
pub(super) enum Component {
    Name(Name),
    Index(u64),
}
fn pointer(doc: &Document, path: &[Option<Component>], e: &mut Encoder<'_, '_>) -> Result<()> {
    e.bytes(b"\"")?;
    for component in path.iter().flatten() {
        e.bytes(b"/")?;
        match component {
            Component::Index(i) => e.unsigned(*i)?,
            Component::Name(name) => ck_provider::codec::provenance::write_pointer_segment(doc, *name, e)?,
        }
    }
    e.bytes(b"\"")
}
pub(super) fn field(
    doc: &mut Document,
    media: &Registry,
    node: usize,
    path: &[Option<Component>],
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<bool> {
    let registered = media.get(doc, node)?;
    if doc.published(node)? {
        return Ok(registered.is_some());
    }
    ck_provider::codec::chat::request_provenance::capture(doc, owner, node)?;
    if let Some(parent) = doc.node(node)?.parent {
        field(doc, media, parent, &[], emitter, owner, reader)?;
        if matches!(doc.node(parent)?.value, Value::Array) {
            // Published children form a prefix; resume after it instead of rescanning.
            let mut prior = doc.unpublished_from(parent)?;
            while let Some(sibling) = prior {
                if sibling == node {
                    break;
                }
                prior = doc.node(sibling)?.next;
                field(doc, media, sibling, &[], emitter, owner, reader)?;
                doc.mark_published_through(parent, sibling);
            }
        }
    }
    let (record, spans) = emitter.emit_field(
        owner,
        |e| {
            if path.is_empty() || ck_provider::codec::chat::request_provenance::preserved(doc, node)? {
                ck_provider::codec::provenance::pointer(doc, node, e)
            } else {
                pointer(doc, path, e)
            }
        },
        |e| ck_provider::codec::event::write_field_value(doc, node, registered, e),
    )?;
    let lease = codec::internal::committed(reader, record)?;
    doc.bind_field(owner, node, lease, spans)?;
    doc.mark_published(node);
    if let Some(parent) = doc.node(node)?.parent
        && matches!(doc.node(parent)?.value, Value::Array)
        && doc.unpublished_from(parent)? == Some(node)
    {
        doc.mark_published_through(parent, node);
    }
    Ok(registered.is_some())
}

pub(super) fn fields(
    doc: &mut Document,
    media: &Registry,
    node: usize,
    (path, depth): (&mut [Option<Component>; 128], usize),
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<()> {
    if depth == path.len() {
        return Err(Error::Limit);
    }
    if field(doc, media, node, &path[..depth], emitter, owner, reader)? {
        return Ok(());
    }
    let mut child = doc.node(node)?.first;
    let mut index = 0;
    while let Some(current) = child {
        child = doc.node(current)?.next;
        path[depth] = Some(if matches!(doc.node(node)?.value, Value::Array) {
            Component::Index(index)
        } else {
            Component::Name(doc.node(current)?.name.ok_or(Error::Schema)?)
        });
        fields(doc, media, current, (path, depth + 1), emitter, owner, reader)?;
        index += 1;
    }
    Ok(())
}
