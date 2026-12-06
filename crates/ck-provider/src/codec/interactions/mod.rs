//! The Gemini Interactions upstream codec (`{base}/v1beta/interactions`): the internal request
//! encoded as an Interactions request, and Interactions responses and events decoded to the
//! canonical stream. Devin and `gemini-interactions` use it.
//!
//! New in cooker-next (pairs-audit §5.3; design §3 2026-11-20 “去掉旧执行臂”). The behaviour
//! specification is the old execution arm's Interactions pairs at 546ca49d:
//! `ck-translate/src/{openai_interactions,openai_interactions_response,interactions_claude,
//! gemini_interactions,gemini_interactions_response}.rs` (CLIProxyAPI translators), judged by
//! semantic equivalence against their recorded goldens (`ck-translate/tests/interactions_codec.rs`).
//! The client side (`/v1beta/interactions`) stays refused, as at the baseline.

pub mod request;
pub mod response;
pub(crate) mod tools;
