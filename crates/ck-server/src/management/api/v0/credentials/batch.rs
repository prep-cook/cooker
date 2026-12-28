//! Several credentials changed by one request, all of them or none.

use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::response::Json;

use super::conditions::is_hash;
use super::types::{BatchResult, CredentialBatch, CredentialDeletion};
use crate::management::api::Management;
use crate::management::api::admin::AdminError;
use crate::management::api::admin::extract::LimitedBody;
use crate::management::api::auth_files::{self, Refusal, Switch};
use crate::management::api::v0::{Errors, credential_sources};

/// The hash that an item of a batch names.
fn named_hash(state: &Management, hash: Option<String>) -> Result<String, AdminError> {
    let Some(hash) = hash else {
        let detail = "every item needs the document_hash of its credential";
        return Err(AdminError::new(state, 428, "precondition_required", detail));
    };
    if !is_hash(&hash) {
        return Err(invalid(state, "document_hash must be 64 hexadecimal digits"));
    }
    Ok(hash.to_ascii_lowercase())
}

fn invalid(state: &Management, detail: &str) -> AdminError {
    AdminError::new(state, 400, "invalid_credential_batch", detail)
}

const TWICE: &str = "a credential is named twice";

/// Delete or switch credentials
///
/// Deletes the named credentials together, or switches them off or on together. When one hash
/// is not that of the stored document, nothing is changed. A deletion waits for a refresh,
/// then checks every hash again. It returns 409 if retries are exhausted or shutdown ends the wait.
#[utoipa::path(
    post,
    path = "/admin/v0/credentials/batch",
    operation_id = "batchCredentials",
    tag = "credentials",
    request_body = CredentialBatch,
    responses(
        (status = 200, description = "All of them are changed.", body = BatchResult,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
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
pub(crate) async fn batch(
    State(state): State<Arc<Management>>,
    body: LimitedBody,
) -> Result<Json<BatchResult>, AdminError> {
    let CredentialBatch { deletions, updates } = body.json(&state, None)?;
    if deletions.is_empty() == updates.is_empty() {
        return Err(invalid(&state, "name credentials in either deletions or updates"));
    }
    if !deletions.is_empty() {
        let deleted = delete(&state, deletions).await?;
        return Ok(Json(BatchResult { deleted, updated: 0 }));
    }
    let mut switches: Vec<Switch> = Vec::new();
    for update in updates {
        let expected = named_hash(&state, update.document_hash)?;
        if switches.iter().any(|named| named.id == update.id) {
            return Err(invalid(&state, TWICE));
        }
        switches.push(Switch {
            id: update.id,
            expected,
            disabled: update.disabled,
        });
    }
    let updated = switches.len();
    let switched = auth_files::switch_all(&state, switches).await;
    switched.map_err(|refused| refused.answer(&state))?;
    Ok(Json(BatchResult { deleted: 0, updated }))
}

async fn delete(state: &Arc<Management>, named: Vec<CredentialDeletion>) -> Result<usize, AdminError> {
    let mut deletions: Vec<(String, PathBuf)> = Vec::new();
    for deletion in named {
        let if_match = named_hash(state, deletion.document_hash)?;
        let path = auth_files::document_path(state, &deletion.id);
        let path = path.ok_or_else(|| Refusal::missing().answer(state))?;
        if deletions.iter().any(|(_, named)| *named == path) {
            return Err(invalid(state, TWICE));
        }
        deletions.push((if_match, path));
    }
    let deleted = deletions.len();
    credential_sources::commit_credentials(state, (Vec::new(), deletions)).await?;
    Ok(deleted)
}
