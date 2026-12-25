//! Which credential a request names, and what has to be stored for it to go on.

use std::sync::Arc;

use axum::extract::FromRequestParts;
use axum::http::{HeaderMap, HeaderName, header, request::Parts};

use crate::management::api::Management;
use crate::management::api::admin::{self, AdminError};
use crate::management::api::auth_files::Condition;

/// The `{id}` of the path, decoded.
pub(crate) struct CredentialId(pub(super) String);

impl FromRequestParts<Arc<Management>> for CredentialId {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        admin::extract::path(parts, state).await.map(Self)
    }
}

/// Whether `text` is a `document_hash`.
pub(super) fn is_hash(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The `If-Match` of a write to one document. `*` names no document, so it counts as absent.
fn if_match(state: &Management, headers: &HeaderMap) -> Result<Option<String>, AdminError> {
    let mut sent = headers.get_all(header::IF_MATCH).iter();
    let (Some(only), None) = (sent.next(), sent.next()) else {
        return match headers.contains_key(header::IF_MATCH) {
            true => Err(invalid_if_match(state)),
            false => Ok(None),
        };
    };
    let text = only.to_str().unwrap_or_default().trim();
    if text == "*" {
        return Ok(None);
    }
    let hash = text.strip_prefix('"').and_then(|text| text.strip_suffix('"'));
    let hash = hash.filter(|hash| is_hash(hash));
    hash.map(|hash| Some(hash.to_ascii_lowercase()))
        .ok_or_else(|| invalid_if_match(state))
}

fn invalid_if_match(state: &Management) -> AdminError {
    let detail = "If-Match must be one document_hash in double quotes";
    AdminError::new(state, 400, "invalid_if_match", detail)
}

fn required(state: &Management, detail: &str) -> AdminError {
    AdminError::new(state, 428, "precondition_required", detail)
}

/// The document that a `PATCH` or `DELETE` was decided on.
pub(crate) struct DocumentHash(pub(super) String);

impl FromRequestParts<Arc<Management>> for DocumentHash {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        let hash = if_match(state, &parts.headers)?;
        let missing = || required(state, "If-Match with the document_hash of the credential is required");
        hash.map(Self).ok_or_else(missing)
    }
}

/// What an upload may replace.
pub(crate) struct UploadCondition(pub(super) Condition);

impl FromRequestParts<Arc<Management>> for UploadCondition {
    type Rejection = AdminError;

    async fn from_request_parts(parts: &mut Parts, state: &Arc<Management>) -> Result<Self, AdminError> {
        const NEW: HeaderName = header::IF_NONE_MATCH;
        let hash = if_match(state, &parts.headers)?;
        let mut new = parts.headers.get_all(NEW).iter();
        match (hash, new.next(), new.next()) {
            (Some(hash), None, _) => Ok(Self(Condition::Replace(hash))),
            (None, Some(any), None) if any.as_bytes().trim_ascii() == b"*" => Ok(Self(Condition::New)),
            (None, None, _) => Err(required(
                state,
                "If-None-Match: * for new documents, or If-Match with the document_hash to replace, is required",
            )),
            _ => {
                let detail = "If-None-Match must be * and stand alone";
                Err(AdminError::new(state, 400, "invalid_if_none_match", detail))
            }
        }
    }
}
