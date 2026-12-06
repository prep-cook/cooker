//! Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/history/expand.rs.
//! Publish a complete client document as canonical request records.

use ck_provider::codec::{
    ClientCapability, Error, RequestFence, RequestView, Result,
    document::{Document, Name, Value},
    encode::Encoder,
    event::{Emitter, Identity, Kind, Scope, write_field_value},
    provenance,
};
use ck_stream::Writer;

/// One path component of a published field.
#[derive(Clone, Copy)]
enum Component {
    Name(Name),
    Index(u64),
}

/// Publishes `doc` as request records: start, one field per node in document order, end and
/// `done`. The client fence closes the view, as at ingress (contract G8).
pub(crate) fn publish(target: &mut Writer, identity: Identity, view: RequestView<'_>) -> Result<()> {
    let doc = view.document;
    let mut emitter = Emitter::new(identity);
    emitter.request_start(target, view)?;
    let mut path = Vec::new();
    fields(target, &mut emitter, doc, doc.root(), &mut path)?;
    let ready = RequestFence::default().end(view, &ClientCapability)?;
    emitter.request_end(target, &ready)?;
    emitter.emit(target, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
    Ok(())
}

fn fields(
    target: &mut Writer,
    emitter: &mut Emitter,
    doc: &Document,
    node: usize,
    path: &mut Vec<Component>,
) -> Result<()> {
    if path.len() == 128 {
        return Err(Error::Limit);
    }
    emitter.emit_field(
        target,
        |e| pointer(doc, path, e),
        |e| write_field_value(doc, node, None, e),
    )?;
    let array = matches!(doc.node(node)?.value, Value::Array);
    for (index, child) in doc.children(node)?.enumerate() {
        path.push(if array {
            Component::Index(index as u64)
        } else {
            Component::Name(doc.node(child)?.name.ok_or(Error::Schema)?)
        });
        fields(target, emitter, doc, child, path)?;
        path.pop();
    }
    Ok(())
}

fn pointer(doc: &Document, path: &[Component], e: &mut Encoder<'_, '_>) -> Result<()> {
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
