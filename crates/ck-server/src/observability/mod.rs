// Source: prep-cook/cooker 546ca49d crates/ck-server/src/observability/mod.rs, with `api`,
// `logging` and `usage`; `request_logging` (with `request_logging_spool`, which needs its
// `trim`), `usage_record` and `error_events` follow in lane L3b, `pprof` in lane L10;
// `usage_snapshot` lives in ck-provider (map V11).
//! Request identity, access and request logging, usage records.

pub mod api;
// Projections outside the covered Chat path remain inactive.
#[allow(dead_code)]
pub(crate) mod capture;
pub mod logging;
pub mod usage;
pub(crate) mod usage_record;
