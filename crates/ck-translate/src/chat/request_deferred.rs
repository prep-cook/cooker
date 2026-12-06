//! Client input for deferred Chat create and retrieve. The body only enters task dispatch
//! after the normal request fence. The create's upstream uses the original client bytes.
use super::*;
use ck_provider::codec::{Media, OwnedRequest, document::pending::Pending};

pub struct Ingress {
    owner: u64,
    input: Pending,
    media: Registry,
    operation: Operation,
    emitter: Emitter,
    reader: ck_stream::Reader,
    closed: bool,
    accepted: bool,
}

impl Ingress {
    pub fn new(
        owner: &mut Writer,
        store: &ck_stream::Store,
        identity: Identity,
        operation: Operation,
        limit: u64,
    ) -> Result<Self> {
        if !matches!(
            operation,
            Operation::Media(Media::ChatDeferredCreate | Media::ChatDeferredRetrieve)
        ) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            owner: owner.id(),
            input: Pending::new(owner, limit)?,
            media: Registry::new(owner)?,
            operation,
            emitter: Emitter::new(identity),
            // Keep the same trusted request.field bindings as the ordinary Chat ingress.
            reader: store.reader(owner.id(), 0)?,
            closed: false,
            accepted: false,
        })
    }

    pub fn into_request(self) -> Option<OwnedRequest> {
        self.accepted.then_some(OwnedRequest {
            document: self.input.document,
            media: self.media,
            operation: self.operation,
        })
    }
}

impl codec::RequestIngress for Ingress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        None
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        ck_provider::boundary::enter(self.owner, owner, self.closed)?;
        if let Err(error) = self.input.advance(owner, bytes) {
            self.closed = true;
            ck_provider::codec::chat::failure(&mut self.emitter, owner, "client")?;
            return Err(error);
        }
        Ok(())
    }

    fn finish<'a>(&'a mut self, owner: &mut Writer, destination: &impl Capability) -> Result<ValidatedRequest<'a>> {
        ck_provider::boundary::enter(self.owner, owner, self.closed)?;
        self.closed = true;
        self.input.finish()?;
        let doc = &mut self.input.document;
        initialize(doc, self.operation)?;
        let view = RequestView {
            document: doc,
            media: &self.media,
            operation: self.operation,
        };
        let start = self.emitter.request_start(owner, view)?;
        drop(codec::internal::committed(&mut self.reader, start)?);
        let mut node = doc.node(doc.root())?.first;
        while let Some(child) = node {
            node = doc.node(child)?.next;
            let mut path = [None; 128];
            path[0] = Some(Component::Name(doc.node(child)?.name.ok_or(Error::Schema)?));
            fields(
                doc,
                &self.media,
                child,
                (&mut path, 1),
                &mut self.emitter,
                owner,
                &mut self.reader,
            )?;
        }
        doc.retire_scratch()?;
        let ready = RequestFence::default().end(
            RequestView {
                document: doc,
                media: &self.media,
                operation: self.operation,
            },
            destination,
        )?;
        self.emitter.request_end(owner, &ready)?;
        self.emitter
            .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
        self.accepted = true;
        Ok(ready)
    }
}
