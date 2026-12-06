// Source: prep-cook/cooker 546ca49d crates/ck-server/src/store/mod.rs. Changed: `config_diff`
// is ck-config's (lane L2); the cooldown records and their writer are ck-utils' `cooldown`
// (lane L2f).
//! Configuration and credential persistence.

pub mod config_store;
pub mod credential_store;
