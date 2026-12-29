//! Test exactly the account the operator named, including while it is cooling.

use super::*;
use crate::flow::account_test;
use crate::inference::sanitize;
use crate::management::api::admin::error_at;
use axum::extract::{FromRequest, Request};
use ck_provider::exec::ExecError;
use serde::{Deserialize, Serialize};
use tokio::time::{Duration, Instant, timeout_at};
use utoipa::ToSchema;

/// Which model to test. An empty body also selects the default.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialTest {
    /// A model marked `testable`. Defaults to the cheapest priced testable model, then the first testable model.
    #[serde(default, deserialize_with = "model_name")]
    #[schema(nullable = false)]
    model: Option<String>,
}

fn model_name<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<String>, D::Error> {
    String::deserialize(de).map(Some)
}

/// The failure of the test, independent of the management request's status.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
enum CredentialTestCode {
    UpstreamError,
    RequestFailed,
    Timeout,
}

/// Why the request did not succeed.
#[derive(Serialize, ToSchema)]
struct CredentialTestError {
    /// `upstream_error`, `request_failed` or `timeout`.
    code: CredentialTestCode,
    /// The upstream message or a local explanation, with secrets removed.
    message: String,
}

/// The completed test. A provider refusal is a result, not a management error.
#[derive(Serialize, ToSchema)]
pub(crate) struct CredentialTestResult {
    /// Whether the request succeeded.
    ok: bool,
    /// The model tested.
    model: String,
    /// The upstream HTTP status, or null without an answer.
    #[schema(required = true)]
    status: Option<u16>,
    /// Time taken in milliseconds.
    latency_ms: u64,
    /// The failure, or null on success.
    #[schema(required = true)]
    error: Option<CredentialTestError>,
    /// Where to verify the account, or null when the account has no verification link.
    #[schema(required = true)]
    verification_url: Option<String>,
}

struct Testing<'a>(&'a Management, &'a str);

impl Drop for Testing<'_> {
    fn drop(&mut self) {
        self.0
            .testing_accounts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(self.1);
    }
}

fn message(error: &ExecError, original: &Held, sent: &Held) -> String {
    let body = serde_json::from_slice::<serde_json::Value>(&error.body).ok();
    let text = body.as_ref().and_then(|v| {
        v["error"]["message"]
            .as_str()
            .or_else(|| v["message"].as_str())
            .or_else(|| v["error"].as_str())
    });
    let mut text = text
        .map(str::to_owned)
        .unwrap_or_else(|| ck_provider::classify::error_text(error));
    // An upstream may echo the credential without a label or authorization scheme.
    for c in [sent, original] {
        for name in ["api_key", "access_token", "refresh_token", "id_token"] {
            if let Some(value) = c
                .attributes
                .get(name)
                .map(String::as_str)
                .or_else(|| c.str(name))
                .filter(|s| !s.is_empty())
            {
                text = text.replace(value, "[redacted]");
            }
        }
    }
    sanitize::summary(&text)
}

/// Test a credential
///
/// Send one billable text request without a client key. The test runs for at most 60 seconds.
/// Cooldown does not prevent it. A disabled account, a required sign-in or a test already running returns 409.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/{id}/test",
    operation_id = "testCredential",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded.")),
    request_body(
        content = ref("#/components/schemas/CredentialTest"),
        description = "The model to test. An empty body selects the default.",
    ),
    responses(
        (status = 200, description = "The result, including a refusal or timeout.", body = CredentialTestResult,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 413, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn test_credential(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
    request: Request,
) -> Result<Json<CredentialTestResult>, AdminError> {
    let started = Instant::now();
    let body = LimitedBody::<16384>::from_request(request, &state).await?;
    let asked = if body.0.is_empty() {
        None
    } else {
        body.json::<CredentialTest>(&state, None)?.model
    };
    let rt = &state.rt;
    let snapshot = rt.routing_snapshot();
    let c = snapshot
        .credentials
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| Refusal::missing().answer(&state))?;
    if auth_files::switched_off(c) {
        return Err(AdminError::new(
            &state,
            409,
            "credential_unavailable",
            "credential is disabled",
        ));
    }
    if let Some(reason) = rt.store().rejection(c) {
        return Err(AdminError::new(&state, 409, "credential_unavailable", reason));
    }
    let _testing = reserve(&state, &id)?;
    let config = snapshot.view.config();
    let models = auth_files::models_for(&state, config, c);
    let model = account_test::choose(rt, config, c, &models, asked.as_deref()).ok_or_else(|| {
        AdminError(Box::new(error_at(
            &state,
            400,
            "invalid_value",
            "the credential does not serve this model",
            None,
            Some("/model"),
            &[],
        )))
    })?;
    let c = c.clone();
    let test = account_test::execute(rt, snapshot, &c, model);
    let (status, error) = match timeout_at(started + Duration::from_secs(60), test).await {
        Ok(Ok(status)) => (Some(status), None),
        Ok(Err((e, sent))) => (
            e.upstream.then_some(e.status),
            Some(CredentialTestError {
                code: if e.upstream {
                    CredentialTestCode::UpstreamError
                } else {
                    CredentialTestCode::RequestFailed
                },
                message: message(&e, &c, &sent),
            }),
        ),
        Err(_) => (
            None,
            Some(CredentialTestError {
                code: CredentialTestCode::Timeout,
                message: "credential test timed out".into(),
            }),
        ),
    };
    Ok(Json(CredentialTestResult {
        ok: error.is_none(),
        model: model.id.clone(),
        status,
        latency_ms: started.elapsed().as_millis() as u64,
        error,
        verification_url: rt.store().verification_url(&id),
    }))
}

fn reserve<'a>(state: &'a Management, id: &'a str) -> Result<Testing<'a>, AdminError> {
    if !state
        .testing_accounts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.to_owned())
    {
        return Err(AdminError::new(
            state,
            409,
            "credential_busy",
            "a test is already running for this credential",
        ));
    }
    Ok(Testing(state, id))
}
