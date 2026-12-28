//! `access.api-keys`: the keys clients present, each with its optional off switch, expiry,
//! usage limit, models and request limits.

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde_yaml_ng::{Mapping, Value};

use crate::gostr::GoStr;
use crate::{ValidationPath, lookup};

/// One `access.api-keys` entry.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClientKey {
    /// The id of its resource, which every record of the key is filed by. A document read
    /// without its resources numbers its keys as an import does: `key-1`, `key-2`.
    pub id: String,
    /// The value a client presents, trimmed.
    pub key: String,
    pub disabled: bool,
    /// From this instant on the key is refused.
    pub expires_at: Option<DateTime<Utc>>,
    /// `None`: unlimited.
    pub limit: Option<KeyLimit>,
    /// The lowercased patterns of the models it may ask for (`wildcard`); `None`: every model.
    pub models: Option<Vec<String>>,
    /// How many requests of the key may be under way at once; `None`: any number.
    pub max_concurrent_requests: Option<u64>,
    /// How many requests of the key are admitted in any 60 seconds; `None`: any number.
    pub requests_per_minute: Option<u64>,
}

impl ClientKey {
    pub fn cost_limited(&self) -> bool {
        self.limit
            .is_some_and(|limit| matches!(limit.amount, LimitAmount::NanoUsd(_)))
    }
}

/// A key counts exactly one unit throughout a period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LimitAmount {
    Tokens(u64),
    NanoUsd(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyLimit {
    pub amount: LimitAmount,
    pub reset: Reset,
}

/// When the count of a limit starts anew.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reset {
    Never,
    Day,
    Week,
    Month,
}

// Do not derive Debug: key values never reach diagnostic output.
impl std::fmt::Debug for ClientKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientKey")
            .field("id", &self.id)
            .field("disabled", &self.disabled)
            .field("expires_at", &self.expires_at)
            .field("limit", &self.limit)
            .field("models", &self.models)
            .field("max_concurrent_requests", &self.max_concurrent_requests)
            .field("requests_per_minute", &self.requests_per_minute)
            .finish_non_exhaustive()
    }
}

/// `access.api-keys` of the decoded document. Blank plain entries are dropped; a value is
/// listed once, compared trimmed. Errors name positions, never a key.
pub(crate) fn client_keys(root: &Mapping) -> anyhow::Result<Vec<ClientKey>> {
    const LIST: &str = "access.api-keys must be a list of strings or mappings";
    let entries: &[Value] = match lookup(root, "access.api-keys") {
        None | Some(Value::Null) => &[],
        Some(Value::Sequence(entries)) => entries,
        Some(_) => bail!(LIST),
    };
    let mut out: Vec<ClientKey> = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for (i, entry) in entries.iter().enumerate() {
        let settings = entry.as_mapping();
        let key = match settings {
            Some(settings) => settings.get("key").and_then(Value::as_str).unwrap_or_default(),
            None => entry.as_str().context(LIST)?,
        }
        .trim();
        let at = if settings.is_some() { "/key" } else { "" };
        if key.is_empty() {
            if settings.is_none() {
                continue;
            }
            return Err(refused(i, at, "must not be empty"));
        }
        if placeholder(key) {
            return Err(refused(i, at, "is a placeholder; set a random key of your own"));
        }
        if let Some(j) = seen.insert(key, i) {
            return Err(refused(
                i,
                at,
                &format!("repeats access.api-keys[{j}]; list each key once"),
            ));
        }
        let mut read = ClientKey {
            id: format!("key-{}", out.len() + 1),
            key: key.to_owned(),
            disabled: false,
            expires_at: None,
            limit: None,
            models: None,
            max_concurrent_requests: None,
            requests_per_minute: None,
        };
        if let Some(settings) = settings {
            read.disabled = settings.get("disabled").is_some_and(on);
            read.expires_at = expiry(i, settings.get("expires-at"))?;
            read.limit = settings.get("limit").map(|limit| key_limit(i, limit)).transpose()?;
            read.models = settings.get("models").map(|models| patterns(i, models)).transpose()?;
            let number = |field: &str| Some(positive(i, &format!("/{field}"), Some(settings.get(field)?)));
            read.max_concurrent_requests = number("max-concurrent-requests").transpose()?;
            read.requests_per_minute = number("requests-per-minute").transpose()?;
        }
        out.push(read);
    }
    Ok(out)
}

/// Keys of a widely copied example configuration, which anyone can present.
pub(crate) fn placeholder(key: &str) -> bool {
    matches!(key.trim(), "your-api-key-1" | "your-api-key-2" | "your-api-key-3")
}

/// An error at `at` within entry `i`.
fn refused(i: usize, at: &str, problem: &str) -> anyhow::Error {
    let field = at.replace('/', ".");
    ValidationPath::at(
        anyhow::anyhow!("access.api-keys[{i}]{field} {problem}"),
        format!("/access/api-keys/{i}{at}"),
    )
}

/// The schema already refused what is no boolean.
fn on(value: &Value) -> bool {
    value.as_bool() == Some(true)
}

fn expiry(i: usize, value: Option<&Value>) -> anyhow::Result<Option<DateTime<Utc>>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    value
        .as_str()
        .and_then(|text| DateTime::parse_from_rfc3339(text.trim()).ok())
        .map(|at| Some(at.to_utc()))
        .ok_or_else(|| {
            refused(
                i,
                "/expires-at",
                "must be an RFC 3339 time with its offset, such as 2027-01-31T00:00:00Z",
            )
        })
}

fn positive(i: usize, at: &str, value: Option<&Value>) -> anyhow::Result<u64> {
    value
        .and_then(Value::as_u64)
        .filter(|&number| number > 0)
        .ok_or_else(|| refused(i, at, "must be a positive integer"))
}

/// The patterns of `models`. A list that allows nothing is refused: `disabled` turns a key off.
fn patterns(i: usize, models: &Value) -> anyhow::Result<Vec<String>> {
    let models = models
        .as_sequence()
        .filter(|models| !models.is_empty())
        .ok_or_else(|| refused(i, "/models", "must list at least one model"))?;
    (models.iter().enumerate())
        .map(|(n, model)| {
            let pattern = model.as_str().unwrap_or_default().trim().go_lower();
            if pattern.is_empty() {
                return Err(refused(i, &format!("/models/{n}"), "must be a model name or pattern"));
            }
            Ok(pattern)
        })
        .collect()
}

fn key_limit(i: usize, limit: &Value) -> anyhow::Result<KeyLimit> {
    let amount = match (limit.get("tokens"), limit.get("usd")) {
        (Some(_), Some(_)) => return Err(refused(i, "/limit/usd", "cannot be set with tokens")),
        (None, Some(value)) => {
            let usd = match value {
                Value::Number(n) => crate::model_prices::decimal(&n.to_string(), 1_000_000),
                _ => None,
            }
            .and_then(crate::model_prices::Decimal::positive_limit_nano_usd)
            .ok_or_else(|| {
                refused(
                    i,
                    "/limit/usd",
                    "must be above 0 and at most 1000000, with at most 6 decimal places",
                )
            })?;
            LimitAmount::NanoUsd(usd)
        }
        (tokens, None) => LimitAmount::Tokens(positive(i, "/limit/tokens", tokens)?),
    };
    let reset = match limit.get("reset").and_then(Value::as_str) {
        Some("never") => Reset::Never,
        Some("day") => Reset::Day,
        Some("week") => Reset::Week,
        Some("month") => Reset::Month,
        _ => return Err(refused(i, "/limit/reset", "must be never, day, week or month")),
    };
    Ok(KeyLimit { amount, reset })
}
