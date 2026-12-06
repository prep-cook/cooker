// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/boundary.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::boundary`)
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
