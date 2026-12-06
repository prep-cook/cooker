// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/codec/chat/mod.rs (client side)
//! Chat Completions client side: request parsing into the internal format and response
//! rendering back to the client. The upstream encoding, response ingress and the grammar both
//! sides share are ck-provider `codec::chat`.
pub mod egress;
pub mod request;

/// Exact bytes of a native deferred Chat create or poll, including an empty 202.
pub fn deferred_response(
    owner: &ck_stream::Writer,
    identity: Option<ck_provider::codec::event::Identity>,
) -> crate::audio::Egress {
    crate::audio::Egress::of(owner, identity, "document")
}
