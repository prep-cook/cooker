// The client side; the upstream side is in `ck_provider::codec::audio`.
pub use response::Egress;

use ck_provider::codec::{self, Media, Operation, OwnedRequest, event::Identity, media::Registry};
use ck_stream::Writer;

/// Decode the normalized speech request and publish the canonical document for retry.
pub fn request(owner: &mut Writer, identity: Identity, body: &[u8], limit: u64) -> codec::Result<OwnedRequest> {
    let mut decoder = codec::audio::Decoder::new(owner, limit)?;
    decoder.advance(owner, body)?;
    let request = OwnedRequest {
        document: decoder.finish(owner)?,
        media: Registry::new(owner)?,
        operation: Operation::Media(Media::Speech),
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

mod response;
pub mod transcription;
