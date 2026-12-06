// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/responses/request.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::responses::request`)
pub(crate) use ck_provider::codec::responses::request::*;
use ck_provider::codec::{
    self, Capability, Error, Operation, RequestFence, RequestView, Result, ValidatedRequest,
    document::{Document, Name, Value},
    encode,
    event::{Emitter, Identity, Scope},
    media::Registry,
};
use ck_stream::Writer;
pub(super) use fields::write_echo;
use normalize::normalize;

mod fields;

mod input;

mod normalize;

mod validate;

pub struct Ingress {
    owner: u64,
    /// The wire input until `prepare` consumes the last of it; then only `document` remains.
    input: Option<input::Input>,
    document: Option<Document>,
    media: Registry,
    emitter: Emitter,
    reader: ck_stream::Reader,
    fence: RequestFence,
    operation: Operation,
    closed: bool,
}

impl Ingress {
    /// Hands over the document and media [`codec::RequestIngress::finish`] closed, and drops
    /// the parser state, so only the request the attempts read stays in memory.
    pub fn into_request(self) -> Result<codec::OwnedRequest> {
        Ok(codec::OwnedRequest {
            document: self.document.filter(|_| self.closed).ok_or(Error::Closed)?,
            media: self.media,
            operation: self.operation,
        })
    }

    pub fn new(
        owner: &mut Writer,
        store: &ck_stream::Store,
        identity: Identity,
        operation: Operation,
        limit: u64,
    ) -> Result<Self> {
        Ok(Self {
            owner: owner.id(),
            input: Some(input::Input::new(owner, limit)?),
            document: None,
            media: Registry::new(owner)?,
            emitter: Emitter::new(identity),
            reader: store.reader(owner.id(), 0)?,
            fence: RequestFence::default(),
            operation,
            closed: false,
        })
    }
    fn consume(&mut self, owner: &mut Writer, flush: bool) -> Result<()> {
        self.input.as_mut().ok_or(Error::Closed)?.consume(
            owner,
            &mut self.media,
            &mut self.emitter,
            &mut self.reader,
            self.operation,
            flush,
        )
    }
    fn prepare(&mut self, owner: &mut Writer) -> Result<()> {
        self.input.as_mut().ok_or(Error::Closed)?.pending.finish()?;
        self.consume(owner, true)?;
        // Release the wire scanner and node map before normalization grows the document, as
        // the Chat codec does after its last scan: nothing reads them past the last consume.
        let input = self.input.take().ok_or(Error::Closed)?;
        let published_media = input.published_media;
        let document = self.document.insert(input.into_document());
        self.media.validate_registrations(document, 0)?;
        normalize(document, owner, self.operation)?;
        self.media.relocate_ingress(document, 0)?;
        super::content::register(document, owner, &mut self.media)?;
        self.media.relocate_ingress(document, 0)?;
        // Parse the known Codex controls; the destination fence still authorizes them.
        validate::ingress(RequestView {
            document,
            media: &self.media,
            operation: self.operation,
        })?;
        bindings(document, owner)?;
        let root = document.root();
        publish_fields(
            document,
            root,
            &mut [None; 128],
            (0, &self.media),
            &mut self.emitter,
            owner,
            &mut self.reader,
        )?;
        for index in published_media..self.media.len() {
            codec::media::publish(
                document,
                self.media.at(index),
                &mut self.emitter,
                owner,
                Scope::default(),
            )?;
            self.media.retain(document, index, owner, &mut self.reader)?;
        }
        document.retire_scratch()
    }
}

impl codec::RequestIngress for Ingress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        self.input.as_ref()?.deadline()
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        ck_provider::boundary::enter(self.owner, owner, self.closed)?;
        let result = (|| {
            for chunk in bytes.chunks(8192) {
                self.input
                    .as_mut()
                    .ok_or(Error::Closed)?
                    .pending
                    .advance(owner, chunk)?;
                self.consume(owner, false)?;
            }
            if bytes.is_empty() {
                self.consume(owner, true)?;
            }
            Ok(())
        })();
        self.closed = result.is_err();
        ck_provider::boundary::reported(result, &mut self.emitter, owner, true)
    }
    fn finish<'a>(&'a mut self, owner: &mut Writer, destination: &impl Capability) -> Result<ValidatedRequest<'a>> {
        ck_provider::boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        let prepared = self.prepare(owner);
        ck_provider::boundary::reported(prepared, &mut self.emitter, owner, true)?;
        let view = RequestView {
            document: self.document.as_ref().ok_or(Error::Closed)?,
            media: &self.media,
            operation: self.operation,
        };
        crate::boundary::end_request(&mut self.fence, view, destination, &mut self.emitter, owner)
    }
}

fn bindings(doc: &mut Document, owner: &mut Writer) -> Result<()> {
    let x = doc.required(doc.root(), "x_ck")?;
    let lease = encode::scratch(owner, |e| {
        e.bytes(b"[")?;
        let mut first = true;
        for list in codec::provenance::bound_lists(doc, x)?.into_iter().flatten() {
            for entry in doc.children(list)? {
                if let Some((parent, _)) = doc.origin(entry)? {
                    if !first {
                        e.bytes(b",")?;
                    }
                    first = false;
                    codec::provenance::pointer(doc, parent, e)?;
                }
            }
        }
        e.bytes(b"]")
    })?;
    let pointers = doc.import_json(owner, lease)?;
    for list in codec::provenance::bound_lists(doc, x)?.into_iter().flatten() {
        let mut next = doc.node(list)?.first;
        while let Some(entry) = next {
            next = doc.node(entry)?.next;
            let Some((_, carrier)) = doc.origin(entry)? else {
                continue;
            };
            let binding = doc.node(pointers)?.first.ok_or(Error::Schema)?;
            doc.detach(pointers, binding)?;
            doc.rename(binding, "binding")?;
            doc.append(entry, binding)?;
            if let Some(carrier) = carrier {
                doc.set(entry, "carrier", Value::Text(carrier))?;
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Component {
    Name(Name),
    Index(u64),
}

fn publish_fields(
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
    publish_field(doc, node, &path[..depth], media, emitter, owner, reader)?;
    if media.get(doc, node)?.is_some() {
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

fn publish_field(
    doc: &mut Document,
    node: usize,
    path: &[Option<Component>],
    media: &Registry,
    emitter: &mut Emitter,
    owner: &mut Writer,
    reader: &mut ck_stream::Reader,
) -> Result<()> {
    if doc.published(node)? {
        return Ok(());
    }
    let registered = media.get(doc, node)?;
    let (record, spans) = emitter.emit_field(
        owner,
        |e| {
            e.bytes(b"\"")?;
            for part in path.iter().flatten() {
                e.bytes(b"/")?;
                match part {
                    Component::Index(i) => e.unsigned(*i)?,
                    Component::Name(name) => codec::provenance::write_pointer_segment(doc, *name, e)?,
                }
            }
            e.bytes(b"\"")
        },
        |e| codec::event::write_field_value(doc, node, registered, e),
    )?;
    let lease = codec::internal::committed(reader, record)?;
    // Binding a nameless object or array keeps no text of its record, neither a pointer name
    // nor a value, so adopting the record would only hold its lease until the request ends.
    let bound = doc.node(node)?;
    if bound.name.is_some() || !matches!(bound.value, Value::Object | Value::Array) {
        doc.bind_field(owner, node, lease, spans)?;
    }
    doc.mark_published(node);
    Ok(())
}
