// Source: prep-cook/cooker 546ca49d crates/ck-server/src/lib.rs (module list, the `Runtime`
// re-export and `MAX_REQUEST_BYTES`; the route table is `routes`). In progress: the modules
// migrated so far.
//! HTTP surface: routes and client-key auth over an axum-independent [`runtime`].

mod aistudio_relay;
mod flow;
pub mod http;
pub mod inference;
mod log;
pub mod management;
pub mod net;
pub mod observability;
mod realtime;
mod routes;
pub mod runtime;
pub mod store;
#[cfg(test)]
mod testing;

pub use routes::{app, router};
pub use runtime::state::Runtime;

/// Ceiling for non-Anthropic client routes.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

#[cfg(feature = "testing")]
#[doc(hidden)]
pub use realtime::fixture::realtime_test_runtime;
