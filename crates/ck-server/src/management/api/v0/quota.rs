//! `POST /admin/v0/credentials/{id}/quota/fetch` (Go `FetchCredentialQuota`): runs the
//! credential's declarative `quota_probe` (management/api/quota_probe.rs).

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::response::Json;
use serde_json::Value;

use super::Errors;
use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::quota_probe::{self, CredentialQuota};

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
            Some(Ok(quota)) => return Ok(Json(quota)),
            Some(Err(e)) => return Err(refuse(502, "quota.probe_failed", &format!("quota probe failed: {e}"))),
            None => {}
        }
    }
    let detail = "no quota provider available for credential";
    Err(refuse(501, "quota.no_provider", detail))
}
