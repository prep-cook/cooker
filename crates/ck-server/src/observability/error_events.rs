// The failure arrives classified (its text and status are `error_text` and `go_status`), and
// the records are ck-quota's.
//! Go `errorEvent` (sdk/cliproxy/auth/error_events.go): published on the RESP `errors`
//! channel for every failed attempt, with the credential's state after the failure was
//! recorded.
//!
//! The state comes from the selector's live cooldown records, the same view the
//! cooldown store persists (Go `ModelStates`).
// ponytail: Go keeps a separate quota-recovery clock, so a 429 after a longer transient
// cooldown reports the quota's own `next_recover_at`; here both are the one cooldown
// deadline. Go's error `code` and `retryable` are not carried (always omitted), and a
// credential whose cooldown has lapsed reports `active` where Go keeps `error` until
// the next success.

use std::time::SystemTime;

use ck_data_control::select::Failure;
use ck_provider::credential::Credential;
use ck_quota::upstream::{Record, canonical_model};

use super::usage_record::identity::go_timestamp;
use crate::http::gojson::{self, Obj};

/// `None` for a time outside chrono's range, which an upstream's `Retry-After` can name.
fn time(t: SystemTime) -> Option<String> {
    let since = t.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    let utc = chrono::DateTime::from_timestamp(i64::try_from(since.as_secs()).ok()?, since.subsec_nanos())?;
    Some(gojson::string(&go_timestamp(&utc.with_timezone(&chrono::Local))))
}

/// Go `errorEventQuotaStatus`, omitted when nothing is set.
fn quota(record: &Record, reason: &str) -> Option<String> {
    let q = &record.quota;
    if !q.exceeded && reason.is_empty() && q.next_recover_at.is_none() && q.backoff_level == 0 {
        return None;
    }
    let mut o = Obj::new().raw("exceeded", if q.exceeded { "true" } else { "false" });
    if !reason.is_empty() {
        o = o.str("reason", reason);
    }
    if let Some(at) = q.next_recover_at.and_then(time) {
        o = o.raw("next_recover_at", &at);
    }
    if q.backoff_level != 0 {
        o = o.raw("backoff_level", &q.backoff_level.to_string());
    }
    Some(o.finish())
}

fn message(r: &Record) -> String {
    if r.reason == "cloudflare challenge" {
        r.reason.clone()
    } else {
        r.last_error
            .as_ref()
            .map(|e| e.message.trim().to_owned())
            .unwrap_or_default()
    }
}

/// Go `errorEventAuthStatus`: the credential's state, and the failing model's when it cools.
fn auth_status(c: &Credential, model: &str, records: &[Record]) -> String {
    let key = canonical_model(model);
    // The failing model's state, and the credential-wide quota when one is live (Go keeps
    // that on the auth itself).
    let model_record = records.iter().find(|r| r.model == key);
    let credential_record = records.iter().find(|r| r.model.is_empty());
    let disabled = if c.disabled { "true" } else { "false" };
    let Some(auth_record) = credential_record.or(model_record) else {
        return Obj::new()
            .str("status", if c.disabled { "disabled" } else { "active" })
            .raw("disabled", disabled)
            .raw("unavailable", "false")
            .finish();
    };
    let message = message(model_record.unwrap_or(auth_record));
    let auth_reason = match auth_record.quota.reason.as_str() {
        "" => "",
        "credential_quota" => "credential_quota",
        _ => "quota",
    };
    let mut status = Obj::new().str("status", "error");
    if !message.is_empty() {
        status = status.str("status_message", &message);
    }
    status = status.raw("disabled", disabled).raw("unavailable", "true");
    if let Some(at) = auth_record.next_retry_after.and_then(time) {
        status = status.raw("next_retry_after", &at);
    }
    if let Some(q) = quota(auth_record, auth_reason) {
        status = status.raw("quota", &q);
    }
    if let Some(r) = model_record {
        let model_reason = match r.quota.reason.as_str() {
            "credential_quota" => "quota",
            reason => reason,
        };
        let mut model_status = Obj::new().str("name", model.trim()).str("status", "error");
        if !message.is_empty() {
            model_status = model_status.str("status_message", &message);
        }
        model_status = model_status.raw("unavailable", "true");
        if let Some(at) = r.next_retry_after.and_then(time) {
            model_status = model_status.raw("next_retry_after", &at);
        }
        if let Some(q) = quota(r, model_reason) {
            model_status = model_status.raw("quota", &q);
        }
        status = status.raw("model", &model_status.finish());
    }
    status.finish()
}

/// The payload for a failure of `c` on `model`, given its live cooldown `records`.
pub(crate) fn payload(c: &Credential, model: &str, failure: &Failure, records: &[Record]) -> Vec<u8> {
    let status_code = match failure.go_status {
        0 => 500,
        s => s,
    };
    let body = failure.text.trim();
    let mut event = Obj::new().raw("timestamp", &gojson::string(&go_timestamp(&chrono::Local::now())));
    let provider = c.provider.trim();
    if !provider.is_empty() {
        event = event.str("provider", provider);
    }
    if !model.trim().is_empty() {
        event = event.str("model", model.trim());
    }
    if !c.id.trim().is_empty() {
        event = event.str("auth_id", c.id.trim());
    }
    event
        .str("auth_index", ck_provider::credentials::auth_index(c).trim())
        .raw("status_code", &status_code.to_string())
        .str("body", if body.is_empty() { "request failed" } else { body })
        .raw("auth_status", &auth_status(c, model, records))
        .finish()
        .into_bytes()
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use ck_data_control::select::{Outcome, observed};
    use ck_provider::candidate::{Rules, classify};
    use ck_provider::exec::{ExecError, FailureScope};
    use ck_quota::upstream::{CoolingRules, Upstream};
    use serde_json::Value;

    use super::*;

    fn credential(dir: &Path, name: &str) -> Credential {
        let mut metadata = serde_json::Map::new();
        metadata.insert("type".into(), "claude".into());
        ck_provider::credentials::from_document(dir, &dir.join(name), metadata)
            .unwrap()
            .unwrap()
    }

    fn apply(up: &Upstream, c: &Credential, model: &str, outcome: &Outcome, now: Instant) {
        let rules = CoolingRules::default();
        up.apply(&c.id, model, &observed(outcome, false), &rules, up.generation(), 0, now);
    }

    /// Clock values as the golden writes them: `<time>` and whole seconds from now.
    fn normalize(v: &mut Value, wall: SystemTime) {
        let Value::Object(map) = v else { return };
        for (k, val) in map.iter_mut() {
            match k.as_str() {
                "timestamp" => *val = "<time>".into(),
                "next_retry_after" | "next_recover_at" => {
                    let at = chrono::DateTime::parse_from_rfc3339(val.as_str().unwrap()).unwrap();
                    let secs = (at.timestamp_millis() - chrono::DateTime::<chrono::Utc>::from(wall).timestamp_millis())
                        as f64
                        / 1000.0;
                    *val = format!("+{}s", secs.round() as i64).into();
                }
                _ => normalize(val, wall),
            }
        }
    }

    /// Go's events from `MarkResult` over the cooldown inputs
    /// (tests/reference/server/main.go `errorEvents`), replayed through the upstream state.
    #[test]
    fn error_events_match_go_mark_result() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/server_go.json")).unwrap();
        let cases = fixture["error_events"].as_array().unwrap();
        assert_eq!(cases.len(), 25);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let c = credential(Path::new("/mock"), &format!("{name}.json"));
            let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
            let (now, wall) = (Instant::now(), SystemTime::now());
            let want = case["events"].as_array().unwrap();
            for (step, want) in case["steps"].as_array().unwrap().iter().zip(want) {
                let status = step["status"].as_u64().unwrap() as u16;
                // The scheduler goldens' mapping of Go's classification to scopes.
                let scope = if step["credential_scope"].as_bool().unwrap() {
                    FailureScope::Credential
                } else {
                    match status {
                        429 => FailureScope::Model,
                        401..=403 | 408 | 500.. => FailureScope::Credential,
                        _ => FailureScope::Request,
                    }
                };
                let mut error = ExecError::local(status, scope, step["message"].as_str().unwrap());
                error
                    .headers
                    .insert("content-type", "application/json".parse().unwrap());
                let hint = step["retry_after_ms"].as_i64().unwrap();
                error.retry_after = (hint >= 0).then(|| Duration::from_millis(hint as u64));
                let model = step["model"].as_str().unwrap();
                let failure = classify(&error, &c, &Rules::default());
                apply(&up, &c, model, &Outcome::Failure(failure.clone()), now);
                let records = up.records(&c.id, &c.provider, now, wall);
                let mut got: Value = serde_json::from_slice(&payload(&c, model, &failure, &records)).unwrap();
                normalize(&mut got, wall);
                let mut want = want.clone();
                want["auth_id"] = c.id.clone().into();
                want["auth_index"] = ck_provider::credentials::auth_index(&c).into();
                // The ponytail above: a 429 after a longer cooldown keeps Go's separate
                // quota clock; here the quota recovers at the one cooldown deadline.
                if ["500_then_429", "401_then_429_short"].contains(&name) && status == 429 {
                    for v in [&mut got, &mut want] {
                        let retry = v["auth_status"]["next_retry_after"].clone();
                        v["auth_status"]["quota"]["next_recover_at"] = retry.clone();
                        v["auth_status"]["model"]["quota"]["next_recover_at"] = retry;
                    }
                }
                assert_eq!(got, want, "{name}");
            }
        }
    }

    /// Only a failure recorded against the current revision, with a subscriber waiting,
    /// hands its state to the publisher.
    #[tokio::test]
    async fn only_an_applied_failure_with_a_subscriber_yields_records() {
        let dir = std::env::temp_dir().join(format!("cooker-error-events-{}", uuid::Uuid::new_v4()));
        let db = Arc::new(crate::testing::config_store(&dir.join("cooker.db")).unwrap());
        let db = crate::store::credential_store::CredentialDb::initialize(db).unwrap();
        let cfg = ck_config::Config::parse("").unwrap();
        let credentials = vec![credential(&db.auth_dir(), "a.json")];
        let rt = crate::testing::runtime_new(cfg.clone(), credentials, db);
        let c = rt.store.snapshot()[0].clone();
        let up = rt.control.selector().upstream();
        let error = ExecError::local(503, FailureScope::Credential, "unavailable");
        let failure = classify(&error, &c, &Rules::default());
        let record = |c: &Arc<Credential>, outcome: Outcome| {
            rt.store
                .record_result(c, &outcome, || apply(up, c, "m1", &outcome, Instant::now()))
        };
        rt.usage_queue().configure(true, &cfg);
        assert_eq!(record(&c, Outcome::Failure(failure.clone())), None, "no subscriber");
        assert!(up.cooling(&c.id, "m1", Instant::now()), "recorded all the same");
        up.reset_cooldowns(&c.id);

        let _errors = rt.usage_queue().subscribe_errors();
        assert_eq!(record(&c, Outcome::Neutral(failure.clone())), Some(vec![]));
        assert_eq!(record(&c, Outcome::Success), None);
        assert_eq!(record(&c, Outcome::Cancelled), None);
        let mut stale = Credential::clone(&c);
        stale.revision += 1;
        assert_eq!(record(&Arc::new(stale), Outcome::Failure(failure.clone())), None);
        let after = record(&c, Outcome::Failure(failure)).unwrap();
        assert_eq!(after.len(), 1, "the state after the failure");
        assert_eq!(after[0].last_error.as_ref().unwrap().http_status, 503);
        // A queued credential write finishes before its directory goes.
        rt.finish_shutdown().await.unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
