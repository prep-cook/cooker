//! `/admin/v0/credentials/imports`: a credential from a file its provider issued.
//!
//! Needs no precondition: the file's project and account address name the document, so a
//! client cannot know which one it replaces, and an import gives that account the key of the
//! newest file.

use std::sync::{Arc, PoisonError};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use ck_provider::vertex_auth::{Upload, UploadError, import_upload};
use serde::Serialize;
use utoipa::ToSchema;
use utoipa::openapi::schema::{Object, ObjectBuilder, SchemaType};

use super::Errors;
use super::sign_ins::NoQuery;
use crate::http::body_limit;
use crate::management::api::admin::extract::AdminQuery;
use crate::management::api::admin::{AdminError, SENSITIVE, blocking, error_at, send};
use crate::management::api::multipart;
use crate::management::api::{Management, auth_files};

/// The form of an import.
#[derive(ToSchema)]
pub(super) struct CredentialImport {
    #[schema(schema_with = key_file)]
    file: Vec<u8>,
    /// Region to use the credential in; `us-central1` where it is left out.
    #[schema(nullable = false)]
    location: Option<String>,
}

/// A part that is a file has no `type`: `string` would make clients send text.
fn key_file() -> Object {
    ObjectBuilder::new()
        .schema_type(SchemaType::AnyValue)
        .content_media_type("application/octet-stream")
        .description(Some("The key file."))
        .build()
}

/// An imported Vertex service account.
#[derive(Serialize, ToSchema)]
pub(super) struct ImportedCredential {
    /// File name of the stored document.
    name: String,
    /// Project of the service account.
    project_id: String,
    /// Address of the service account; empty where the file has none.
    email: String,
    /// Region the credential is used in.
    location: String,
}

/// Import a Vertex service account
///
/// Stores the service account key file that Google Cloud issues. The document of a project
/// that was imported before is replaced and keeps its settings.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/imports",
    operation_id = "importCredential",
    tag = "credentials",
    request_body(
        content = CredentialImport,
        content_type = "multipart/form-data",
        description = "The key file and its region.",
    ),
    responses(
        (status = 200, description = "The stored credential.", body = ImportedCredential, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn import_credential(
    State(state): State<Arc<Management>>,
    AdminQuery(_): AdminQuery<NoQuery>,
    headers: HeaderMap,
    read: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> Result<Response, AdminError> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let too_large = || AdminError::new(&state, 413, "body_too_large", "request body exceeds the limit");
    let missing = || AdminError::new(&state, 400, "invalid_body", "a form with a file is required");
    let body = read.map_err(|e| {
        if body_limit::is_too_large(&e) {
            too_large()
        } else {
            missing()
        }
    })?;
    let mut form = multipart::form(content_type, &body).map_err(|_| missing())?;
    let file = form
        .files
        .iter_mut()
        .find(|(name, _)| name == "file")
        .and_then(|(_, files)| files.first_mut())
        .ok_or_else(missing)?;
    let sent = CredentialImport {
        file: std::mem::take(&mut file.body),
        location: form
            .values
            .iter()
            .find(|(name, _)| name == "location")
            .and_then(|(_, values)| values.first())
            .map(|value| String::from_utf8_lossy(value).into_owned()),
    };
    let stored = blocking(state.clone(), move |state| store(state, &sent)).await?;
    let name = stored.path.file_name().unwrap_or_default();
    let body = ImportedCredential {
        name: name.to_string_lossy().into_owned(),
        project_id: stored.project,
        email: stored.email,
        location: stored.location,
    };
    Ok(send(&state, StatusCode::OK, &body, None))
}

fn store(state: &Management, sent: &CredentialImport) -> Result<Upload, AdminError> {
    let invalid = |detail: &str| AdminError::new(state, 400, "invalid_credential", detail);
    let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
    let auth_dir = state.rt.config().auth_dir.clone();
    let location = sent.location.as_deref().unwrap_or_default().trim();
    let mut upload = import_upload(&auth_dir, &sent.file, location).map_err(|e| match e {
        UploadError::InvalidJson(_) => invalid("the file is not valid JSON"),
        UploadError::InvalidServiceAccount(e) => invalid(&e),
        UploadError::ProjectMissing => invalid("project_id missing"),
        UploadError::Save(_) => AdminError::store(state),
    })?;
    // The project and the address name the document.
    for (part, pointer) in [(&upload.project, "/project_id"), (&upload.email, "/client_email")] {
        if auth_files::sensitive_name(state, part, &upload.path) {
            let refused = error_at(state, 400, "sensitive_value", SENSITIVE, None, Some(pointer), &[]);
            return Err(AdminError(Box::new(refused)));
        }
    }
    state
        .rt
        .store()
        .credential_backend()
        .write_files(std::slice::from_ref(&upload.path.clone()), || {
            upload
                .write()
                .map_err(|_| anyhow::anyhow!("failed to write Vertex credential"))
        })
        .map_err(|_| AdminError::store(state))?;
    state.credential_changes.notify_one();
    state.reconcile_credentials(None);
    Ok(upload)
}
