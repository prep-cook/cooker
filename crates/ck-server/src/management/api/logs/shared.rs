//! What the log handlers share.
use crate::management::api::Management;

pub(super) type IoResult<T> = std::io::Result<T>;

/// Why a log operation was refused: the status, the code of the catalog, what happened.
#[derive(Debug)]
pub(crate) struct Refusal(pub(crate) u16, pub(crate) &'static str, pub(crate) String);

impl Refusal {
    pub(super) fn logging_disabled() -> Self {
        Self(400, "logging_disabled", "logging to file disabled".into())
    }

    pub(crate) fn query(detail: &str) -> Self {
        Self(400, "invalid_query", detail.into())
    }

    pub(crate) fn path(detail: &str) -> Self {
        Self(400, "invalid_path", detail.into())
    }

    pub(super) fn missing(detail: &str) -> Self {
        Self(404, "not_found", detail.into())
    }

    pub(super) fn not_kept() -> Self {
        let detail = "request records are not kept on this server: they are only kept when \
                      the observation directory /data/observations exists and is usable";
        Self(404, "records_not_kept", detail.into())
    }

    pub(super) fn failed(detail: impl Into<String>) -> Self {
        Self(500, "log_failed", detail.into())
    }
}

/// The zone log line timestamps are read in: Go's `time.Local` when `None`.
pub(crate) type Zone = Option<chrono::FixedOffset>;

pub(super) fn not_found(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}

pub(super) fn setting(state: &Management, key: &str) -> bool {
    let cfg = state.rt.config();
    cfg.document
        .get("observability")
        .and_then(|o| o.get("logs"))
        .and_then(|l| l.get(key))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false)
}
