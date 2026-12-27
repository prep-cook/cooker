// The client side; the upstream side and the grammar both sides share are in `ck_provider::boundary`.
pub(crate) use ck_provider::boundary::*;
use ck_provider::codec::{
    Capability, RequestFence, RequestView, Result, ValidatedRequest,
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
