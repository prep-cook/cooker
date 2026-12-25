//! Refusals and Go time formatting.
use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use std::sync::Arc;
use std::time::SystemTime;

/// Why a credential operation did nothing. Plain data, as most of them end on a blocking
/// thread, which does not know the request that the answer names.
#[derive(Debug)]
pub(in crate::management::api) struct Refusal {
    pub(in crate::management::api) status: u16,
    pub(in crate::management::api) code: &'static str,
    pub(in crate::management::api) detail: String,
}

impl Refusal {
    pub(in crate::management::api) fn new(status: u16, code: &'static str, detail: impl Into<String>) -> Self {
        let detail = detail.into();
        Self { status, code, detail }
    }

    /// The request body or the document it would make is not valid.
    pub(super) fn invalid(detail: impl Into<String>) -> Self {
        Self::new(400, "invalid_credential", detail)
    }

    pub(in crate::management::api) fn missing() -> Self {
        Self::new(404, "not_found", "no such credential")
    }

    /// The document is not the one that the request names.
    pub(super) fn changed() -> Self {
        let detail = "the credential has changed since its document_hash was read";
        Self::new(412, "precondition_failed", detail)
    }

    /// Another writer holds the credential.
    pub(super) fn busy(detail: &str) -> Self {
        Self::new(409, "credential_busy", detail)
    }

    pub(super) fn store(detail: impl Into<String>) -> Self {
        Self::new(500, "store_failed", detail)
    }

    pub(in crate::management::api) fn answer(self, state: &Management) -> AdminError {
        AdminError::new(state, self.status, self.code, &self.detail)
    }
}

/// Runs work on the credential store off the async workers.
pub(in crate::management::api) async fn blocking<T: Send + 'static>(
    state: &Arc<Management>,
    work: impl FnOnce(&Management) -> Result<T, Refusal> + Send + 'static,
) -> Result<T, Refusal> {
    let held = state.clone();
    let done = state.work.clone().spawn_blocking(move || work(&held)).await;
    done.unwrap_or_else(|_| Err(Refusal::store("internal error")))
}

/// The time of an answer.
pub(in crate::management::api) fn now() -> String {
    go_time(chrono::Utc::now())
}

/// Go `time.Time` JSON: RFC 3339 with trailing fractional zeros removed.
pub(super) fn go_time<Tz: chrono::TimeZone>(t: chrono::DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let text = t.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let Some(dot) = text.find('.') else { return text };
    let end = text[dot..]
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .map_or(text.len(), |i| dot + i);
    let fraction = text[dot + 1..end].trim_end_matches('0');
    if fraction.is_empty() {
        format!("{}{}", &text[..dot], &text[end..])
    } else {
        format!("{}.{fraction}{}", &text[..dot], &text[end..])
    }
}

pub(super) fn local(t: SystemTime) -> String {
    go_time(chrono::DateTime::<chrono::Local>::from(t))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_time_trims_fraction_like_rfc3339nano() {
        use chrono::TimeZone;
        let t = chrono::Utc.timestamp_opt(1_700_000_000, 120_000_000).unwrap();
        assert_eq!(go_time(t), "2023-11-14T22:13:20.12Z");
        let t = chrono::Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        assert_eq!(go_time(t), "2023-11-14T22:13:20Z");
    }
}
