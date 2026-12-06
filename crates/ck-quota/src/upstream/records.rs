// Source: prep-cook/cooker 546ca49d crates/ck-server/src/store/cooldown_store.rs
// (Record, Quota, LastError :8-63). The data only: the serde attributes, the Go time
// encoding and the SQLite `Writer` stay with persistence (task 9.1), which is not wired in
// slice 2.

use std::time::SystemTime;

/// Go `CooldownStateRecord`. An empty `model` is the credential-level record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Record {
    pub provider: String,
    pub auth_id: String,
    pub model: String,
    pub status: String,
    pub next_retry_after: Option<SystemTime>,
    pub reason: String,
    pub quota: Quota,
    pub last_error: Option<LastError>,
    pub updated_at: Option<SystemTime>,
}

/// Go `QuotaState` cooldown fields (`cooldownFieldsOf`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Quota {
    pub exceeded: bool,
    pub reason: String,
    pub next_recover_at: Option<SystemTime>,
    pub backoff_level: u32,
    pub observed_at: Option<SystemTime>,
    /// cooker only (`max-trusted-cooldown`): bounded windows spent, 0 for none.
    /// Written on every quota record cooker saves, so its presence marks a record
    /// whose deadline restores as it is. Go's decoder ignores it; records without it
    /// (Go's, or older) get the first bound.
    pub trust_windows: Option<u32>,
}

/// Go `Error`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LastError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub http_status: u32,
}
