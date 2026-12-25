// The client side; the upstream side is in `ck_provider::codec::search`.
pub(crate) use ck_provider::codec::search::*;
pub use response::ResultEgress;

use ck_provider::codec::{Operation, OwnedRequest, Result, event::Identity, media::Registry};
use ck_stream::Writer;

/// Go reads at most 16 MiB of a search request body (`io.LimitReader`).
const MAX_BODY: u64 = 16 << 20;

/// Decodes one search request and publishes its request records, from which a later
/// attempt rebuilds it.
pub fn request(owner: &mut Writer, identity: Identity, body: &[u8]) -> Result<OwnedRequest> {
    let mut decoder = Decoder::new(owner, Phase::Request, MAX_BODY)?;
    decoder.advance(owner, body)?;
    let request = OwnedRequest {
        document: decoder.finish(owner)?,
        media: Registry::new(owner)?,
        operation: Operation::AlphaSearch,
    };
    crate::request_records::publish(owner, identity, request.view())?;
    Ok(request)
}

mod response;
