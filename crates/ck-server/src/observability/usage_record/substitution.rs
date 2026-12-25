//! The warning for an upstream that served another model than the requested one.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use ck_config::gostr::GoStr;

use super::wire::Record;

/// Go `normalizeModelName`: lower case without the thinking suffix.
fn normalize_model_name(model: &str) -> String {
    let lower = model.trim().go_lower();
    ck_provider::thinking::parse_suffix(&lower).model_name.trim().to_owned()
}

/// Go `isDatedModelAlias`: `dated` is `base` plus a date or a three-digit version.
fn is_dated_model_alias(base: &str, dated: &str) -> bool {
    let Some(suffix) = dated.strip_prefix(base).and_then(|s| s.strip_prefix('-')) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    match suffix.len() {
        10 => {
            let b = suffix.as_bytes();
            b[4] == b'-' && b[7] == b'-' && digits(&suffix[..4]) && digits(&suffix[5..7]) && digits(&suffix[8..])
        }
        8 | 3 => digits(suffix),
        _ => false,
    }
}

/// Go `IsModelSubstituted`: whether the upstream served another model than the
/// requested one; dated aliases, provider prefixes and `-latest` are the same model.
fn is_model_substituted(requested: &str, served: &str) -> bool {
    let served = normalize_model_name(served);
    let requested = normalize_model_name(requested);
    if served.is_empty() || requested.is_empty() || requested == served {
        return false;
    }
    let dated = |a: &str, b: &str| is_dated_model_alias(a, b) || is_dated_model_alias(b, a);
    if dated(&requested, &served) {
        return false;
    }
    // Go `stripModelProviderPrefix`: after the last `/`, unless it ends the name.
    let strip = |m: &str| match m.rfind('/') {
        Some(i) if i < m.len() - 1 => m[i + 1..].to_owned(),
        _ => m.to_owned(),
    };
    let (req, srv) = (strip(&requested), strip(&served));
    if req == srv || dated(&req, &srv) {
        return false;
    }
    let (req, srv) = (
        req.strip_suffix("-latest").unwrap_or(&req),
        srv.strip_suffix("-latest").unwrap_or(&srv),
    );
    !(req == srv || dated(req, srv))
}

/// Provider, credential ID, normalized requested and served model.
type SubstitutionKey = (String, String, String, String);

/// Go `codexModelSubstitutionWarns`: one warning per provider, credential and model
/// pair per ten minutes, at most 1024 pairs remembered.
fn substitution_warning_allowed(key: SubstitutionKey) -> bool {
    const WINDOW: Duration = Duration::from_secs(600);
    const MAX: usize = 1024;
    static LAST: Mutex<Option<HashMap<SubstitutionKey, Instant>>> = Mutex::new(None);
    let mut guard = LAST.lock().unwrap_or_else(PoisonError::into_inner);
    let last = guard.get_or_insert_with(HashMap::new);
    let now = Instant::now();
    if last.get(&key).is_some_and(|at| now.duration_since(*at) < WINDOW) {
        return false;
    }
    if last.len() >= MAX {
        last.retain(|_, at| now.duration_since(*at) < WINDOW);
        if last.len() >= MAX {
            last.clear();
        }
    }
    last.insert(key, now);
    true
}

/// Go `warnModelSubstitution`, after an attempt's record is published.
pub(super) fn warn_model_substitution(record: &Record, upstream_model: &str, auth_id: &str) {
    let served = record.response_model.as_str();
    let expected = if upstream_model.is_empty() {
        record.model.as_str()
    } else {
        upstream_model
    };
    if served.is_empty() || !is_model_substituted(expected, served) {
        return;
    }
    if !record.model.is_empty() && !is_model_substituted(&record.model, served) {
        return;
    }
    let provider = if record.provider.is_empty() {
        "codex"
    } else {
        record.provider.as_str()
    };
    let key = (
        provider.to_owned(),
        auth_id.to_owned(),
        normalize_model_name(expected),
        normalize_model_name(served),
    );
    if !substitution_warning_allowed(key) {
        return;
    }
    let index = if record.auth_index.trim().is_empty() {
        "nil"
    } else {
        record.auth_index.trim()
    };
    tracing::warn!(
        "{provider} executor: upstream served model {} for requested model {} (auth_index={index})",
        ck_config::gostr::quote(served),
        ck_config::gostr::quote(&record.model),
    );
}

#[cfg(test)]
mod tests {
    use super::is_model_substituted;

    /// Go `IsModelSubstituted` (tests/reference/server/main.go `substitutions`).
    #[test]
    fn model_substitution_matches_go() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/fixtures/server_go.json")).unwrap();
        for case in fixture["substitution"].as_array().unwrap() {
            let (requested, served) = (case["requested"].as_str().unwrap(), case["served"].as_str().unwrap());
            assert_eq!(
                is_model_substituted(requested, served),
                case["substituted"].as_bool().unwrap(),
                "{requested:?} -> {served:?}"
            );
        }
    }
}
