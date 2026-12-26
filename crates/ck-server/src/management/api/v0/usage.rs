//! `GET /admin/v0/usage/client-keys` and `GET /admin/v0/usage/upstream-keys`, the reset of an upstream key's cooldowns and
//! `POST /admin/v0/usage/queue/drain` (Go api_key_usage.go, usage.go).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::response::Json;
use ck_config::gostr::GoStr;
use ck_data_control::Denied;
use ck_provider::credential::Credential as Held;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use super::credentials::types::{Cooldown, CooldownReset};
use super::logs::{PageQuery, page, refused};
use super::{Errors, Link};
use crate::management::api::Management;
use crate::management::api::admin::{AdminError, extract::AdminQuery};
use crate::management::api::auth_files::{UsageBucket, auth_kind, cooldown_view, recent_requests};
use crate::management::api::logs::Refusal;

/// Where one client key stands.
#[derive(Serialize, ToSchema)]
pub(crate) struct ClientKeyUsage {
    /// Id of its `client-key` resource. Not the key itself.
    id: String,
    /// Input and output tokens used in the current period; null without a limit, as such a key
    /// is not counted.
    used: Option<u64>,
    /// Tokens the key may use in a period; null for no limit.
    limit: Option<u64>,
    /// When the count starts anew; null for never.
    resets_at: Option<String>,
    /// `ready`, `limit_reached`, `expired` or `disabled`: whether a new request with the key is
    /// served, and if not, why.
    state: &'static str,
}

/// What the client keys used.
#[derive(Serialize, ToSchema)]
pub(crate) struct ClientKeys {
    /// One entry per client key, in the order of the configuration.
    client_keys: Vec<ClientKeyUsage>,
    /// `next`: the following page, while there is one.
    links: Vec<Link>,
}

/// Usage per client key
///
/// How many tokens each client key with a limit used, and whether the server serves the key.
/// Answered from memory.
#[utoipa::path(
    get,
    path = "/admin/v0/usage/client-keys",
    operation_id = "getClientKeyUsage",
    tag = "usage",
    params(PageQuery),
    responses(
        (status = 200, description = "The counts.", body = ClientKeys,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn client_key_usage(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<PageQuery>,
) -> Result<Json<ClientKeys>, AdminError> {
    let now = chrono::Utc::now();
    let config = state.rt.config();
    let keys = config.client_keys.iter().map(|key| {
        let standing = state.rt.control.quota().standing(&key.id);
        ClientKeyUsage {
            id: key.id.clone(),
            used: standing.map(|s| s.used),
            limit: standing.map(|s| s.limit),
            resets_at: standing.and_then(|s| Some(s.resets_at?.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))),
            state: match ck_data_control::denied(key, now) {
                Some(Denied::Disabled) => "disabled",
                Some(_) => "expired",
                None if standing.is_some_and(|s| s.reached()) => "limit_reached",
                None => "ready",
            },
        }
    });
    let (client_keys, links) = page(keys.collect(), &query, "client-keys", |key| key.id.clone())
        .map_err(|refusal| refused(&state, refusal))?;
    Ok(Json(ClientKeys { client_keys, links }))
}

/// One upstream API key: its requests since the server started, and its cooldowns.
#[derive(Serialize, ToSchema)]
pub(crate) struct UpstreamKeyUsage {
    /// Provider of the key in lower case; the name of an OpenAI-compatible provider.
    provider: String,
    /// Index of the key, as `auth_index` in the list of credentials. Not the key itself.
    auth_index: String,
    /// Requests that succeeded.
    success: u64,
    /// Requests that failed.
    failed: u64,
    /// The last twenty spans of ten minutes, oldest first.
    recent_requests: Vec<UsageBucket>,
    /// Why the server does not choose the key now, and until when; empty when nothing holds it
    /// back. One of scope `model` holds back that model alone.
    cooldowns: Vec<Cooldown>,
}

/// The requests per upstream API key.
#[derive(Serialize, ToSchema)]
pub(crate) struct UpstreamKeys {
    /// One entry per provider and key, in the order of both.
    upstream_keys: Vec<UpstreamKeyUsage>,
    /// `next`: the following page, while there is one.
    links: Vec<Link>,
}

/// Usage per upstream key
///
/// How many requests each configured upstream API key served and failed, and the cooldowns
/// that keep it out of service.
#[utoipa::path(
    get,
    path = "/admin/v0/usage/upstream-keys",
    operation_id = "getUpstreamKeyUsage",
    tag = "usage",
    params(PageQuery),
    responses(
        (status = 200, description = "The counts.", body = UpstreamKeys,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn upstream_key_usage(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<PageQuery>,
) -> Result<Json<UpstreamKeys>, AdminError> {
    let id = |key: &UpstreamKeyUsage| format!("{}:{}", key.provider, key.auth_index);
    let (upstream_keys, links) =
        page(counts(&state), &query, "upstream-keys", id).map_err(|refusal| refused(&state, refusal))?;
    Ok(Json(UpstreamKeys { upstream_keys, links }))
}

/// End the cooldowns of an upstream key
///
/// Lets an upstream API key and its models be chosen again. Needs no precondition: it ends
/// waiting in memory and changes no document.
#[utoipa::path(
    post,
    path = "/admin/v0/usage/upstream-keys/{provider}/{auth_index}/cooldown/reset",
    operation_id = "resetUpstreamKeyCooldown",
    tag = "usage",
    params(
        ("provider" = String, Path, description = "Its `provider`, as the report writes it."),
        ("auth_index" = String, Path, description = "Its `auth_index`."),
    ),
    responses(
        (status = 200, description = "What the reset covered.", body = CooldownReset,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 404, response = Errors),
    ),
)]
pub(super) async fn reset_upstream_key_cooldown(
    State(state): State<Arc<Management>>,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Json<CooldownReset>, AdminError> {
    let (provider, index) = path.map(|Path(path)| path).unwrap_or_default();
    // The credentials of the one report entry.
    let keys: Vec<_> = (state.rt.store().snapshot().iter())
        .filter(|c| is_api_key(c) && provider_of(c) == provider && ck_provider::credentials::auth_index(c) == index)
        .cloned()
        .collect();
    if keys.is_empty() {
        let detail = "no upstream key of this provider has this auth_index";
        return Err(AdminError::new(&state, 404, "not_found", detail));
    }
    let models: BTreeSet<String> = (keys.iter())
        .flat_map(|key| super::credentials::end_cooldowns(&state, key))
        .collect();
    Ok(Json(CooldownReset {
        models: models.into_iter().collect(),
    }))
}

fn is_api_key(c: &Held) -> bool {
    auth_kind(c) == Some("apikey")
}

/// The provider of a key as the report writes it.
fn provider_of(c: &Held) -> String {
    let provider = c
        .attributes
        .get("compat_name")
        .map(|n| n.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or(c.provider.trim())
        .go_lower();
    if provider.is_empty() {
        "unknown".to_owned()
    } else {
        provider
    }
}

/// The counts of the API keys, those of one provider and key added up.
fn counts(state: &Management) -> Vec<UpstreamKeyUsage> {
    let store = state.rt.store();
    let mut out: BTreeMap<(String, String), UpstreamKeyUsage> = BTreeMap::new();
    for c in store.snapshot().iter() {
        if !is_api_key(c) {
            continue;
        }
        let key = ck_provider::credentials::auth_index(c);
        let provider = provider_of(c);
        let activity = store.activity(&c.id);
        let recent = recent_requests(&activity);
        let cooldowns = state.rt.cooldowns(&c.id);
        let cooldowns = cooldowns.iter().map(cooldown_view);
        match out.entry((provider, key)) {
            std::collections::btree_map::Entry::Vacant(v) => {
                let (provider, auth_index) = v.key().clone();
                v.insert(UpstreamKeyUsage {
                    provider,
                    auth_index,
                    success: activity.success,
                    failed: activity.failed,
                    recent_requests: recent,
                    cooldowns: cooldowns.collect(),
                });
            }
            std::collections::btree_map::Entry::Occupied(mut o) => {
                let entry = o.get_mut();
                entry.success += activity.success;
                entry.failed += activity.failed;
                merge_buckets(&mut entry.recent_requests, &recent);
                entry.cooldowns.extend(cooldowns);
            }
        }
    }
    out.into_values().collect()
}

/// Go `mergeRecentRequestBuckets`: counts add up index by index.
fn merge_buckets(dst: &mut [UsageBucket], src: &[UsageBucket]) {
    for (d, s) in dst.iter_mut().zip(src) {
        d.success += s.success;
        d.failed += s.failed;
    }
}

/// Records taken off the usage queue.
#[derive(Serialize, ToSchema)]
pub(crate) struct DrainedUsage {
    /// The oldest records first, each as it was queued. A record that is not JSON is a
    /// string.
    records: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DrainQuery {
    count: Option<String>,
}

/// Drain the usage queue
///
/// Takes up to `count` of the oldest records off the queue: what is answered is removed for
/// every reader. Exempt from a precondition: it takes whatever is queued at that moment, and
/// the queue has no version that a reader could name.
#[utoipa::path(
    post,
    path = "/admin/v0/usage/queue/drain",
    operation_id = "drainUsageQueue",
    tag = "usage",
    params(("count" = Option<u64>, Query, description = "Most records to take, at least 1; 1 when absent.")),
    responses(
        (status = 200, description = "The records, which are no longer queued.", body = DrainedUsage,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
    ),
)]
pub(super) async fn drain_usage_queue(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<DrainQuery>,
) -> Result<Json<DrainedUsage>, AdminError> {
    let value = query.count.as_deref().unwrap_or_default().trim();
    let count = if value.is_empty() {
        1
    } else {
        match value.parse::<i64>() {
            Ok(n) if n > 0 => usize::try_from(n).unwrap_or(usize::MAX),
            _ => return Err(refused(&state, Refusal::query("count must be a positive integer"))),
        }
    };
    let records = state
        .rt
        .usage_queue()
        .pop_oldest(count)
        .into_iter()
        .map(|payload| {
            serde_json::from_slice::<Value>(&payload)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&payload).into_owned()))
        })
        .collect();
    Ok(Json(DrainedUsage { records }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn same_base_and_key_sum_bucket_by_bucket() {
        let buckets = |value: Value| serde_json::from_value::<Vec<UsageBucket>>(value).unwrap();
        let mut dst =
            buckets(json!([{"time": "a", "success": 1, "failed": 0}, {"time": "b", "success": 0, "failed": 2}]));
        let src = buckets(json!([{"time": "a", "success": 3, "failed": 1}, {"time": "b", "success": 0, "failed": 5}]));
        merge_buckets(&mut dst, &src);
        assert_eq!(
            serde_json::to_value(dst).unwrap(),
            json!([{"time": "a", "success": 4, "failed": 1}, {"time": "b", "success": 0, "failed": 7}])
        );
    }
}
