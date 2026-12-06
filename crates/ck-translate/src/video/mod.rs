// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/video/mod.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::video`)
pub(crate) use ck_provider::codec::video::*;
pub use egress::JobEgress;

mod egress;

use ck_provider::codec::{self, Media, Operation, OwnedRequest, event::Identity, media::Registry};
use ck_stream::Writer;

/// Decode the normalized video operation and publish it to the shared request stream.
pub fn request(
    owner: &mut Writer,
    identity: Identity,
    action: Action,
    job: Option<&str>,
    body: &[u8],
    echo: Option<&[u8]>,
) -> codec::Result<OwnedRequest> {
    let mut decoder = Decoder::new(
        owner,
        Dialect::Xai,
        Phase::Request(action),
        job,
        body.len().max(1) as u64,
    )?;
    if !body.is_empty() {
        decoder.advance(owner, body)?;
    }
    let mut document = decoder.finish(owner)?.operation;
    if let Some(echo) = echo {
        document = with_originals(owner, &document, Dialect::OpenAi, echo)?;
    }
    let request = OwnedRequest {
        document,
        media: Registry::new(owner)?,
        operation: operation(action),
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

/// The shared dispatch operation represented by the video request action.
pub const fn operation(action: Action) -> Operation {
    Operation::Media(match action {
        Action::Create => Media::VideoCreate,
        Action::Edit => Media::VideoEdit,
        Action::Extend => Media::VideoExtend,
        Action::Retrieve => Media::VideoRetrieve,
        Action::Content => Media::VideoContent,
    })
}
