//! Cooldown records as `routing.cooldown.save-cooldown-status` saves them.

use std::time::{Duration, SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

/// One live cooldown. An empty `model` is the whole credential's.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default)]
    pub auth_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    /// Keep the rule's decision rather than rematching the error against later rules.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub forced: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub model_unsupported: bool,
    /// A short rate limit and a challenge also set `quota.exceeded` but cannot authorize payment.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub quota_exhausted: bool,
    #[serde(default, with = "rfc3339")]
    pub next_retry_after: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default)]
    pub quota: Quota,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<LastError>,
    #[serde(default, with = "rfc3339")]
    pub updated_at: Option<SystemTime>,
}

/// The quota state of a cooldown; the default for one that is no quota.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Quota {
    #[serde(default)]
    pub exceeded: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    /// The reset the upstream stated; later than the retry when `max-trusted-cooldown` cut it.
    #[serde(default, with = "rfc3339")]
    pub next_recover_at: Option<SystemTime>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub backoff_level: u32,
    /// Bounded windows (`max-trusted-cooldown`) spent.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub trust_windows: u32,
}

/// The failure behind a cooldown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LastError {
    #[serde(default)]
    pub message: String,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub http_status: u32,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// RFC 3339 with trimmed nanoseconds; no time is `0001-01-01T00:00:00Z`.
mod rfc3339 {
    use super::*;

    const ZERO: &str = "0001-01-01T00:00:00Z";

    pub fn serialize<S: serde::Serializer>(t: &Option<SystemTime>, s: S) -> Result<S::Ok, S::Error> {
        let Some(t) = t else {
            return s.serialize_str(ZERO);
        };
        let text = DateTime::<Utc>::from(*t).to_rfc3339_opts(SecondsFormat::Nanos, true);
        let (head, _) = text.split_once('Z').unwrap_or((&text, ""));
        let head = head.trim_end_matches('0').trim_end_matches('.');
        s.serialize_str(&format!("{head}Z"))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<SystemTime>, D::Error> {
        let raw = Option::<String>::deserialize(d)?.unwrap_or_default();
        if raw.is_empty() {
            return Ok(None);
        }
        let parsed = DateTime::parse_from_rfc3339(&raw).map_err(serde::de::Error::custom)?;
        // Anything before the epoch means "no time".
        Ok(u64::try_from(parsed.timestamp())
            .ok()
            .map(|secs| SystemTime::UNIX_EPOCH + Duration::new(secs, parsed.timestamp_subsec_nanos())))
    }
}
