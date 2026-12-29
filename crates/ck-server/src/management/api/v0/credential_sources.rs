//! `/admin/v0/credential-sources`: the raw credential documents, and their atomic batch
//! write.
//!
//! A document is named with its file name and addressed by the SHA-256 of its bytes, not
//! by a configuration revision: every item of a batch names that hash, or says that the
//! document is new. Only `?include_secrets=true` carries the original bytes, for a
//! client's merge and compare-and-swap.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine as _;
use ck_config::gostr::GoStr as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use utoipa::ToSchema;

use super::{Errors, Link, config_page};
use crate::management::api::admin::extract::{AdminQuery, LimitedBody};
use crate::management::api::admin::{AdminError, SENSITIVE, blocking, error_at, send};
use crate::management::api::{Management, auth_files};
use crate::store::credential_store::CredentialCommand;

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub(super) struct ListQuery {
    include_secrets: bool,
    limit: Option<NonZeroU32>,
    marker: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct BatchQuery {}

/// The raw credential documents.
#[derive(Serialize, ToSchema)]
pub(super) struct CredentialSources {
    /// Directory the server renders the documents in.
    auth_dir: String,
    /// The documents, in the order of their names.
    credential_sources: Vec<CredentialSource>,
    /// `next`, where more documents follow.
    links: Vec<Link>,
}

/// One raw credential document.
#[derive(Serialize, ToSchema)]
pub(super) struct CredentialSource {
    /// Its file name.
    name: String,
    /// The original bytes in base64, only where the request asks for secrets.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    data: Option<String>,
    /// SHA-256 of the bytes in hex: the `if_match` of a write to the document.
    sha256: String,
}

/// Documents to write and to delete, all or none.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct SourceBatch {
    /// Documents to create or replace.
    #[serde(default)]
    documents: Vec<CredentialDocument>,
    /// Documents to delete.
    #[serde(default)]
    deletions: Vec<SourceDeletion>,
}

/// A document to delete.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
struct SourceDeletion {
    /// Its file name.
    name: String,
    /// SHA-256 of the current raw document; required.
    if_match: Option<String>,
}

/// A document to write.
#[derive(Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(in crate::management::api) struct CredentialDocument {
    /// Its file name.
    pub(in crate::management::api) name: String,
    /// The bytes in base64, stored as they are.
    pub(in crate::management::api) data: String,
    /// SHA-256 of the current raw document, not a configuration revision. An item names
    /// this or `if_none_match`.
    pub(in crate::management::api) if_match: Option<String>,
    /// The document is new.
    #[serde(default)]
    pub(in crate::management::api) if_none_match: bool,
}

/// The receipt of a credential batch.
#[derive(Serialize, ToSchema)]
pub(super) struct CredentialBatchReceipt {
    /// `ok`.
    status: &'static str,
    /// How many documents were written.
    saved: usize,
    /// How many were deleted, where the batch deletes any.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    deleted: Option<usize>,
}

/// List the raw credential documents
///
/// One authorized immutable source view, including documents not yet parsed. The bytes
/// are answered only with `include_secrets=true`; without it each document has its name
/// and hash.
#[utoipa::path(
    get,
    path = "/admin/v0/credential-sources",
    operation_id = "listCredentialSources",
    tag = "credential-sources",
    params(
        ("include_secrets" = Option<bool>, Query, description = "Answer the original bytes of each document."),
        ("limit" = Option<u32>, Query, minimum = 1, description = "How many documents to answer at most."),
        ("marker" = Option<String>, Query, description = "Name of the last document of the previous page."),
    ),
    responses(
        (status = 200, description = "The documents.", body = CredentialSources, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn list_credential_sources(
    State(state): State<Arc<Management>>,
    AdminQuery(query): AdminQuery<ListQuery>,
) -> Result<Response, AdminError> {
    blocking(state, move |state| {
        let db = state.rt.store().credential_backend();
        let root = db.auth_dir();
        let mut documents = db
            .documents()
            .map_err(|_| AdminError::store(state))?
            .into_iter()
            .filter_map(|(path, bytes)| {
                let name = path.file_name()?.to_str()?;
                if path.parent() != Some(root.as_path()) || !auth_files::managed_name(name) {
                    return None;
                }
                Some((name.to_owned(), bytes))
            })
            .collect::<Vec<_>>();
        documents.sort_by(|a, b| a.0.cmp(&b.0));
        let (documents, next) = config_page::page(documents, query.limit, query.marker.as_deref(), |d| &d.0)
            .ok_or_else(|| AdminError::new(state, 400, "invalid_query", "no document has the marker's name"))?;
        let links = next.map(|marker| {
            let asked = [
                ("include_secrets", query.include_secrets.then(|| "true".to_owned())),
                ("limit", query.limit.map(|limit| limit.to_string())),
                ("marker", Some(marker)),
            ];
            config_page::link("next", "credential-sources", &asked)
        });
        let credential_sources = documents
            .into_iter()
            .map(|(name, bytes)| CredentialSource {
                name,
                data: query
                    .include_secrets
                    .then(|| base64::engine::general_purpose::STANDARD.encode(&bytes)),
                sha256: format!("{:x}", Sha256::digest(&bytes)),
            })
            .collect();
        let auth_dir = root.to_str().ok_or_else(|| AdminError::store(state))?.to_owned();
        let body = CredentialSources {
            auth_dir,
            credential_sources,
            links: links.into_iter().collect(),
        };
        Ok(send(state, StatusCode::OK, &body, None))
    })
    .await
}

/// The document or deletion at `pointer` names no hash and does not say that it is new.
fn unconditioned(state: &Management, pointer: &str) -> AdminError {
    let detail = "every item of a batch names the hash of its document, or says that it is new";
    let refused = error_at(state, 428, "precondition_required", detail, None, Some(pointer), &[]);
    AdminError(Box::new(refused))
}

fn hex_digest(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The documents with their paths and bytes, and the deletions as hash and path.
pub(in crate::management::api) type CredentialBatchParts =
    (Vec<(CredentialDocument, PathBuf, Vec<u8>)>, Vec<(String, PathBuf)>);

/// Refuses document `i` of a batch for a text in its name or note that is not accepted, and
/// for a proxy address the server cannot use.
fn refuse_document(state: &Management, i: usize, name: &str, path: &Path, bytes: &[u8]) -> Result<(), AdminError> {
    let refused = |code, detail, field: &str| {
        let pointer = format!("/documents/{i}/{field}");
        let refused = error_at(state, 400, code, detail, None, Some(&pointer), &[]);
        Err(AdminError(Box::new(refused)))
    };
    if auth_files::sensitive_name(state, name, path) {
        return refused("sensitive_value", SENSITIVE, "name");
    }
    if auth_files::sensitive_note(state, name, bytes) {
        return refused("sensitive_value", SENSITIVE, "note");
    }
    let invalid = "the server cannot use the value at the pointer";
    if let Some(detail) = auth_files::upload_proxy_error(state, name, bytes, invalid) {
        return refused("invalid_value", detail, "proxy_url");
    }
    Ok(())
}

/// The items of `batch` with the path of each, refused as a whole for a name, a hash or a
/// text that is not accepted and for an item without a condition.
fn accepted(state: &Management, batch: SourceBatch) -> Result<CredentialBatchParts, AdminError> {
    let invalid = || AdminError::new(state, 400, "invalid_credential_batch", "invalid credential batch");
    if batch.documents.is_empty() && batch.deletions.is_empty() {
        return Err(invalid());
    }
    let db = state.rt.store().credential_backend();
    let mut names = BTreeSet::new();
    let mut unique = |name: &str| {
        auth_files::managed_name(name)
            && names.insert(if cfg!(windows) {
                name.go_lower()
            } else {
                name.to_owned()
            })
    };
    let mut documents = Vec::with_capacity(batch.documents.len());
    for (i, document) in batch.documents.into_iter().enumerate() {
        let name = &document.name;
        if !unique(name) || (document.if_match.as_ref()).is_some_and(|hash| document.if_none_match || !hex_digest(hash))
        {
            return Err(invalid());
        }
        if document.if_match.is_none() && !document.if_none_match {
            return Err(unconditioned(state, &format!("/documents/{i}")));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&document.data)
            .map_err(|_| invalid())?;
        let path = db.auth_dir().join(name);
        refuse_document(state, i, name, &path, &bytes)?;
        documents.push((document, path, bytes));
    }
    let mut deletions = Vec::with_capacity(batch.deletions.len());
    for (i, deletion) in batch.deletions.into_iter().enumerate() {
        let name = &deletion.name;
        if !unique(name) || deletion.if_match.as_ref().is_some_and(|hash| !hex_digest(hash)) {
            return Err(invalid());
        }
        let path = db.auth_dir().join(name);
        let Some(hash) = deletion.if_match else {
            return Err(unconditioned(state, &format!("/deletions/{i}")));
        };
        deletions.push((hash, path));
    }
    Ok((documents, deletions))
}

/// Write and delete credential documents
///
/// The whole batch is committed, or nothing: a stale or a missing condition of one item
/// refuses all of them. A deletion waits for a refresh, then checks every hash again.
/// It returns 409 if retries are exhausted or shutdown ends the wait.
#[utoipa::path(
    post,
    path = "/admin/v0/credential-sources/batch",
    operation_id = "batchCredentialSources",
    tag = "credential-sources",
    request_body(content = SourceBatch, description = "The documents."),
    responses(
        (status = 200, description = "The receipt.", body = CredentialBatchReceipt, headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 409, response = Errors),
        (status = 412, response = Errors),
        (status = 428, response = Errors),
        (status = 500, response = Errors),
    ),
)]
pub(super) async fn batch_credential_sources(
    State(state): State<Arc<Management>>,
    AdminQuery(_): AdminQuery<BatchQuery>,
    body: LimitedBody,
) -> Result<Response, AdminError> {
    let batch: SourceBatch = body.json(&state, None)?;
    let parts = accepted(&state, batch)?;
    commit_credentials(&state, parts).await
}

/// Commits checked documents and deletions together, or nothing when a condition fails.
pub(in crate::management::api) async fn commit_credentials(
    state: &Arc<Management>,
    parts: CredentialBatchParts,
) -> Result<Response, AdminError> {
    let batch = Arc::new(parts);
    retry_busy(state, move |state| credential_batch_attempt(state, &batch)).await
}

/// Wait without the store or `disk` so the refresh can commit before we recheck the hashes.
pub(in crate::management::api) async fn retry_busy<T: Send + 'static>(
    state: &Arc<Management>,
    attempt: impl Fn(&Management) -> Result<BatchAttempt<T>, AdminError> + Send + Clone + 'static,
) -> Result<T, AdminError> {
    let mut deleting = false;
    for _ in 0..16 {
        let path = match blocking(state.clone(), attempt.clone()).await? {
            BatchAttempt::Done(result) => return Ok(result),
            BatchAttempt::Busy { path, deletion } => {
                deleting = deletion;
                path
            }
        };
        let lock = match state.rt.lock_codex_file(&path).await {
            Ok(lock) => lock,
            Err(_) if deleting && state.rt.codex_refreshes.shutdown.is_cancelled() => break,
            Err(_) => return Err(AdminError::store(state)),
        };
        ck_provider::codex_siwc_bind::unlock(&lock).map_err(|_| AdminError::store(state))?;
    }
    let (status, code, message) = if deleting {
        (409, "credential_busy", "credential refresh in progress; retry deletion")
    } else {
        (500, "store_failed", "the credential lock kept changing hands")
    };
    Err(AdminError::new(state, status, code, message))
}

pub(in crate::management::api) enum BatchAttempt<T = Response> {
    Done(T),
    /// A refresh holds the document lock; the refusal if waiting fails depends on the operation.
    Busy {
        path: PathBuf,
        deletion: bool,
    },
}

/// One all-or-nothing batch attempt under `disk` and the store command.
pub(super) fn credential_batch_attempt(
    state: &Management,
    parts: &CredentialBatchParts,
) -> Result<BatchAttempt, AdminError> {
    let _disk = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
    let (documents, deletions) = parts;
    let receipt = CredentialBatchReceipt {
        status: "ok",
        saved: documents.len(),
        deleted: (!deletions.is_empty()).then_some(deletions.len()),
    };
    match apply_credential_batch(state, documents, deletions, false)? {
        BatchAttempt::Done(()) => Ok(BatchAttempt::Done(send(state, StatusCode::OK, &receipt, None))),
        BatchAttempt::Busy { path, deletion } => Ok(BatchAttempt::Busy { path, deletion }),
    }
}

/// Deletion of one credential uses the same command, with its own missing and stale errors.
pub(in crate::management::api) fn delete_locked(
    state: &Management,
    id: &str,
    expected: &str,
) -> Result<BatchAttempt<()>, AdminError> {
    let target = auth_files::document_path(state, id).ok_or_else(|| auth_files::Refusal::missing().answer(state))?;
    apply_credential_batch(state, &[], &[(expected.to_owned(), target)], true)
}

pub(in crate::management::api) fn apply_credential_batch(
    state: &Management,
    documents: &[(CredentialDocument, PathBuf, Vec<u8>)],
    deletions: &[(String, PathBuf)],
    single_delete: bool,
) -> Result<BatchAttempt<()>, AdminError> {
    let db = state.rt.store().credential_backend();
    let mut command = db.command().map_err(|_| AdminError::store(state))?;
    // Every refresh of an existing document takes its lock and only then restores the
    // document through the store command, keeping the lock until its result commits. A
    // free lock probed under this command therefore means no refresh of that document
    // has started or can start before this commit, so the probe releases each lock at
    // once instead of keeping one descriptor per document. A held lock means a refresh
    // is in flight: give up the attempt and the store so that refresh can commit.
    for (path, deletion) in deletions
        .iter()
        .map(|(_, path)| (path, true))
        .chain(documents.iter().map(|(_, path, _)| (path, false)))
    {
        let lock = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(|_| AdminError::store(state))?;
        if !ck_provider::codex_siwc_bind::try_lock(&lock).map_err(|_| AdminError::store(state))? {
            return Ok(BatchAttempt::Busy {
                path: path.clone(),
                deletion,
            });
        }
        ck_provider::codex_siwc_bind::unlock(&lock).map_err(|_| AdminError::store(state))?;
    }
    #[cfg(test)]
    crate::testing::installation_effects::run(
        &db.auth_dir(),
        crate::testing::installation_effects::Stage::CredentialBatchProbed,
    )
    .map_err(|_| AdminError::store(state))?;
    let prepared = checked(state, &command, documents, deletions, single_delete)?;
    let mut changes: Vec<_> = documents
        .iter()
        .map(|(_, path, bytes)| (path.clone(), Some(bytes.as_slice())))
        .collect();
    changes.extend(deletions.iter().map(|(_, path)| (path.clone(), None)));
    // Validation is shared with upload, but this port preserves original bytes.
    command
        .apply_documents(&changes)
        .map_err(|_| AdminError::store(state))?;
    drop(command);
    publish(state, prepared, deletions);
    Ok(BatchAttempt::Done(()))
}

/// Whether `current` is the document of the hash `expected`.
fn holds(current: Option<&[u8]>, expected: &str) -> bool {
    current.is_some_and(|bytes| format!("{:x}", Sha256::digest(bytes)).eq_ignore_ascii_case(expected))
}

fn stale(state: &Management) -> AdminError {
    AdminError::new(state, 412, "precondition_failed", "a credential precondition failed")
}

/// Every document against its target and every item against its condition. Each document's
/// path, and whether it now backs a synthesized credential.
fn checked(
    state: &Management,
    command: &CredentialCommand<'_>,
    documents: &[(CredentialDocument, PathBuf, Vec<u8>)],
    deletions: &[(String, PathBuf)],
    single_delete: bool,
) -> Result<Vec<(PathBuf, bool)>, AdminError> {
    let mut prepared = Vec::with_capacity(documents.len());
    for (document, path, bytes) in documents {
        let (target, _, synthesized, _) =
            auth_files::prepare_upload(state, &document.name, bytes).map_err(|(invalid, _)| {
                if invalid {
                    AdminError::new(state, 400, "invalid_credential", "invalid credential document")
                } else {
                    AdminError::store(state)
                }
            })?;
        if target != *path {
            return Err(AdminError::new(
                state,
                400,
                "invalid_credential_target",
                "invalid managed target",
            ));
        }
        let current = command.read(path).map_err(|_| AdminError::store(state))?;
        let conflict = document.if_none_match && current.is_some()
            || document
                .if_match
                .as_ref()
                .is_some_and(|expected| !holds(current.as_deref(), expected));
        if conflict {
            return Err(stale(state));
        }
        prepared.push((path.clone(), synthesized.is_some()));
    }
    for (expected, path) in deletions {
        let current = command.read(path).map_err(|_| AdminError::store(state))?;
        if !holds(current.as_deref(), expected) {
            return Err(if !single_delete {
                stale(state)
            } else if current.is_none() {
                auth_files::Refusal::missing().answer(state)
            } else {
                auth_files::Refusal::changed().answer(state)
            });
        }
    }
    Ok(prepared)
}

/// Lets the running server take up what the batch committed.
fn publish(state: &Management, prepared: Vec<(PathBuf, bool)>, deletions: &[(String, PathBuf)]) {
    for path in prepared
        .iter()
        .map(|(path, _)| path)
        .chain(deletions.iter().map(|(_, path)| path))
    {
        state.oauth.invalidate_siwc(path);
    }
    {
        let mut fallbacks = state.fallbacks.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, path) in deletions {
            fallbacks.remove(path);
        }
        for (path, claimed) in prepared {
            if claimed {
                fallbacks.remove(&path);
            } else {
                fallbacks.insert(path);
            }
        }
    }
    state.reconcile_credentials(None);
    state.credential_changes.notify_one();
}

#[cfg(test)]
mod tests;
