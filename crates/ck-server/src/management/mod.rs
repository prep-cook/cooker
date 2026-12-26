//! Management: the API the config store's owner gate holds login results for.

pub mod api;
pub mod watching;

// Baseline management HTTP suites use this crate's test-only Runtime fixtures.
#[cfg(test)]
mod tests;
