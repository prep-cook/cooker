// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/images/mod.rs (client side; the
// upstream side and the grammar both sides share stay in `ck_provider::codec::images`)
pub use ck_provider::codec::images::Mode;
pub(crate) use ck_provider::codec::images::*;
pub use request_form::from_form;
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

/// Decode the transport form in a scratch stream. Publish only the normalized image
/// document, so retries never read transport records from the canonical request stream.
pub fn multipart_edit(
    owner: &mut Writer,
    store: &ck_stream::Store,
    identity: Identity,
    content_type: &str,
    body: &[u8],
) -> codec::Result<OwnedRequest> {
    use crate::multipart::{Boundary, Ingress, Limits};
    use codec::{ClientCapability, RequestIngress};

    let operation = Operation::Media(Media::ImageEdit);
    let mut scratch = store.create()?;
    let document = (|| {
        let boundary = Boundary::new(&mut scratch, content_type)?;
        let limits = Limits {
            body_bytes: body.len() as u64,
            part_bytes: body.len() as u64,
            parts: 64,
        };
        let mut ingress = Ingress::new(&mut scratch, store, identity, operation, &boundary, limits)?;
        ingress.advance(&mut scratch, body)?;
        let form = ingress.finish(&mut scratch, &ClientCapability)?;
        request_form::map_form(owner, form.view())
    })();
    scratch.finish(ck_stream::Terminal::Gone);
    let request = OwnedRequest {
        document: document?,
        media: Registry::new(owner)?,
        operation,
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

mod request_form;

mod response_egress;
