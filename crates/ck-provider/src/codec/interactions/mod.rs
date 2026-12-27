//! The Gemini Interactions upstream codec (`{base}/v1beta/interactions`): the internal request
//! encoded as an Interactions request, and Interactions responses and events decoded to the
//! canonical stream. Devin and `gemini-interactions` use it.
//!
//! `ck-translate/tests/interactions_codec.rs` checks the request and response fields
//! against recordings for Chat, Responses, Claude and Gemini clients.
//! The client side (`/v1beta/interactions`) stays refused.

pub mod request;
pub mod response;
pub(crate) mod tools;
