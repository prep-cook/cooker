use crate::request_records::{Component, Trail, publish_field, publish_fields};
// The client side; the upstream side and the grammar both sides share are in `ck_provider::codec::responses::request`.
pub(crate) use ck_provider::codec::responses::request::*;
use ck_provider::codec::{
    self, Capability, Error, Operation, RequestFence, RequestView, Result, ValidatedRequest,
    document::{Document, Name, Value},
    event::{Emitter, Identity, Scope},
    media::Registry,
};
use ck_stream::Writer;
pub(super) use fields::write_echo;
use normalize::normalize;
pub(super) use normalize::normalize_history;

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
        codec::provenance::bindings(document, owner)?;
        let root = document.root();
        publish_fields(
            document,
            root,
            &mut Trail::new(),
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
