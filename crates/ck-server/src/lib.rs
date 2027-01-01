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
mod reported_quota;
mod routes;
pub mod runtime;
pub mod store;
#[cfg(test)]
mod testing;

#[cfg(test)]
pub(crate) use routes::app;
pub use routes::{http_service, router};
pub use runtime::registry_overlay::install_registry;
pub use runtime::state::Runtime;

/// Ceiling for non-Anthropic client routes.
pub const MAX_REQUEST_BYTES: usize = 64 * 1024 * 1024;

#[cfg(feature = "testing")]
#[doc(hidden)]
pub use realtime::fixture::realtime_test_runtime;
