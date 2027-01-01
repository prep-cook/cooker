//! Fetch a credential quota and remember its last successful reading.

use std::sync::Arc;

use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::response::Json;
use ck_provider::reported_quota::Failure;

use super::Errors;
use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::quota_probe::CredentialQuota;
use crate::reported_quota::Error;

/// Ask a credential's provider for its quota
///
/// Runs the credential's declared `quota_probe` when usable, otherwise the built-in
/// reader for signed-in Antigravity, xAI, Kimi and Kimi AI accounts. The built-in
/// reader uses fixed provider hosts and refuses bodies over 1 MiB. A successful
/// reading also appears as `reported_quota` in the credential list until restart,
/// removal or a new sign-in. No precondition is required.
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
        .and_then(|Path(id)| state.rt.store().get(&id))
        .ok_or_else(|| refuse(404, "not_found", "auth not found"))?;
    state
        .rt
        .fetch_quota(&auth)
        .await
        .map(Json)
        .map_err(|error| match error {
            Error::Unsupported => refuse(501, "quota.no_provider", "no quota provider available for credential"),
            Error::Declared(e) => refuse(502, "quota.probe_failed", &format!("quota probe failed: {e}")),
            Error::BuiltIn(Failure::ProbeFailed | Failure::RequestFailed) => {
                refuse(502, "quota.probe_failed", "could not read quota from the provider")
            }
            Error::BuiltIn(Failure::TokenRefused) => refuse(
                502,
                "quota.token_refused",
                "the provider refused the quota request's token",
            ),
            Error::BuiltIn(Failure::ProviderStatus(status)) => refuse(
                502,
                "quota.provider_status",
                &format!("provider returned HTTP {status}"),
            ),
            Error::BuiltIn(Failure::VerificationRequired(link)) => AdminError::quota_verification(&state, link),
        })
}
