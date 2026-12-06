// Source: prep-cook/cooker 546ca49d crates/ck-server/src/management/mod.rs (module list).
// `watching` and the rest of management are lane L10's.
//! Management: the API the config store's owner gate holds login results for.

pub mod api;
pub mod watching;

// Baseline management HTTP suites use this crate's test-only Runtime fixtures.
#[cfg(test)]
mod tests;
