//! What the handlers under `/admin` share: the one error format, the headers of an
//! answer, the refusals of the config store and the blocking store work. The operations
//! are in [`super::v0`]; what they read from a request is in [`extract`].
//!
//! Responses never expose parser or database error text.

use std::sync::Arc;

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use super::Management;
use super::v0::{API_VERSION, ErrorObject, Errors};
use crate::observability::api::ADMIN_REQUEST_ID;
use crate::store::config_store::CommitError;

pub(crate) mod codes;
pub(super) mod extract;

pub(super) fn send(state: &Management, status: StatusCode, body: &impl Serialize, revision: Option<u64>) -> Response {
    let mut response = (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        encode(body),
    )
        .into_response();
    response.extensions_mut().insert(super::access::AdminResponse);
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(rev) = revision {
        headers.insert("x-ck-revision", rev.into());
    }
    headers.insert("x-ck-published-revision", state.published_rev().into());
    response
}

fn encode(body: &impl Serialize) -> String {
    serde_json::to_string(body).expect("a document of strings, numbers and maps")
}

pub(super) fn error_at(
    state: &Management,
    status: u16,
    code: &'static str,
    message: &str,
    resource: Option<&str>,
    pointer: Option<&str>,
    pointers: &[String],
) -> Response {
    send(
        state,
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        &error_body(status, code, message, resource, pointer, pointers),
        None,
    )
}

/// The one error format of `/admin`. `resource`, `pointer` and `pointers` appear
/// only where they apply.
fn error_body(
    status: u16,
    code: &'static str,
    detail: &str,
    resource: Option<&str>,
    pointer: Option<&str>,
    pointers: &[String],
) -> Errors {
    let title = codes::meaning(status, code);
    debug_assert!(title.is_some(), "unregistered error: {status} {code}");
    // A path or an id that was refused, or not found, is not repeated.
    let safe = |text: &&str| !ck_config::sensitive::found(text);
    let error = ErrorObject {
        request_id: ADMIN_REQUEST_ID.try_with(Clone::clone).unwrap_or_default(),
        code,
        status,
        title: title.unwrap_or_default(),
        detail: detail.to_owned(),
        links: Vec::new(),
        verify: None,
        resource: resource.filter(safe).map(str::to_owned),
        pointer: pointer.filter(safe).map(str::to_owned),
        pointers: pointers.iter().filter(|p| safe(&p.as_str())).cloned().collect(),
    };
    Errors { errors: vec![error] }
}

/// An error answered outside the handlers, before the management key is checked: it
/// carries no revision headers.
fn outside(status: StatusCode, code: &'static str, detail: &str) -> Response {
    let body = error_body(status.as_u16(), code, detail, None, None, &[]);
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("application/json")),
        (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
    ];
    (status, headers, encode(&body)).into_response()
}

/// A path or method under `/admin` that no route answers.
pub(super) fn unknown_route() -> Response {
    outside(
        StatusCode::NOT_FOUND,
        "unknown_route",
        "no route answers this path and method",
    )
}

/// A `/admin/v0` request that names another version of the API than this server's.
pub(super) fn version_mismatch() -> Response {
    let detail = format!("this server speaks Ck-API-Version {API_VERSION}; send that value once, or no such header");
    outside(StatusCode::NOT_ACCEPTABLE, "api.version_mismatch", &detail)
}

/// A declared body length over `server.max-request-body-bytes`, refused before routing.
pub(crate) fn body_too_large() -> Response {
    let status = StatusCode::PAYLOAD_TOO_LARGE;
    outside(status, "body_too_large", "request body exceeds the limit")
}

pub(super) fn error(state: &Management, status: u16, code: &'static str, message: &str) -> Response {
    error_at(state, status, code, message, None, None, &[])
}

/// Extractor and handler failures share the guard's response contract.
pub(crate) struct AdminError(pub(super) Box<Response>);

impl AdminError {
    pub(super) fn new(state: &Management, status: u16, code: &'static str, message: &str) -> Self {
        Self(Box::new(error(state, status, code, message)))
    }

    pub(super) fn quota_verification(state: &Management, verify: Option<String>) -> Self {
        let mut body = error_body(
            502,
            "quota.verification_required",
            "verify the account before fetching its quota",
            None,
            None,
            &[],
        );
        body.errors[0].verify = verify;
        Self(Box::new(send(state, StatusCode::BAD_GATEWAY, &body, None)))
    }

    pub(super) fn store(state: &Management) -> Self {
        Self::new(
            state,
            500,
            "store_failed",
            "the config store could not complete the request",
        )
    }

    pub(super) fn import(state: &Management, e: crate::store::config_store::resources::ImportError) -> Self {
        let message = match e.code {
            "invalid_body" => "invalid JSON request body",
            "invalid_export" => "unsupported config export format or version",
            "unknown_kind" => "unknown resource kind",
            _ => "the configuration is invalid",
        };
        Self(Box::new(error_at(
            state,
            e.status,
            e.code,
            message,
            e.fault.resource.as_deref(),
            e.fault.pointer.as_deref(),
            &e.fault.pointers,
        )))
    }
}

impl IntoResponse for AdminError {
    fn into_response(self) -> Response {
        *self.0
    }
}

pub(super) const SENSITIVE: &str = "the text at the pointer holds a secret or a card number; remove it";

pub(super) const PASSKEY_EXISTS: &str = "the passkey is already enrolled";
pub(super) const PASSKEY_LIMIT: &str = "as many passkeys as the server keeps are enrolled; delete one first";

pub(super) fn fail(state: &Management, e: &CommitError) -> AdminError {
    // Neither parser diagnostics nor SQLite errors are safe to return or log: they
    // can include the submitted secret or a stored spec. Keep structured locations.
    if e.status >= 500 {
        tracing::error!(code = e.code, "admin config operation failed");
    }
    let message = match e.code {
        "precondition_failed" | "already_exists" => "a precondition did not match the stored configuration",
        "not_found" => "the resource or revision does not exist",
        "unknown_kind" => "unknown resource kind",
        "read_only_field" => "the request changes a read-only field",
        "invalid_path" => "the configuration path is invalid",
        "invalid_move" => "give either before or after, not both",
        "unordered_kind" => "only list resources can be reordered",
        "invalid_config" => "the configuration is invalid",
        "sensitive_value" => SENSITIVE,
        "invalid_value" if e.fault.message == ck_config::resources::REENTER_PASSWORD => {
            ck_config::resources::REENTER_PASSWORD
        }
        "invalid_value" => "the server cannot use the value at the pointer",
        "duplicate_key" => "another client key entry holds the value at the pointer",
        "passkey_exists" => PASSKEY_EXISTS,
        "passkey_limit" => PASSKEY_LIMIT,
        "secret_destination_changed" => {
            "the secret destination changed; resend the secret values at the indicated pointers"
        }
        _ => "the config store could not complete the request",
    };
    AdminError(Box::new(error_at(
        state,
        e.status,
        e.code,
        message,
        e.fault.resource.as_deref(),
        e.fault.pointer.as_deref(),
        &e.fault.pointers,
    )))
}

/// Runs synchronous file and store work off the async runtime.
pub(super) async fn blocking<T: Send + 'static>(
    state: Arc<Management>,
    f: impl FnOnce(&Management) -> Result<T, AdminError> + Send + 'static,
) -> Result<T, AdminError> {
    let fallback = state.clone();
    // A blocking thread does not inherit the request's task; its errors name it too.
    let id = ADMIN_REQUEST_ID.try_with(Clone::clone).unwrap_or_default();
    state
        .work
        .clone()
        .spawn_blocking(move || ADMIN_REQUEST_ID.sync_scope(id, || f(&state)))
        .await
        .map_err(|_| AdminError::store(&fallback))?
}
