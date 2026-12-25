//! `/admin/v0/sign-ins`: signing in to a provider for a new credential.
//!
//! `POST` starts one and answers the address to open; `GET` tells how it stands; the
//! provider's answer reaches it at the provider's redirect address, at the callback without a
//! key ([`super::sign_in_callback`]), or pasted under its id.
//!
//! What needs no precondition: starting a sign-in, which makes a resource under an id of the
//! server; cancelling one; and a callback, which the state in it binds to one pending sign-in
//! that takes a single answer. A Sign in with ChatGPT binding names no document hash either:
//! it fails by itself when its credential's document changes before it is stored.

use std::sync::Arc;

use axum::extract::{FromRequestParts, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::Response;
use axum::routing::MethodRouter;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use utoipa_axum::router::{OpenApiRouter, UtoipaMethodRouterExt};
use utoipa_axum::routes;

use super::{Errors, credential_imports, sign_in_callback};
use crate::management::api::admin::extract::{AdminQuery, LimitedBody, path};
use crate::management::api::admin::{AdminError, error_at, send};
use crate::management::api::{Management, oauth, siwc};

/// The operations of the sign-ins: `guard` in front of those that need the key, `redirect`
/// in front of the callback that a browser without one reaches.
pub(super) fn operations(
    guard: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
    redirect: &impl Fn(MethodRouter<Arc<Management>>) -> MethodRouter<Arc<Management>>,
) -> OpenApiRouter<Arc<Management>> {
    OpenApiRouter::new()
        .routes(routes!(start_sign_in).map(guard))
        .routes(routes!(get_sign_in, cancel_sign_in).map(guard))
        .routes(routes!(submit_sign_in_callback).map(guard))
        .routes(routes!(start_siwc_sign_in).map(guard))
        .routes(
            routes!(
                sign_in_callback::receive_sign_in_callback,
                sign_in_callback::post_sign_in_callback
            )
            .map(redirect),
        )
        .routes(routes!(credential_imports::import_credential).map(guard))
}

/// No query parameter is known.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoQuery {}

/// The provider to sign in to.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SignInRequest {
    /// `claude`, `codex`, `antigravity`, `kimi`, `kimi-ai`, `meta`, `xai` or `devin`.
    provider: String,
    /// The Kimi site, for `kimi` alone: `kimi.com`, which is the default, or `kimi.ai`.
    domain: Option<String>,
    /// Also listen on the provider's callback port of this machine and take the answer there
    /// (`claude`, `codex` and `antigravity`).
    #[serde(default)]
    webui: bool,
}

/// The credential to bind.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SiwcSignInRequest {
    /// Id or file name of a Codex OAuth credential that is stored in a document.
    name: String,
}

/// A sign-in that has just started.
#[derive(Serialize, ToSchema)]
pub(crate) struct StartedSignIn {
    /// Its id: random, and not the `state` of the provider's address.
    pub(crate) id: String,
    /// The provider it signs in to.
    provider: &'static str,
    /// How it goes on. `browser` and `siwc_bind`: the provider sends the browser back with an
    /// answer; `device`: the user approves at the address, with `user_code` where there is one.
    flow: &'static str,
    /// `pending`.
    status: &'static str,
    /// The provider's address to open. It holds secrets of the sign-in, and no other answer
    /// repeats it.
    url: String,
    /// The code to enter at the address.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) user_code: Option<String>,
    /// Seconds until the provider's code or the binding expires, where that is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub(crate) expires_in: Option<i64>,
}

impl StartedSignIn {
    pub(crate) fn new(id: String, provider: &'static str, flow: &'static str, url: String) -> Self {
        Self {
            id,
            provider,
            flow,
            status: "pending",
            url,
            user_code: None,
            expires_in: None,
        }
    }
}

/// How a sign-in stands.
#[derive(Serialize, ToSchema)]
pub(super) struct SignInState {
    /// Its id.
    id: String,
    /// The provider it signs in to.
    provider: String,
    /// `pending`; `completed` once its credential is stored; `failed`.
    status: &'static str,
    /// Why it failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    error: Option<String>,
}

/// What became of a cancellation.
#[derive(Serialize, ToSchema)]
pub(super) struct SignInCancellation {
    /// Whether the sign-in is gone and stores no credential; false where it had already ended
    /// or its credential was already being stored.
    cancelled: bool,
}

/// The address the browser ended on.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct PastedCallback {
    /// The whole address, with the `state` and the `code` or `error` of its query.
    redirect_url: String,
}

/// The receipt of a callback.
#[derive(Serialize, ToSchema)]
pub(super) struct CallbackReceipt {
    /// `ok`: the sign-in has the answer and goes on. Its own status tells how it ends.
    pub(super) status: &'static str,
}

/// The `{id}` of the path.
pub(super) struct SignInId(String);

impl FromRequestParts<Arc<Management>> for SignInId {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        path(parts, state).await.map(Self)
    }
}

fn unknown(state: &Management) -> AdminError {
    let detail = "no such sign-in: it was cancelled, has expired or never was";
    AdminError::new(state, 404, "not_found", detail)
}

/// Start a sign-in
///
/// Answers the provider's address to open. The sign-in then waits for the provider's answer
/// or approval; `GET` its id until it has ended. It is kept for 30 minutes.
#[utoipa::path(
    post,
    path = "/admin/v0/sign-ins",
    operation_id = "startSignIn",
    tag = "sign-ins",
    request_body(content = SignInRequest, description = "The provider."),
    responses(
        (status = 202, description = "The sign-in is pending.", body = StartedSignIn, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn start_sign_in(
    State(state): State<Arc<Management>>,
    AdminQuery(_): AdminQuery<NoQuery>,
    body: LimitedBody,
) -> Result<Response, AdminError> {
    let asked: SignInRequest = body.json(&state, None)?;
    let started = oauth::start(state.clone(), &asked.provider, asked.domain, asked.webui).await?;
    Ok(send(&state, StatusCode::ACCEPTED, &started, None))
}

/// Read a sign-in
///
/// How the sign-in stands. A finished one is kept for 30 minutes.
#[utoipa::path(
    get,
    path = "/admin/v0/sign-ins/{id}",
    operation_id = "getSignIn",
    tag = "sign-ins",
    params(("id" = String, Path, description = "Id of the sign-in.")),
    responses(
        (status = 200, description = "The sign-in.", body = SignInState, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
    ),
)]
pub(super) async fn get_sign_in(
    State(state): State<Arc<Management>>,
    SignInId(id): SignInId,
    AdminQuery(_): AdminQuery<NoQuery>,
) -> Result<Response, AdminError> {
    let found = state
        .oauth
        .state_of(&id)
        .and_then(|secret| state.oauth.details(&secret));
    let (provider, error, completed) = found.ok_or_else(|| unknown(&state))?;
    let body = SignInState {
        id,
        // The callback's name of the provider, not the one it is started by.
        provider: if provider == "anthropic" {
            "claude".to_owned()
        } else {
            provider
        },
        status: match (completed, error.is_empty()) {
            (true, _) => "completed",
            (false, true) => "pending",
            (false, false) => "failed",
        },
        error: Some(error).filter(|error| !error.is_empty()),
    };
    Ok(send(&state, StatusCode::OK, &body, None))
}

/// Cancel a sign-in
///
/// Ends a pending sign-in: an answer that comes later stores no credential. One that has
/// ended, or whose credential is being stored, stays as it is.
#[utoipa::path(
    delete,
    path = "/admin/v0/sign-ins/{id}",
    operation_id = "cancelSignIn",
    tag = "sign-ins",
    params(("id" = String, Path, description = "Id of the sign-in.")),
    responses(
        (status = 200, description = "Whether it was cancelled.", body = SignInCancellation, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
    ),
)]
pub(super) async fn cancel_sign_in(
    State(state): State<Arc<Management>>,
    SignInId(id): SignInId,
    AdminQuery(_): AdminQuery<NoQuery>,
) -> Result<Response, AdminError> {
    let secret = state.oauth.state_of(&id).ok_or_else(|| unknown(&state))?;
    let cancelled = state.oauth.cancel(&secret);
    Ok(send(&state, StatusCode::OK, &SignInCancellation { cancelled }, None))
}

/// Paste a callback address
///
/// Hands the sign-in the address that the browser ended on, for when that page did not load.
/// Its `state` has to be this sign-in's: with another one it is a callback that no sign-in
/// waits for. A sign-in takes one callback.
#[utoipa::path(
    post,
    path = "/admin/v0/sign-ins/{id}/callback",
    operation_id = "submitSignInCallback",
    tag = "sign-ins",
    params(("id" = String, Path, description = "Id of the sign-in.")),
    request_body(content = PastedCallback, description = "The address."),
    responses(
        (status = 200, description = "The sign-in has the answer.", body = CallbackReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
    ),
)]
pub(super) async fn submit_sign_in_callback(
    State(state): State<Arc<Management>>,
    SignInId(id): SignInId,
    AdminQuery(_): AdminQuery<NoQuery>,
    body: LimitedBody,
) -> Result<Response, AdminError> {
    let pasted: PastedCallback = body.json(&state, None)?;
    oauth::accept_pasted(&state, &id, pasted.redirect_url).map_err(|refused| match refused {
        oauth::Refused::Invalid(detail) => {
            let pointer = Some("/redirect_url");
            let refused = error_at(&state, 400, "invalid_callback", detail, None, pointer, &[]);
            AdminError(Box::new(refused))
        }
        oauth::Refused::Unknown => sign_in_callback::waits_for_none(&state),
        oauth::Refused::Ended(detail) => AdminError::new(&state, 409, "sign_in_not_pending", &detail),
    })?;
    Ok(send(&state, StatusCode::OK, &CallbackReceipt { status: "ok" }, None))
}

/// Bind Sign in with ChatGPT
///
/// Starts a sign-in that adds the tokens of Sign in with ChatGPT to a stored Codex
/// credential. It expires after 5 minutes, and fails when the document of the credential
/// changes meanwhile.
#[utoipa::path(
    post,
    path = "/admin/v0/sign-ins/siwc",
    operation_id = "startSiwcSignIn",
    tag = "sign-ins",
    request_body(content = SiwcSignInRequest, description = "The credential."),
    responses(
        (status = 202, description = "The sign-in is pending.", body = StartedSignIn, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn start_siwc_sign_in(
    State(state): State<Arc<Management>>,
    AdminQuery(_): AdminQuery<NoQuery>,
    body: LimitedBody,
) -> Result<Response, AdminError> {
    let asked: SiwcSignInRequest = body.json(&state, None)?;
    let started = siwc::bind(state.clone(), asked.name).await?;
    Ok(send(&state, StatusCode::ACCEPTED, &started, None))
}
