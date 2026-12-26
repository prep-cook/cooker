//! `access.api-keys`: the keys clients present, each with its optional off switch, expiry and
//! token limit.

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use serde_yaml_ng::{Mapping, Value};

use crate::{ValidationPath, go_bool, lookup};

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
    pub limit: Option<TokenLimit>,
}

/// How many input and output tokens a key may use before its count starts anew.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TokenLimit {
    pub tokens: u64,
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
        };
        if let Some(settings) = settings {
            read.disabled = settings.get("disabled").is_some_and(on);
            read.expires_at = expiry(i, settings.get("expires-at"))?;
            read.limit = settings.get("limit").map(|limit| token_limit(i, limit)).transpose()?;
        }
        out.push(read);
    }
    Ok(out)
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
    value.as_bool().or_else(|| go_bool(value.as_str()?)).unwrap_or(false)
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

fn token_limit(i: usize, limit: &Value) -> anyhow::Result<TokenLimit> {
    let tokens = limit
        .get("tokens")
        .and_then(Value::as_u64)
        .filter(|&tokens| tokens > 0)
        .ok_or_else(|| refused(i, "/limit/tokens", "must be a positive integer"))?;
    let reset = match limit.get("reset").and_then(Value::as_str) {
        Some("never") => Reset::Never,
        Some("day") => Reset::Day,
        Some("week") => Reset::Week,
        Some("month") => Reset::Month,
        _ => return Err(refused(i, "/limit/reset", "must be never, day, week or month")),
    };
    Ok(TokenLimit { tokens, reset })
}
