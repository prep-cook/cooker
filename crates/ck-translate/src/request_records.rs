//! Publish a complete client document as canonical request records.

use ck_provider::codec::{
    ClientCapability, Error, Operation, RequestFence, RequestView, Result,
    document::{Document, Name, Value},
    encode::{self, Encoder},
    event::{Emitter, Identity, Kind, Scope, write_field_value},
    media::{self, Registry},
    provenance,
};
use ck_stream::Writer;

/// One path component of a published field.
#[derive(Clone, Copy)]
pub(crate) enum Component {
    Name(Name),
    Index(u64),
}

/// Publishes `doc` as request records: start, one field per node in document order, end and
/// `done`. The client fence closes the view, as at ingress.
pub(crate) fn publish(target: &mut Writer, identity: Identity, view: RequestView<'_>) -> Result<()> {
    let doc = view.document;
    let mut emitter = Emitter::new(identity);
    emitter.request_start(target, view)?;
    let mut path = Vec::new();
    fields(target, &mut emitter, view, doc.root(), &mut path, &mut 0)?;
    let ready = RequestFence::default().end(view, &ClientCapability)?;
    emitter.request_end(target, &ready)?;
    emitter.emit(target, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
    Ok(())
}

fn fields(
    target: &mut Writer,
    emitter: &mut Emitter,
    view: RequestView<'_>,
    node: usize,
    path: &mut Vec<Component>,
    next_media: &mut u64,
) -> Result<()> {
    if path.len() == 128 {
        return Err(Error::Limit);
    }
    let doc = view.document;
    let emit = |target: &mut Writer, emitter: &mut Emitter, registered| {
        emitter.emit_field(
            target,
            |e| pointer(doc, path.iter(), e),
            |e| write_field_value(doc, node, registered, e),
        )
    };
    // Expansion flattens text fragments into strings. An oversized field reservation
    // commits nothing, so the same pointer can instead refer to bounded data records.
    match (emit(target, emitter, None), doc.node(node)?.value) {
        (Err(Error::Storage(ck_stream::Error::InvalidRecord)), Value::String(data))
            if matches!(
                view.operation,
                Operation::Generate | Operation::Compact | Operation::CountTokens
            ) =>
        {
            let text = media::Media {
                node,
                id: media::local_id(b'm', *next_media)?,
                data: Some(data),
                encoding: media::Encoding::Utf8,
                kind: "text",
                mime: None,
            };
            *next_media += 1;
            media::publish(doc, text, emitter, target, Scope::default())?;
            emit(target, emitter, Some(text))?;
        }
        (result, _) => {
            result?;
        }
    }
    let array = matches!(doc.node(node)?.value, Value::Array);
    for (index, child) in doc.children(node)?.enumerate() {
        path.push(if array {
            Component::Index(index as u64)
        } else {
            Component::Name(doc.node(child)?.name.ok_or(Error::Schema)?)
        });
        fields(target, emitter, view, child, path, next_media)?;
        path.pop();
    }
    Ok(())
}

pub(crate) fn pointer<'a>(
    doc: &Document,
    path: impl IntoIterator<Item = &'a Component>,
    e: &mut Encoder<'_, '_>,
) -> Result<()> {
    e.bytes(b"\"")?;
    for component in path {
        e.bytes(b"/")?;
        match *component {
            Component::Index(index) => e.unsigned(index)?,
            Component::Name(name) => provenance::write_pointer_segment(doc, name, e)?,
        }
    }
    e.bytes(b"\"")
}

pub(crate) fn publish_fields(
    doc: &mut Document,
    node: usize,
    path: &mut [Option<Component>; 128],
    (depth, media): (usize, &Registry),
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<()> {
    if depth == path.len() {
        return Err(Error::Limit);
    }
    if publish_field(doc, node, &path[..depth], media, emitter, owner, reader)? {
        return Ok(());
    }
    let mut next = doc.node(node)?.first;
    let array = matches!(doc.node(node)?.value, Value::Array);
    let mut index = 0;
    while let Some(child) = next {
        next = doc.node(child)?.next;
        path[depth] = Some(if array {
            Component::Index(index)
        } else {
            Component::Name(doc.node(child)?.name.ok_or(Error::Schema)?)
        });
        publish_fields(doc, child, path, (depth + 1, media), emitter, owner, reader)?;
        index += 1;
    }
    Ok(())
}

/// Returns whether this node represents a media payload rather than a subtree.
pub(crate) fn publish_field(
    doc: &mut Document,
    node: usize,
    path: &[Option<Component>],
    media: &Registry,
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<bool> {
    let registered = media.get(doc, node)?;
    if doc.published(node)? {
        return Ok(registered.is_some());
    }
    let (record, spans) = emitter.emit_field(
        owner,
        |e| pointer(doc, path.iter().flatten(), e),
        |e| write_field_value(doc, node, registered, e),
    )?;
    let lease = ck_provider::codec::internal::committed(reader, record)?;
    // Binding a nameless object or array keeps no text of its record, neither a pointer name
    // nor a value, so adopting the record would only hold its lease until the request ends.
    let bound = doc.node(node)?;
    if bound.name.is_some() || !matches!(bound.value, Value::Object | Value::Array) {
        doc.bind_field(owner, node, lease, spans)?;
    }
    doc.mark_published(node);
    Ok(registered.is_some())
}

pub(crate) fn preserve(
    owner: &mut Writer,
    doc: &mut Document,
    protocol: &'static str,
    original: usize,
    parent: usize,
    field: usize,
    carrier: Option<&'static str>,
) -> Result<()> {
    let name = doc.node(field)?.name.ok_or(Error::Schema)?;
    let pointer = encode::scratch(owner, |e| pointer(doc, &[Component::Name(name)], e))?;
    let pointer = doc.import_json(owner, pointer)?;
    doc.rename(pointer, "pointer")?;
    let entry = doc.add(None, Value::Object)?;
    doc.append(original, entry)?;
    doc.set(entry, "protocol", Value::Text(protocol))?;
    doc.append(entry, pointer)?;
    doc.rename(field, "value")?;
    doc.append(entry, field)?;
    doc.bind_origin(entry, parent, carrier)
}
