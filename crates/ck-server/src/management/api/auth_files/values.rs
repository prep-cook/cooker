//! Go-compatible parsing of metadata values and token expiry.
use ck_provider::credential::Credential;
use serde_json::{Map, Value};
use std::time::SystemTime;

pub(super) fn meta_str<'a>(c: &'a Credential, key: &str) -> Option<&'a str> {
    c.metadata.get(key).and_then(Value::as_str)
}

pub(in crate::management::api) fn jwt_claims(token: &str) -> Option<Value> {
    use base64::Engine;
    let parts: Vec<&str> = token.trim().split('.').collect();
    if parts.len() != 3 {
        return None;
    }
    let payload = parts[1].trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Go `parseTimeValue`; `None` also past the last date a calendar type holds, which the
/// callers that format the time would panic on.
pub(super) fn parse_time(v: &Value) -> Option<SystemTime> {
    let unix = |n: i64| -> Option<SystemTime> {
        // normaliseUnix: millisecond values are scaled down.
        let secs = if n > 1_000_000_000_000 { n / 1000 } else { n };
        chrono::DateTime::from_timestamp(secs.max(0), 0).map(SystemTime::from)
    };
    match v {
        Value::String(s) => {
            let s = s.trim();
            if s.is_empty() {
                return None;
            }
            if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
                return Some(t.into());
            }
            for layout in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%d %H:%M"] {
                if let Ok(t) = chrono::NaiveDateTime::parse_from_str(s, layout) {
                    return Some(t.and_utc().into());
                }
            }
            s.parse::<i64>().ok().and_then(unix)
        }
        Value::Number(n) => n.as_f64().and_then(|f| unix(f as i64)),
        _ => None,
    }
}

/// Go `Auth.AccessTokenExpirationTime`: JWT `exp`, then the expiry metadata keys.
pub(super) fn access_token_expiry(c: &Credential) -> Option<SystemTime> {
    let token = meta_str(c, "access_token")
        .or_else(|| meta_str(c, "accessToken"))
        .or_else(|| c.metadata.get("token")?.get("access_token")?.as_str())
        .filter(|t| !t.trim().is_empty())?;
    if let Some(exp) = jwt_claims(token).and_then(|claims| claims.get("exp").and_then(parse_time)) {
        return Some(exp);
    }
    expiry_from(&c.metadata)
}

/// Go `Auth.SIWCExpirationTime` over the `siwc` section: its expiry fields, then its
/// access token's JWT `exp`.
pub(in crate::management::api) fn siwc_expiry(section: &Map<String, Value>) -> Option<SystemTime> {
    expiry_from(section).or_else(|| {
        let token = section.get("access_token")?.as_str().filter(|t| !t.trim().is_empty())?;
        jwt_claims(token)?.get("exp").and_then(parse_time)
    })
}

/// Go `strconv.ParseBool`.
pub(in crate::management::api) fn go_parse_bool(s: &str) -> Option<bool> {
    match s {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

fn expiry_from(meta: &Map<String, Value>) -> Option<SystemTime> {
    for key in ["expired", "expire", "expires_at", "expiresAt", "expiry", "expires"] {
        if let Some(t) = meta.get(key).and_then(parse_time) {
            return Some(t);
        }
    }
    let seconds = ["expires_in", "expiresIn"]
        .iter()
        .find_map(|k| meta.get(*k)?.as_i64().filter(|s| *s > 0));
    let issued = ["timestamp", "issued_at", "issuedAt"]
        .iter()
        .find_map(|k| meta.get(*k).and_then(parse_time));
    if let (Some(seconds), Some(issued)) = (seconds, issued) {
        // The document chooses both, so their sum can lie past the last date.
        let issued = chrono::DateTime::<chrono::Utc>::from(issued);
        let expiry = chrono::TimeDelta::try_seconds(seconds).and_then(|lifetime| issued.checked_add_signed(lifetime));
        return expiry.map(SystemTime::from);
    }
    ["token", "Token"]
        .iter()
        .find_map(|k| meta.get(*k)?.as_object().and_then(expiry_from))
}

/// Go `authFileBoolValue`: a bool, or a string `strconv.ParseBool` accepts.
pub(super) fn go_bool(v: Option<&Value>) -> Option<bool> {
    match v? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim() {
            "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
            "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn int_value(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_expiry_past_the_last_date_is_unknown() {
        let expiry = |document: Value| expiry_from(document.as_object().unwrap());
        for document in [
            json!({"timestamp": 1, "expires_in": i64::MAX}),
            json!({"timestamp": 1, "expires_in": 9_000_000_000_000_000_i64}),
            json!({"expired": i64::MAX}),
            json!({"expired": 1e300}),
        ] {
            assert_eq!(expiry(document.clone()), None, "{document}");
        }
        let later = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(61);
        assert_eq!(expiry(json!({"timestamp": 1, "expires_in": 60})), Some(later));
    }
}
