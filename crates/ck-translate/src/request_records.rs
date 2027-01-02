//! Publish a complete client document as canonical request records.

use ck_provider::codec::{
    ClientCapability, Error, Operation, RequestFence, RequestView, Result,
    document::{Document, Name, Value},
    encode::{self, Encoder},
    event::{Emitter, Identity, Kind, Scope, write_field_value},
    media::{self, Registry},
    provenance::{self, Tail},
};
use ck_stream::Writer;

/// One path component of a published field.
#[derive(Clone, Copy)]
pub(crate) enum Component {
    Name(Name),
    Index(u64),
}

/// The longest encoded start of a pointer kept while the nodes below it are published. A longer
/// one is encoded again for each of them, so that a long name is never copied to the heap.
const PREFIX_BYTES: usize = 256;

/// The components down to the node being published, and the first `covered` of them encoded
/// once, so that a node's pointer copies its ancestors' segments instead of encoding them.
pub(crate) struct Trail {
    pub(crate) components: [Option<Component>; 128],
    prefix: Vec<u8>,
    covered: usize,
}

impl Trail {
    pub(crate) fn new() -> Self {
        Self {
            components: [None; 128],
            prefix: Vec::new(),
            covered: 0,
        }
    }

    /// The path to the node at `depth`, as [`publish_field`] takes it.
    fn at(&self, depth: usize) -> (&[u8], &[Option<Component>]) {
        (&self.prefix, &self.components[self.covered..depth])
    }

    /// Adds the segment of the node at `depth` to the prefix, if the prefix reaches that node
    /// and stays short.
    fn keep(&mut self, doc: &Document, depth: usize) -> Result<()> {
        if self.covered + 1 != depth {
            return Ok(());
        }
        let component = self.components[self.covered];
        let room = PREFIX_BYTES - self.prefix.len();
        let segment = encode::owned(
            |e| segments(doc, component.iter(), e).map(drop),
            |length| length <= room,
        )?;
        if let Some(segment) = segment {
            self.prefix.extend_from_slice(&segment);
            self.covered = depth;
        }
        Ok(())
    }
}

/// Publishes `doc` as request records: start, one field per node in document order, end and
/// `done`. The client fence closes the view, as at ingress.
pub(crate) fn publish(target: &mut Writer, identity: Identity, view: RequestView<'_>) -> Result<()> {
    let mut emitter = Emitter::new(identity);
    emitter.request_start(target, view)?;
    publish_document(target, &mut emitter, view)
}

/// Publish the fields after any registered media have been written to the same stream.
pub(crate) fn publish_document(target: &mut Writer, emitter: &mut Emitter, view: RequestView<'_>) -> Result<()> {
    let mut path = Vec::new();
    // Oversized text fields follow the IDs of any binary payloads already published.
    let mut next_media = view.media.len() as u64;
    fields(target, emitter, view, view.document.root(), &mut path, &mut next_media)?;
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
            |e| pointer(doc, b"", path.iter(), e),
            |e| write_field_value(doc, node, registered, e),
        )
    };
    if !view.media.is_empty()
        && let Some(registered) = view.media.get(doc, node)?
    {
        emit(target, emitter, Some(registered))?;
        return Ok(());
    }
    // Large search results travel as bounded text records even when a whole field
    // would fit the event limit. Other strings only need splitting after a failed
    // reservation, which commits nothing.
    if let Value::String(data) = doc.node(node)?.value
        && matches!(
            view.operation,
            Operation::Generate | Operation::Compact | Operation::CountTokens
        )
    {
        let search = data.span.len() > ck_provider::codec::DATA_CHUNK_BYTES as u64 && search_payload(doc, path)?;
        if !search {
            match emit(target, emitter, None) {
                Err(Error::Storage(ck_stream::Error::InvalidRecord)) => {}
                result => return result.map(drop),
            }
        }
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
        return emit(target, emitter, Some(text)).map(drop);
    }
    emit(target, emitter, None)?;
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

fn search_payload(doc: &Document, path: &[Component]) -> Result<bool> {
    use Component::{Index, Name};
    let [Name(x), Name(list), Index(_), Name(key), ..] = path else {
        return Ok(false);
    };
    Ok(doc.name_is(*x, "x_ck")? && doc.name_is(*list, "replay")? && doc.name_is(*key, "search_blocks")?)
}

/// Writes the pointer string that holds `prefix`, segments already encoded, and then `path`.
/// Returns the member name `path` ends in, if it ends in one.
pub(crate) fn pointer<'a>(
    doc: &Document,
    prefix: &[u8],
    path: impl IntoIterator<Item = &'a Component>,
    e: &mut Encoder<'_, '_>,
) -> Result<Option<Tail>> {
    e.bytes(b"\"")?;
    e.bytes(prefix)?;
    let tail = segments(doc, path, e)?;
    e.bytes(b"\"")?;
    Ok(tail)
}

fn segments<'a>(
    doc: &Document,
    path: impl IntoIterator<Item = &'a Component>,
    e: &mut Encoder<'_, '_>,
) -> Result<Option<Tail>> {
    let mut tail = None;
    for component in path {
        e.bytes(b"/")?;
        tail = match *component {
            Component::Index(index) => {
                e.unsigned(index)?;
                None
            }
            Component::Name(name) => Some(provenance::write_pointer_segment(doc, name, e)?),
        };
    }
    Ok(tail)
}

pub(crate) fn publish_fields(
    doc: &mut Document,
    node: usize,
    trail: &mut Trail,
    (depth, media): (usize, &Registry),
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<()> {
    if depth == trail.components.len() {
        return Err(Error::Limit);
    }
    if publish_field(doc, node, trail.at(depth), media, emitter, owner, reader)? {
        return Ok(());
    }
    let mut next = doc.node(node)?.first;
    let array = matches!(doc.node(node)?.value, Value::Array);
    let mut index = 0;
    let (length, covered) = (trail.prefix.len(), trail.covered);
    if next.is_some() {
        trail.keep(doc, depth)?;
    }
    while let Some(child) = next {
        next = doc.node(child)?.next;
        trail.components[depth] = Some(if array {
            Component::Index(index)
        } else {
            Component::Name(doc.node(child)?.name.ok_or(Error::Schema)?)
        });
        publish_fields(doc, child, trail, (depth + 1, media), emitter, owner, reader)?;
        index += 1;
    }
    trail.prefix.truncate(length);
    trail.covered = covered;
    Ok(())
}

/// Returns whether this node represents a media payload rather than a subtree.
pub(crate) fn publish_field(
    doc: &mut Document,
    node: usize,
    (prefix, path): (&[u8], &[Option<Component>]),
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
        |e| pointer(doc, prefix, path.iter().flatten(), e),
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
    let pointer = encode::scratch(owner, |e| pointer(doc, b"", &[Component::Name(name)], e).map(drop))?;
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
