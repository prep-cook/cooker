//! What the management API shows of a credential.
use super::record::{UNSUPPORTED_TYPE, file_name, path_of, runtime_only, status_message};
use super::reply::go_time;
use super::values::{access_token_expiry, go_parse_bool, int_value, jwt_claims, meta_str, parse_time};
use crate::management::api::Management;
use crate::management::api::v0::credentials::types::{
    Cooldown, Credential as Shown, CredentialDetail, IdToken, QuotaObservation, UsageBucket,
};
use ck_provider::credential::{AccountId, Credential, Source};
use ck_provider::credentials;
use ck_provider::gostr::GoStr;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::PoisonError;
use std::time::SystemTime;

/// Go `quotaObservationPayloadForProvider`: the latest passive quota snapshot
/// (`observed_at`, `signals`) for providers Go observes; empty signals otherwise.
fn quota_observation(state: &Management, c: &Credential) -> QuotaObservation {
    let snapshot = match c.provider.trim().go_lower().as_str() {
        "codex" => state.rt.executors.codex.quota().snapshot(&AccountId::of(c)),
        "claude" => state.rt.executors.claude.quota().snapshot(&AccountId::of(c)),
        // Devin's credential snapshot comes from its status refresh.
        ck_provider::devin::PROVIDER => state.rt.executors.devices.devin.quota(&AccountId::of(c)),
        _ => None,
    };
    snapshot.as_ref().map(observation).unwrap_or_default()
}

/// Go `modelQuotaObservationPayload`: the latest snapshot per (canonical) model;
/// empty for providers without observations.
fn model_quota_observations(state: &Management, c: &Credential) -> BTreeMap<String, QuotaObservation> {
    let snapshots = match c.provider.trim().go_lower().as_str() {
        "codex" => state.rt.executors.codex.quota().model_snapshots(&AccountId::of(c)),
        "claude" => state.rt.executors.claude.quota().model_snapshots(&AccountId::of(c)),
        _ => return BTreeMap::new(),
    };
    snapshots
        .iter()
        .map(|(model, s)| (model.clone(), observation(s)))
        .collect()
}

fn observation(s: &ck_provider::codex_quota::Snapshot) -> QuotaObservation {
    QuotaObservation {
        observed_at: Some(go_time(s.observed_at)),
        signals: s.signals.clone(),
    }
}

/// When management first saw a runtime-only credential and its current revision.
pub(crate) struct RuntimeSeen {
    revision: u64,
    created: SystemTime,
    updated: SystemTime,
}

/// Go's `CreatedAt`/`UpdatedAt` for a runtime-only credential.
///
/// ponytail: the store keeps no timestamps, so these are when management first saw the
/// credential and when it first saw its current revision (management edits change
/// it); Go stamps the connect time and also moves `UpdatedAt` on every request
/// result. A full fix records both in the store.
fn runtime_times(state: &Management, c: &Credential) -> (SystemTime, SystemTime) {
    let now = SystemTime::now();
    let mut seen = state.runtime_seen.lock().unwrap_or_else(PoisonError::into_inner);
    let entry = seen.entry(c.id.clone()).or_insert(RuntimeSeen {
        revision: c.revision,
        created: now,
        updated: now,
    });
    if entry.revision != c.revision {
        entry.revision = c.revision;
        entry.updated = now;
    }
    (entry.created, entry.updated)
}

/// Go `newCooldownView` over the scheduler's cooldown state.
pub(in crate::management::api) fn cooldown_view(cd: &ck_quota::upstream::CooldownState) -> Cooldown {
    let from_now = |wait| go_time(SystemTime::now() + wait);
    let credential_quota = cd.model.is_empty() && cd.quota;
    let reason = if credential_quota {
        "credential_quota"
    } else if cd.quota {
        "quota"
    } else {
        match cd.status {
            401 => "unauthorized",
            402 | 403 => "payment_required",
            404 => "not_found",
            429 => "quota",
            408 | 500 | 502 | 503 | 504 | 520..=526 => "transient_error",
            _ => "unknown",
        }
    };
    let caused = !credential_quota && (400..=599).contains(&cd.status) && reason != "unknown";
    Cooldown {
        scope: if cd.model.is_empty() { "credential" } else { "model" },
        model_key: Some(cd.model.clone()).filter(|model| !model.is_empty()),
        reason,
        retry_at: from_now(cd.remaining),
        remaining_seconds: cd.remaining.as_secs() + u64::from(cd.remaining.subsec_nanos() > 0),
        // cooker only: the upstream's stated reset when `max-trusted-cooldown` cut it;
        // `retry_at` is then the next check, which may already be due.
        recover_at: cd.recover_in.map(from_now),
        backoff_level: (reason == "quota").then_some(cd.level),
        http_status: caused.then_some(cd.status),
    }
}

pub(in crate::management::api) fn recent_requests(
    activity: &crate::runtime::credential_store::CredentialActivity,
) -> Vec<UsageBucket> {
    let span = crate::runtime::credential_store::RECENT_BUCKET_SECONDS;
    let now = chrono::Utc::now().timestamp() / span;
    (0..20)
        .rev()
        .map(|back| {
            let bucket = now - back;
            let start = chrono::DateTime::from_timestamp(bucket * span, 0).unwrap();
            let (success, failed) = activity
                .recent
                .iter()
                .find(|(b, _, _)| *b == bucket)
                .map_or((0, 0), |(_, s, f)| (*s, *f));
            UsageBucket {
                start: go_time(start),
                success,
                failed,
            }
        })
        .collect()
}

/// Whether the listing shows `c`. Go `isAuthFileListable`: not the API keys of the
/// configuration, nor a disabled credential that lives in memory or whose file is gone.
pub(in crate::management::api) fn listed(c: &Credential) -> bool {
    match path_of(c) {
        Some(path) => !c.disabled || path.exists(),
        None => runtime_only(c) && !c.disabled,
    }
}

/// Whether `c` is switched off. An API key of the configuration is when it excludes every
/// model, which is how the status endpoint switches one off.
pub(in crate::management::api) fn switched_off(c: &Credential) -> bool {
    let excludes_all = || {
        c.attributes
            .get("excluded_models")
            .is_some_and(|rules| rules.split(',').any(|rule| rule == "*"))
    };
    c.disabled || matches!(c.source, Source::Config { .. }) && excludes_all()
}

/// The status, its message and whether the credential cannot be chosen.
fn condition(state: &Management, c: &Credential, cooling: bool) -> (&'static str, &'static str, bool) {
    // A document of a type no executor serves stays stored but is never selected.
    if !c.disabled && !state.rt.executors.supports(&c.provider) {
        return ("error", UNSUPPORTED_TYPE, true);
    }
    // Go's terminal unauthorized state: no retry time, a fixed message.
    if let Some(why) = state.rt.store().rejection(c).filter(|_| !c.disabled) {
        return ("error", why, true);
    }
    let message = status_message(state, c);
    if switched_off(c) {
        return ("disabled", message, false);
    }
    let expired = access_token_expiry(c).is_some_and(|t| t <= SystemTime::now());
    if expired || cooling {
        ("error", message, true)
    } else {
        ("active", message, false)
    }
}

fn refused(state: &Management, c: &Credential) -> bool {
    !c.disabled && state.rt.store().tokens_rejected(c)
}

/// The ChatGPT account of a Codex credential's ID token.
fn id_token(c: &Credential) -> Option<IdToken> {
    if !c.provider.eq_ignore_ascii_case("codex") {
        return None;
    }
    let claims = meta_str(c, "id_token").and_then(jwt_claims)?;
    let auth = claims.get("https://api.openai.com/auth")?;
    let text = |key: &str| {
        let text = auth.get(key).and_then(Value::as_str).map(str::trim);
        text.filter(|v| !v.is_empty()).map(str::to_owned)
    };
    let raw = |key: &str| auth.get(key).filter(|v| !v.is_null()).cloned();
    let token = IdToken {
        chatgpt_account_id: text("chatgpt_account_id"),
        chatgpt_subscription_active_start: raw("chatgpt_subscription_active_start"),
        chatgpt_subscription_active_until: raw("chatgpt_subscription_active_until"),
        plan_type: text("chatgpt_plan_type"),
    };
    let named = token.chatgpt_account_id.is_some() || token.plan_type.is_some();
    let dated = token.chatgpt_subscription_active_start.is_some() || token.chatgpt_subscription_active_until.is_some();
    (named || dated).then_some(token)
}

/// Read the same key group overrides and file attributes that routing uses. Do not
/// include the server proxy or provider exclusions: saving those would pin defaults.
pub(in crate::management::api) fn detail(credential: Shown, c: &Credential) -> CredentialDetail {
    use ck_config::resources::{SECRET, masked_proxy};
    use ck_config::sensitive::masked;
    let prefix = ck_provider::registry::dynamic::credential_prefix(c);
    let proxy_url = ck_provider::proxy::Proxy::own_url(c).map(masked_proxy);
    let headers = c
        .attributes
        .keys()
        .filter_map(|key| key.strip_prefix("header:"))
        .map(|name| (masked(name.into()), SECRET.into()))
        .collect();
    let (rules, _) = credentials::excluded_models_from_metadata(&c.metadata);
    CredentialDetail {
        credential,
        excluded_models: rules,
        headers,
        prefix: (!prefix.is_empty()).then(|| prefix.into()),
        proxy_url,
    }
}

/// The fields of the document that the operator sets.
struct Edited {
    note: Option<String>,
    priority: Option<i64>,
    request_retry: Option<i64>,
    websockets: Option<bool>,
    weight: Option<i64>,
}

impl Edited {
    fn of(c: &Credential) -> Self {
        let set = |key: &str| c.attributes.get(key).map(|v| v.trim()).filter(|v| !v.is_empty());
        let bool_of = |v: &Value| match v {
            Value::Bool(b) => Some(*b),
            Value::String(s) => go_parse_bool(s.trim()),
            _ => None,
        };
        let stored_note = || meta_str(c, "note").map(str::trim).filter(|n| !n.is_empty());
        let stored_weight = c.metadata.get("weight").filter(|w| !w.is_null());
        Edited {
            note: set("note").or_else(stored_note).map(str::to_owned),
            priority: match set("priority") {
                Some(p) => p.parse().ok(),
                None => c.metadata.get("priority").and_then(int_value),
            },
            request_retry: c.metadata.get("request_retry").and_then(int_value).filter(|r| *r >= 0),
            websockets: (c.attributes.get("websockets"))
                .and_then(|w| go_parse_bool(w.trim()))
                .or_else(|| c.metadata.get("websockets").and_then(bool_of)),
            weight: match set("weight") {
                Some(w) => credentials::parse_weight(&Value::from(w)).ok(),
                None => stored_weight.and_then(|w| credentials::parse_weight(w).ok()),
            },
        }
    }
}

/// The working copy of a document: its times and size.
#[derive(Default)]
struct FileFacts {
    created: Option<String>,
    updated: Option<String>,
    size: u64,
    readable: bool,
}

impl FileFacts {
    fn of(state: &Management, c: &Credential, path: Option<&Path>) -> Self {
        if runtime_only(c) {
            let (created, updated) = runtime_times(state, c);
            return FileFacts {
                created: Some(go_time(created)),
                updated: Some(go_time(updated)),
                ..Self::default()
            };
        }
        let Some(Ok(meta)) = path.map(std::fs::metadata) else {
            return Self::default();
        };
        FileFacts {
            created: None,
            updated: meta.modified().ok().map(go_time),
            size: meta.len(),
            readable: true,
        }
    }
}

/// Go `buildAuthFileEntryLocked`: `c` as the management API shows it, without its secrets.
/// `document_hash` is the caller's, who knows the read it belongs to.
pub(in crate::management::api) fn entry(state: &Management, c: &Credential, document_hash: Option<String>) -> Shown {
    let path = path_of(c);
    let file = FileFacts::of(state, c, path);
    let cooldowns: Vec<_> = state.rt.cooldowns(&c.id).iter().map(cooldown_view).collect();
    // An ended bounded window (next check due) does not block the credential.
    let cooling = cooldowns
        .iter()
        .find(|cd| cd.model_key.is_none() && cd.remaining_seconds > 0);
    let (status, status_message, unavailable) = condition(state, c, cooling.is_some());
    let activity = state.rt.store().activity(&c.id);
    let text = |key: &str| {
        let text = meta_str(c, key).map(str::trim).filter(|v| !v.is_empty());
        text.map(str::to_owned)
    };
    let (account_type, account) = ck_provider::registry::dynamic::account_info(c);
    // An API-key credential's account is the key itself; reveal goes through export.
    let account = if account_type == "api_key" && !account.is_empty() {
        ck_config::resources::SECRET.into()
    } else {
        account
    };
    let last_refresh = ["last_refresh", "lastRefresh", "last_refreshed_at", "lastRefreshedAt"]
        .iter()
        .find_map(|key| c.metadata.get(*key).and_then(parse_time));
    let mut siwc = BTreeMap::new();
    super::siwc::summary(c, &mut siwc);
    let siwc_flag = |key: &str| siwc.get(key).and_then(Value::as_bool);
    let edited = Edited::of(c);
    Shown {
        account: Some(account).filter(|a| !a.is_empty()),
        account_type: Some(account_type.to_string()).filter(|t| !t.is_empty()),
        auth_index: credentials::auth_index(c),
        next_retry_after: cooling
            .filter(|_| !c.disabled && !refused(state, c))
            .map(|cd| cd.retry_at.clone()),
        cooldowns,
        created_at: file.created,
        disabled: switched_off(c),
        document_hash,
        email: text("email"),
        failed: activity.failed,
        id: c.id.clone(),
        id_token: id_token(c),
        label: c.label.clone(),
        last_refresh: last_refresh.map(go_time),
        model_quotas: model_quota_observations(state, c),
        name: file_name(c).unwrap_or_else(|| c.id.clone()),
        note: edited.note,
        path: path.map(|p| p.display().to_string()),
        priority: edited.priority,
        project_id: text("project_id"),
        provider: c.provider.trim().to_owned(),
        quota: quota_observation(state, c),
        reported_quota: state.rt.credential_quota(c),
        recent_requests: recent_requests(&activity),
        request_retry: edited.request_retry,
        runtime_only: runtime_only(c),
        siwc_bind_supported: siwc_flag("siwc_bind_supported"),
        siwc_bound: siwc_flag("siwc_bound"),
        siwc_expires_at: siwc.get("siwc_expires_at").and_then(Value::as_str).map(str::to_owned),
        use_siwc: siwc_flag("use_siwc"),
        size: file.size,
        source: if file.readable { "file" } else { "memory" },
        status,
        status_message,
        verification_url: state.rt.store().verification_url(&c.id),
        success: activity.success,
        supports_quota: (super::super::quota_probe::supports(c)
            || ck_provider::reported_quota::Reader::for_credential(c).is_some())
        .then_some(true),
        unavailable,
        updated_at: file.updated,
        websockets: edited.websockets,
        weight: edited.weight,
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::sqlite_management;
    use super::super::record::UNSUPPORTED_TYPE;
    use super::*;
    use serde_json::json;
    use std::sync::Arc;

    /// A stored document whose type no executor serves is kept, listed as an error and
    /// logged once per change, never dropped or listed as usable.
    #[test]
    fn an_unsupported_credential_type_is_listed_as_an_error_and_logged() {
        #[derive(Clone, Default)]
        struct Capture(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Capture {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let (state, db, root) = sqlite_management();
        db.save(
            &db.auth_dir().join("other.json"),
            br#"{"type":"opaque-type","access_token":"x"}"#,
        )
        .unwrap();
        let capture = Capture::default();
        let writer = capture.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::WARN)
            .with_writer(move || writer.clone())
            .finish();
        // tracing-core's single-dispatcher fast path can cache a sibling's NoSubscriber
        // interest globally (tokio-rs/tracing#3611); keep a second dispatcher alive.
        let _interest = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let warnings = || {
            let logged = String::from_utf8(capture.0.lock().unwrap().clone()).unwrap();
            logged.matches(UNSUPPORTED_TYPE).count()
        };
        tracing::subscriber::with_default(subscriber, || {
            state.reconcile_credentials(None);
            assert_eq!(warnings(), 1, "the new document is logged");
            state.reconcile_credentials(None);
            assert_eq!(warnings(), 1, "an unchanged document is not logged again");
        });
        let other = state.rt.store().get("other.json").expect("the document is kept");
        let listed = json!(entry(&state, &other, None));
        assert_eq!(listed["status"], "error");
        assert_eq!(listed["unavailable"], true);
        assert_eq!(listed["status_message"], UNSUPPORTED_TYPE);
        let claude = json!(entry(&state, &state.rt.store().get("a.json").unwrap(), None));
        assert_eq!(claude["status"], "active");
        assert_eq!(claude["status_message"], "");
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
