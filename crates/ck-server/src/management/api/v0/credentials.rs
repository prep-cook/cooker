//! The credentials and the models they serve. A credential is named by its id
//! ([`Credential::id`]) as one percent-encoded path segment, so the `/` of a document outside
//! the credential directory is sent as `%2F`. An id that no loaded credential has is only
//! looked up as a file name in the credential directory, never as a path.
//!
//! What needs no precondition: a token refresh, which renews the tokens of the document as it
//! is now, and a cooldown reset, which ends waiting in memory and changes no document.

pub(super) mod batch;
mod conditions;
mod paging;
pub(super) mod test;
pub(in crate::management::api) mod types;

use std::sync::{Arc, PoisonError};

use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use ck_provider::credential::Credential as Held;
use ck_provider::credentials::auth_index;
use ck_provider::executors::Executors;
use ck_provider::gostr::GoStr as _;
use serde::Deserialize;
use utoipa::IntoParams;

use self::conditions::{CredentialId, DocumentHash, UploadCondition};
use self::paging::{PageQuery, page, skip_models};
use self::types::{
    CooldownReset, Credential, CredentialDetail, CredentialModel, CredentialModels, CredentialPatch, Credentials,
    ModelDefinitions, Uploaded,
};
use super::{Errors, Link};
use crate::http::body_limit;
use crate::management::api::admin::AdminError;
use crate::management::api::admin::extract::{AdminQuery, LimitedBody};
use crate::management::api::auth_files::{self, Committed, Refusal, Sent};
use crate::management::api::{Management, multipart};

/// Which credentials to list.
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(crate) struct CredentialsQuery {
    /// Only the credential with this id or file name.
    name: Option<String>,
    /// Only the credential with this `auth_index`.
    auth_index: Option<String>,
    /// The most items to send, from 1 to 1000. All of them without it.
    #[param(minimum = 1, maximum = 1000)]
    limit: Option<usize>,
    /// Where the page starts; copied from the `next` link.
    marker: Option<String>,
}

/// Which catalog to list.
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(crate) struct DefinitionsQuery {
    /// The channel, such as `claude`, `codex` or `gemini`; another provider's name lists the
    /// models that its credentials serve.
    channel: String,
    /// The most items to send, from 1 to 1000. All of them without it.
    #[param(minimum = 1, maximum = 1000)]
    limit: Option<usize>,
    /// Where the page starts; copied from the `next` link.
    marker: Option<String>,
}

/// The name of an uploaded document.
#[derive(Deserialize, IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(crate) struct UploadQuery {
    /// File name of the document, which ends in `.json`. A form names its files itself.
    name: Option<String>,
}

fn held(state: &Management, id: &str) -> Result<Arc<Held>, AdminError> {
    let found = state.rt.store().get(id);
    found.ok_or_else(|| Refusal::missing().answer(state))
}

enum View {
    Detail,
    Summary,
}

/// The credential `id` as it is now, with its hash as `ETag`.
fn answer(state: &Management, id: &str, view: View) -> Result<Response, AdminError> {
    let (all, digests) = state.rt.store().snapshot_with_source_digests();
    let found = all.iter().find(|c| c.id == id);
    let c = found.ok_or_else(|| Refusal::missing().answer(state))?;
    Ok(shown(
        state,
        c,
        auth_files::document_hash(state, c, digests.get(&c.revision)),
        view,
    ))
}

/// `c`, whose document has `hash`, with that as `ETag`.
fn shown(state: &Management, c: &Held, hash: Option<String>, view: View) -> Response {
    let etag = hash.as_deref().map(etag);
    let entry = auth_files::entry(state, c, hash);
    let mut response = match view {
        View::Detail => Json(auth_files::detail(entry, c)).into_response(),
        View::Summary => Json(entry).into_response(),
    };
    if let Some(etag) = etag {
        response.headers_mut().insert(header::ETAG, etag);
    }
    response
}

fn etag(hash: &str) -> HeaderValue {
    HeaderValue::try_from(format!("\"{hash}\"")).expect("hexadecimal digits")
}

/// Credentials
///
/// The credentials in the order of their ids, without a secret. API keys of the configuration
/// are not listed, nor is a disabled credential that lives in memory; both are still read by
/// their id.
#[utoipa::path(
    get,
    path = "/admin/v0/credentials",
    operation_id = "listCredentials",
    tag = "credentials",
    params(CredentialsQuery),
    responses(
        (status = 200, description = "The credentials.", body = Credentials,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn list(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<CredentialsQuery>,
) -> Result<Json<Credentials>, AdminError> {
    let observed_at = auth_files::now();
    let (all, digests) = state.rt.store().snapshot_with_source_digests();
    // Forget runtime-only credentials whose relay session ended.
    state
        .runtime_seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .retain(|id, _| all.iter().any(|c| auth_files::runtime_only(c) && c.id == *id));
    let trimmed = |value: &Option<String>| value.as_deref().map(str::trim).unwrap_or_default().to_owned();
    let (name, index) = (trimmed(&query.name), trimmed(&query.auth_index));
    let order = |id: &str| (id.go_lower(), id.to_owned());
    let after = query.marker.as_deref().map(order);
    let mut found: Vec<Arc<Held>> = all
        .into_iter()
        .filter(|c| auth_files::listed(c))
        .filter(|c| name.is_empty() || c.id == name || auth_files::file_name(c).as_deref() == Some(name.as_str()))
        .filter(|c| index.is_empty() || auth_index(c) == index)
        .filter(|c| after.as_ref().is_none_or(|after| order(&c.id) > *after))
        .collect();
    found.sort_by_cached_key(|c| order(&c.id));
    let filters = [
        ("name", query.name.as_deref()),
        ("auth_index", query.auth_index.as_deref()),
    ];
    let links = page(&state, &mut found, query.limit, |c| &c.id, &filters)?;
    let shown = |c: &Arc<Held>| {
        let hash = auth_files::document_hash(&state, c, digests.get(&c.revision));
        auth_files::entry(&state, c, hash)
    };
    Ok(Json(Credentials {
        credentials: found.iter().map(shown).collect(),
        links,
        observed_at,
    }))
}

/// Upload credentials
///
/// Stores one document that is the body, or the files of a form, together. `If-None-Match: *`
/// stores documents of new names; `If-Match` with the hash of the stored document replaces it
/// by the one file sent. If no file passes validation, the first refusal is the error. A 207
/// lists the files stored and gives the name, code and detail of each refusal.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials",
    operation_id = "uploadCredentials",
    tag = "credentials",
    params(
        UploadQuery,
        ("If-None-Match" = Option<String>, Header, description = "`*`: no document of these names is stored."),
        ("If-Match" = Option<String>, Header, description = "The quoted `document_hash` of the document to replace."),
    ),
    request_body(
        description = "The document, or a form whose files are documents.",
        content((Object = "application/json"), (Object = "multipart/form-data")),
    ),
    responses(
        (status = 200, description = "Every file is stored.", body = Uploaded,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 207, description = "Some files of the form are refused; the others are stored.", body = Uploaded,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 412, response = Errors),
        (status = 413, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn upload(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<UploadQuery>,
    UploadCondition(condition): UploadCondition,
    headers: HeaderMap,
    read: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response, AdminError> {
    let content_type = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let content_type = content_type.unwrap_or_default();
    let invalid = |detail: String| AdminError::new(&state, 400, "invalid_body", &detail);
    let unread = |rejection| {
        if body_limit::is_too_large(&rejection) {
            AdminError::new(&state, 413, "body_too_large", "request body exceeds the limit")
        } else {
            invalid("could not read request body".into())
        }
    };
    let body = read.map_err(unread)?;
    let sent = if multipart::is_form(content_type) {
        let files = multipart::form_files(content_type, &body).map_err(|e| {
            // A missing header separator can make the parser quote the credential document.
            let reason = e.split('"').next().unwrap_or_default().trim_end_matches([':', ' ']);
            invalid(format!("invalid multipart form: {reason}"))
        })?;
        Sent::Form(files)
    } else {
        Sent::Document(query.name.unwrap_or_default(), body)
    };
    let uploaded = auth_files::upload(&state, sent, condition).await?;
    let status = if uploaded.failed.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::MULTI_STATUS
    };
    Ok((status, Json(uploaded)).into_response())
}

/// Credential
///
/// One credential, without a secret, API keys of the configuration included.
#[utoipa::path(
    get,
    path = "/admin/v0/credentials/{id}",
    operation_id = "getCredential",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded.")),
    responses(
        (status = 200, description = "The credential.", body = CredentialDetail,
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("ETag" = String, description = "Its `document_hash`, quoted."),
            )),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn get(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
) -> Result<Response, AdminError> {
    answer(&state, &id, View::Detail)
}

/// Edit a credential
///
/// Writes fields into the credential document. An API key of the configuration takes
/// `disabled` alone. Return `$secret` unchanged to keep a masked proxy or header value.
/// A refused request setting has a JSON pointer to the field or member.
#[utoipa::path(
    patch,
    path = "/admin/v0/credentials/{id}",
    operation_id = "updateCredential",
    tag = "credentials",
    params(
        ("id" = String, Path, description = "Its `id`, percent-encoded."),
        ("If-Match" = String, Header, description = "The `document_hash` last read, quoted."),
    ),
    request_body = CredentialPatch,
    responses(
        (status = 200, description = "The credential after the edit.", body = CredentialDetail,
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("ETag" = String, description = "Its new `document_hash`, quoted."),
            )),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 413, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn patch(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
    DocumentHash(expected): DocumentHash,
    LimitedBody(body): LimitedBody,
) -> Result<Response, AdminError> {
    let edited = auth_files::patch(&state, id, expected, &body).await;
    let Committed { credential, hash } = edited.map_err(|refused| refused.answer(&state))?;
    Ok(shown(&state, &credential, Some(hash), View::Detail))
}

/// Delete a credential
///
/// A credential without a document is not found. The server waits for a refresh before
/// checking the hash again. It returns 409 if retries are exhausted or shutdown ends the wait.
#[utoipa::path(
    delete,
    path = "/admin/v0/credentials/{id}",
    operation_id = "deleteCredential",
    tag = "credentials",
    params(
        ("id" = String, Path, description = "Its `id`, percent-encoded."),
        ("If-Match" = String, Header, description = "The `document_hash` last read, quoted."),
    ),
    responses(
        (status = 204, description = "The credential is gone.",
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn delete(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
    DocumentHash(expected): DocumentHash,
) -> Result<StatusCode, AdminError> {
    auth_files::delete(&state, id, expected).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Models of a credential
///
/// List the models this credential would serve without exclusions. Excluded models count toward the page limit.
#[utoipa::path(
    get,
    path = "/admin/v0/credentials/{id}/models",
    operation_id = "listCredentialModels",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded."), PageQuery),
    responses(
        (status = 200, description = "The models.", body = CredentialModels,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn models(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
    AdminQuery(query): AdminQuery<PageQuery>,
) -> Result<Json<CredentialModels>, AdminError> {
    let snapshot = state.rt.routing_snapshot();
    let c = snapshot
        .credentials
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| Refusal::missing().answer(&state))?;
    let cfg = snapshot.view.config();
    let mut entries = auth_files::model_listing(&state, cfg, c);
    skip_models(&state, &mut entries, query.marker.as_deref(), |(m, _)| &m.id)?;
    let links = page(&state, &mut entries, query.limit, |(m, _)| &m.id, &[])?;
    let aliases = ck_provider::registry::dynamic::global_aliases(cfg);
    let models = entries
        .into_iter()
        .map(|(m, excluded)| CredentialModel {
            excluded,
            testable: !excluded && crate::flow::account_test::test_model(&aliases, c, &m).is_some(),
            id: m.id,
            display_name: m.display_name,
            kind: m.kind,
            owned_by: m.owned_by,
        })
        .collect();
    Ok(Json(CredentialModels { models, links }))
}

/// Download a credential
///
/// The stored document as it is, secrets included.
#[utoipa::path(
    get,
    path = "/admin/v0/credentials/{id}/download",
    operation_id = "downloadCredential",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded.")),
    responses(
        (status = 200, description = "The document.", body = Object, content_type = "application/json",
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("ETag" = String, description = "The hash of these bytes, quoted."),
                ("Content-Disposition" = String, description = "`attachment` with the file name."),
            )),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 500, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn download(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
) -> Result<Response, AdminError> {
    let found = auth_files::download(&state, id).await;
    let (name, bytes) = found.map_err(|refused| refused.answer(&state))?;
    let named = HeaderValue::from_bytes(format!("attachment; filename=\"{name}\"").as_bytes());
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
        (header::ETAG, etag(&auth_files::hash(&bytes))),
        (
            header::CONTENT_DISPOSITION,
            named.unwrap_or_else(|_| HeaderValue::from_static("attachment")),
        ),
    ];
    Ok((headers, bytes).into_response())
}

/// Refresh a credential
///
/// Renews the tokens of a credential now. Needs no precondition: it changes only the tokens of
/// the document as it is stored, and the answer has its hash. If the sign-in cannot be renewed,
/// returns 409 (`not_renewable`) without contacting the provider.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/{id}/refresh",
    operation_id = "refreshCredential",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded.")),
    responses(
        (status = 200, description = "The credential after renewal, without its tokens.", body = Credential,
            headers(
                ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
                ("ETag" = String, description = "Its `document_hash`, quoted."),
            )),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 409, response = Errors),
        (status = 502, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn refresh(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
) -> Result<Response, AdminError> {
    let credential = held(&state, &id)?;
    if !Executors::can_renew(&credential) {
        return Err(AdminError::new(
            &state,
            409,
            "not_renewable",
            "This credential cannot be renewed. Sign in again.",
        ));
    }
    match state.rt.refresh_credential(&id).await {
        Ok((c, Some(stored))) => Ok(shown(&state, &c, Some(auth_files::hex(&stored)), View::Summary)),
        // Nothing was stored, so the credential is what a read finds.
        Ok((_, None)) => answer(&state, &id, View::Summary),
        Err(failed) => {
            let reason = String::from_utf8_lossy(&failed.body).into_owned();
            let reason = ck_config::sensitive::masked(reason);
            Err(AdminError::new(&state, 502, "refresh_failed", &reason))
        }
    }
}

/// End the cooldowns of a credential
///
/// Lets a credential and its models be chosen again. Needs no precondition: it ends waiting in
/// memory and changes no document.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/{id}/cooldown/reset",
    operation_id = "resetCredentialCooldown",
    tag = "credentials",
    params(("id" = String, Path, description = "Its `id`, percent-encoded.")),
    responses(
        (status = 200, description = "What the reset covered.", body = CooldownReset,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 404, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn reset_cooldown(
    State(state): State<Arc<Management>>,
    CredentialId(id): CredentialId,
) -> Result<Json<CooldownReset>, AdminError> {
    let target = held(&state, &id)?;
    let models = end_cooldowns(&state, &target);
    Ok(Json(CooldownReset { models }))
}

/// Ends the cooldowns of `target`; returns what [`CooldownReset::models`] names.
pub(super) fn end_cooldowns(state: &Management, target: &Held) -> Vec<String> {
    let models = state.rt.store().reset_cooldowns(&target.id);
    if !models.is_empty() {
        return models;
    }
    // Go falls back to the models registered for the credential.
    let registered = auth_files::models_for(state, &state.rt.config(), target);
    registered.into_iter().map(|m| m.id).collect()
}

/// Model definitions
///
/// The model catalog of a channel, or the models that the credentials of a provider serve.
#[utoipa::path(
    get,
    path = "/admin/v0/models/definitions",
    operation_id = "listModelDefinitions",
    tag = "models",
    params(DefinitionsQuery),
    responses(
        (status = 200, description = "The models.", body = ModelDefinitions,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 401, response = Errors),
        (status = 403, response = Errors),
        (status = 503, response = Errors),
    ),
)]
pub(crate) async fn definitions(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<DefinitionsQuery>,
) -> Result<Json<ModelDefinitions>, AdminError> {
    let channel = query.channel.trim();
    let mut models = auth_files::definitions(&state, channel);
    if models.is_empty() {
        let detail = "no catalog and no credential has this channel";
        return Err(AdminError::new(&state, 400, "unknown_channel", detail));
    }
    skip_models(&state, &mut models, query.marker.as_deref(), |model| &model.id)?;
    let filters = [("channel", Some(query.channel.as_str()))];
    let links = page(&state, &mut models, query.limit, |model| &model.id, &filters)?;
    Ok(Json(ModelDefinitions {
        channel: channel.go_lower(),
        models,
        links,
    }))
}
