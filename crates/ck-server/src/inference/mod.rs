// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/mod.rs (in progress: the
// modules migrated so far).
//! Inference routes: the shared attempt vocabulary, protocol error shapes and error-text
//! sanitizing.

pub(crate) mod claude;
mod codex_models;
pub mod dispatch;
pub mod errors;
pub mod gemini;
pub(crate) mod images;
pub mod keepalive;
pub(crate) mod model_router;
pub(crate) mod models;
pub(crate) mod openai;
pub(crate) mod responses_state;
pub(crate) mod sanitize;
pub(crate) mod speech;
pub(crate) mod videos;
