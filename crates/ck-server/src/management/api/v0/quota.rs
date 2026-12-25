//! `POST /admin/v0/credentials/{id}/quota/fetch` (Go `FetchCredentialQuota`): runs the
//! credential's declarative `quota_probe` (management/api/quota_probe.rs).

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::response::Json;
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

use super::Errors;
use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::quota_probe::{self, QuotaFetchResponse};

/// The quota that a credential's provider reported.
#[derive(Serialize, ToSchema)]
pub(crate) struct CredentialQuota {
    /// The plan, where the provider names one.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    subscription: Option<QuotaSubscription>,
    /// Single values, such as an amount spent.
    summary: Vec<QuotaMetric>,
    /// The quota's buckets, grouped.
    groups: Vec<QuotaGroup>,
    /// The provider's clock minus this server's, in milliseconds; 0 when unknown.
    server_time_offset_ms: i64,
}

/// The plan behind a quota.
#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaSubscription {
    /// Name of the plan; empty when unknown.
    plan: String,
    /// Name of the plan's tier; empty when unknown.
    tier_name: String,
    /// Id of the plan's tier; empty when unknown.
    tier_id: String,
}

/// One value of a quota.
#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaMetric {
    /// Name of the value for a program.
    key: String,
    /// Name of the value for a person.
    label: String,
    /// The value.
    value: f64,
    /// Unit of the value; empty when the provider names none.
    unit: String,
    /// `number` or `currency`; empty when the provider names neither.
    format: String,
    /// ISO 4217 code when `format` is `currency`, else empty.
    currency: String,
}

/// Buckets that belong together.
#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaGroup {
    /// Name of the group; empty when the provider names none.
    display_name: String,
    /// The buckets.
    buckets: Vec<QuotaBucket>,
}

/// What is left of one limit.
#[derive(Serialize, ToSchema)]
pub(crate) struct QuotaBucket {
    /// The window the limit counts over, in the provider's words; empty when unnamed.
    window: String,
    /// The part that is left: 1 is all of it.
    remaining_fraction: f64,
    /// When the limit starts again, in the provider's words; empty when unknown.
    reset_time: String,
    /// The provider's text about the limit; empty when it has none.
    description: String,
}

/// A number that JSON cannot hold, such as an overflowed quotient, is 0 as in Go's answer
/// here; serde would write `null`.
fn finite(n: f64) -> f64 {
    if n.is_finite() { n } else { 0.0 }
}

impl From<QuotaFetchResponse> for CredentialQuota {
    fn from(quota: QuotaFetchResponse) -> Self {
        let subscription = quota.subscription.map(|s| QuotaSubscription {
            plan: s.plan,
            tier_name: s.tier_name,
            tier_id: s.tier_id,
        });
        let summary = quota.summary.into_iter().map(|m| QuotaMetric {
            key: m.key,
            label: m.label,
            value: finite(m.value),
            unit: m.unit,
            format: m.format,
            currency: m.currency,
        });
        let groups = quota.groups.into_iter().map(|group| QuotaGroup {
            display_name: group.display_name,
            buckets: group
                .buckets
                .into_iter()
                .map(|b| QuotaBucket {
                    window: b.window,
                    remaining_fraction: finite(b.remaining_fraction),
                    reset_time: b.reset_time,
                    description: b.description,
                })
                .collect(),
        });
        Self {
            subscription,
            summary: summary.collect(),
            groups: groups.collect(),
            server_time_offset_ms: quota.server_time_offset_ms,
        }
    }
}

/// Ask a credential's provider for its quota
///
/// Runs the request that the credential's `quota_probe` metadata declares, with the
/// credential's token for `$TOKEN$` and through its proxy, and reads the answer as a
/// quota. An answer body over 64 MiB is refused.
///
/// No precondition: the server stores nothing and changes no resource.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/{id}/quota/fetch",
    operation_id = "fetchCredentialQuota",
    tag = "quota",
    params(("id" = String, Path, description = "The credential's `id` as the credential list shows it (a file's \
        path below the credential directory), percent-encoded: `/` is `%2F`.")),
    responses(
        (status = 200, description = "The quota.", body = CredentialQuota,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 404, response = Errors),
        (status = 501, response = Errors),
        (status = 502, response = Errors),
    ),
)]
pub(crate) async fn fetch_credential_quota(
    State(state): State<Arc<Management>>,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<CredentialQuota>, AdminError> {
    let refuse = |status, code, detail: &str| AdminError::new(&state, status, code, detail);
    let auth = id
        .ok()
        .and_then(|Path(id)| state.rt.store().snapshot().into_iter().find(|c| c.id == id))
        .ok_or_else(|| refuse(404, "not_found", "auth not found"))?;
    // Go: the declarative quota probe, when the metadata declares one.
    if let Some(probe) = auth.metadata.get("quota_probe").and_then(Value::as_object) {
        match quota_probe::execute(&state, &auth, probe).await {
            Some(Ok(quota)) => return Ok(Json(quota.into())),
            Some(Err(e)) => return Err(refuse(502, "quota.probe_failed", &format!("quota probe failed: {e}"))),
            None => {}
        }
    }
    let detail = "no quota provider available for credential";
    Err(refuse(501, "quota.no_provider", detail))
}
