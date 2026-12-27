// The client side; the upstream side and the grammar both sides share are in `ck_provider::codec::images`.
pub use ck_provider::codec::images::Mode;
pub(crate) use ck_provider::codec::images::*;
pub use response_egress::{Delivery, Dropped, Egress, Format};

use ck_provider::codec::{self, Media, Operation, OwnedRequest, event::Identity, media::Registry};
use ck_stream::Writer;

/// Decode the baseline Images JSON request and publish it for shared attempt replay.
pub fn request(owner: &mut Writer, identity: Identity, mode: Mode, body: &[u8]) -> codec::Result<OwnedRequest> {
    let mut decoder = Decoder::new(owner, mode, body.len().max(1) as u64).map_err(|failure| failure.error)?;
    decoder.advance(owner, body).map_err(|failure| failure.error)?;
    let request = OwnedRequest {
        document: decoder.finish(owner).map_err(|failure| failure.error)?,
        media: Registry::new(owner)?,
        operation: Operation::Media(match mode {
            Mode::Generate => Media::ImageGenerate,
            Mode::Edit => Media::ImageEdit,
        }),
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

/// Publish the existing deferred image poll document for the shared request fence.
pub fn retrieve(owner: &mut Writer, identity: Identity, job: &str) -> codec::Result<OwnedRequest> {
    let request = OwnedRequest {
        document: codec::images::retrieve(owner, job).map_err(|failure| failure.error)?,
        media: Registry::new(owner)?,
        operation: Operation::Media(Media::ImageRetrieve),
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

/// Publish the normalized edit, never the transport headers or file parts themselves.
pub fn multipart_edit(
    owner: &mut Writer,
    identity: Identity,
    parts: &[ck_provider::multipart::Part],
) -> codec::Result<OwnedRequest> {
    let request = OwnedRequest {
        document: request_form::map_form(owner, parts)?,
        media: Registry::new(owner)?,
        operation: Operation::Media(Media::ImageEdit),
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

mod request_form;

mod response_egress;
