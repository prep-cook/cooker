// The client side; the upstream side and the grammar both sides share are in `ck_provider::boundary`.
pub(crate) use ck_provider::boundary::*;
use ck_provider::codec::{
    Capability, RequestFence, RequestView, Result, ValidatedRequest,
    document::Document,
    encode::Encoder,
    event::{Emitter, Kind, Scope},
};
use ck_stream::Writer;

pub(crate) fn end_request<'a>(
    fence: &mut RequestFence,
    view: RequestView<'a>,
    destination: &impl Capability,
    emitter: &mut Emitter,
    owner: &mut Writer,
) -> Result<ValidatedRequest<'a>> {
    let ready = match fence.end(view, destination) {
        Ok(ready) => ready,
        Err(error) => {
            failure(emitter, owner, true)?;
            return Err(error);
        }
    };
    emitter.request_end(owner, &ready)?;
    emitter.emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
    Ok(ready)
}

pub(crate) fn error_status(kind: Kind, doc: &ck_provider::codec::document::Document) -> Result<u16> {
    if kind == Kind::Cancelled {
        return Ok(499);
    }
    match doc.member(doc.root(), "status")? {
        Some(n) => u16::try_from(doc.unsigned(n)?).map_err(|_| ck_provider::codec::Error::Schema),
        None => Ok(502),
    }
}

/// Only the fields the provider boundary cleared for client delivery.
pub(crate) struct ClientError<'a> {
    doc: &'a Document,
    node: Option<usize>,
}

impl<'a> ClientError<'a> {
    pub(crate) fn new(doc: &'a Document) -> Result<Self> {
        let node = match doc.member(doc.root(), "reported_error")? {
            Some(reported) => doc.member(reported, "client")?,
            None => None,
        };
        Ok(Self { doc, node })
    }

    pub(crate) fn present(&self) -> bool {
        self.node.is_some()
    }

    pub(crate) fn field(&self, key: &str) -> Result<Option<usize>> {
        self.node.map_or(Ok(None), |node| self.doc.member(node, key))
    }

    pub(crate) fn status(&self, fallback: u16) -> Result<u16> {
        match self.field("status")? {
            Some(node) => u16::try_from(self.doc.unsigned(node)?).map_err(|_| ck_provider::codec::Error::Schema),
            None => Ok(fallback),
        }
    }

    pub(crate) fn write(&self, key: &str, e: &mut Encoder<'_, '_>, fallback: &str) -> Result<()> {
        match self.field(key)? {
            Some(node) => self.doc.write(node, e),
            None => e.string(fallback),
        }
    }

    pub(crate) fn param(&self, e: &mut Encoder<'_, '_>) -> Result<()> {
        match self.field("param")? {
            Some(node) => self.doc.write(node, e),
            None => e.bytes(b"null"),
        }
    }
}
