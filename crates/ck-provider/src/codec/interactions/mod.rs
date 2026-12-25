//! The Gemini Interactions upstream codec (`{base}/v1beta/interactions`): the internal request
//! encoded as an Interactions request, and Interactions responses and events decoded to the
//! canonical stream. Devin and `gemini-interactions` use it.
//!
//! The behaviour specification is the Interactions pairs `openai_interactions`,
//! `openai_interactions_response`, `interactions_claude`, `gemini_interactions` and
//! `gemini_interactions_response` (CLIProxyAPI translators), judged by semantic equivalence
//! against their recorded goldens (`ck-translate/tests/interactions_codec.rs`).
//! The client side (`/v1beta/interactions`) stays refused.

pub mod request;
pub mod response;
pub(crate) mod tools;
