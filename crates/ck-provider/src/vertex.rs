//! Vertex AI (internal/runtime/executor/gemini_vertex_executor.go): credentials, URLs and
//! the request and response edits the executor (`vertex_exec`) makes.
//!
//! Two credential kinds:
//! - Imported service-account files (`type: vertex`, `-vertex-import`): every request
//!   first exchanges a signed JWT for an access token (`vertex_auth`), then calls
//!   `https://<location>-aiplatform.googleapis.com` (or the global host) under
//!   `/v1/projects/<project>/locations/<location>/publishers/google/models/<model>`.
//! - API keys (`api-keys.vertex`, or a file credential's `access_token`): `x-goog-api-key`
//!   at `<base-url>/v1/publishers/google/models/<model>`, base URL used as configured.

use std::collections::BTreeMap;

use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope};
use crate::json::{self as gj, GoValue};
use ck_config::Config;
use ck_config::gostr::GoStr;
use serde_json::{Map, Value};

use crate::proxy::{GoClients, Hooks, Proxy};
use crate::types::status_err;
use crate::{vertex_auth, vertex_openapi};

mod imagen;
pub(crate) use imagen::{imagen_request, imagen_response, is_imagen};
mod urls;
pub(crate) use urls::{check_url, ends_in_version, models_url, normalized_location, regional_base};
mod openapi;
pub(crate) use openapi::{OpenApiKey, openapi_route};

pub const PROVIDER: &str = "vertex";
const API_VERSION: &str = "v1";
const DEFAULT_API_KEY_BASE: &str = "https://aiplatform.googleapis.com";
const DEFAULT_LOCATION: &str = "us-central1";

pub struct VertexExecutor {
    clients: GoClients,
    /// Unix seconds for the JWT `iat` (tests pin it to Go's recorded clock).
    now: fn() -> i64,
}

fn system_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

impl Default for VertexExecutor {
    fn default() -> Self {
        Self::with_hooks(Hooks::default(), system_now)
    }
}

/// How one request authenticates.
pub(crate) enum Auth {
    /// `x-goog-api-key` at `base` (empty: the global endpoint).
    ApiKey { key: String, base: String },
    ServiceAccount {
        project: String,
        location: String,
        account: Map<String, Value>,
    },
}

/// A Go error without a status code: the handler answers it with 500.
fn plain_error(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Credential, message)
}

/// `vertexAPICreds`: the `api_key` and `base_url` attributes as stored, else the file's
/// `access_token`.
pub(crate) fn api_creds(credential: &Credential) -> (String, String) {
    let attr = |k: &str| credential.attributes.get(k).cloned().unwrap_or_default();
    let mut key = attr("api_key");
    if key.is_empty() {
        key = credential.str("access_token").unwrap_or_default().to_owned();
    }
    (key, attr("base_url"))
}

/// `vertexCreds`: project (`project_id`, then `project`), location (default
/// us-central1) and the normalized service account.
fn service_account(credential: &Credential) -> Result<Auth, ExecError> {
    let text = |k: &str| credential.str(k).map(str::trim).unwrap_or_default().to_owned();
    let mut project = text("project_id");
    if project.is_empty() {
        project = text("project");
    }
    if project.is_empty() {
        return Err(plain_error("vertex executor: missing project_id in credentials"));
    }
    let location = normalized_location(credential.str("location").unwrap_or_default()).to_owned();
    let Some(Value::Object(account)) = credential.metadata.get("service_account") else {
        return Err(plain_error("vertex executor: missing service_account in credentials"));
    };
    let account =
        vertex_auth::normalize_service_account(account).map_err(|e| plain_error(format!("vertex executor: {e}")))?;
    Ok(Auth::ServiceAccount {
        project,
        location,
        account,
    })
}

pub(crate) fn auth_for(credential: &Credential) -> Result<Auth, ExecError> {
    let (key, base) = api_creds(credential);
    if key.is_empty() {
        return service_account(credential);
    }
    Ok(Auth::ApiKey { key, base })
}

/// gjson's `String()` as Go's `json.Marshal` writes it back: each invalid UTF-8 byte
/// becomes U+FFFD.
fn go_string(value: &gj::Res<'_>) -> String {
    let bytes = value.bytes();
    let mut out = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(std::iter::repeat_n('\u{FFFD}', chunk.invalid().len()));
    }
    out
}

/// Deletes `id` from every `functionCall` and `functionResponse` part of `contents`, which
/// Vertex refuses; calls and responses still pair by order and name.
pub(crate) fn strip_call_ids(body: Vec<u8>) -> Vec<u8> {
    let contents = gj::get(&body, "contents");
    if !contents.is_array() {
        return body;
    }
    let items = contents.array();
    let has_ids = items.iter().any(|c| {
        let parts = c.get("parts");
        parts.is_array()
            && parts
                .array()
                .iter()
                .any(|p| p.get("functionCall.id").exists() || p.get("functionResponse.id").exists())
    });
    if !has_ids {
        return body;
    }
    let mut changed = false;
    let mut out_items: Vec<Vec<u8>> = Vec::with_capacity(items.len());
    for content in &items {
        let parts = content.get("parts");
        if !parts.is_array() {
            out_items.push(content.raw().to_vec());
            continue;
        }
        let mut parts_changed = false;
        let mut part_items = Vec::new();
        for part in parts.array() {
            let mut raw = part.raw().to_vec();
            for path in ["functionCall.id", "functionResponse.id"] {
                if part.get(path).exists()
                    && let Ok(updated) = gj::try_delete(&raw, path)
                {
                    raw = updated;
                    parts_changed = true;
                }
            }
            part_items.push(raw);
        }
        let mut raw = content.raw().to_vec();
        if parts_changed && let Ok(updated) = gj::try_set_raw(&raw, "parts", gj::join(&part_items)) {
            raw = updated;
            changed = true;
        }
        out_items.push(raw);
    }
    if !changed {
        return body;
    }
    gj::try_set_raw(&body, "contents", gj::join(&out_items)).unwrap_or(body)
}

impl VertexExecutor {
    /// Tests pass trust and resolve hooks and a fixed clock.
    pub fn with_hooks(hooks: Hooks, now: fn() -> i64) -> Self {
        Self {
            clients: GoClients::new(hooks),
            now,
        }
    }

    pub(crate) fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.get(&Proxy::effective(credential, cfg))
    }

    /// A fresh access token for `account`, which may be empty. The token exchange uses the
    /// credential's proxy, like the model request; a failure is logged without any token.
    pub(crate) async fn mint(&self, client: &wreq::Client, account: &Map<String, Value>) -> Result<String, ExecError> {
        vertex_auth::access_token(client, account, (self.now)())
            .await
            .map_err(|cause| {
                tracing::error!(%cause, "vertex executor: access token error");
                status_err(500, format!("token exchange failed: {cause}"))
            })
    }
}

/// `type` values the import flag writes and the executor serves.
pub fn handles(provider: &str) -> bool {
    provider == PROVIDER
}

#[cfg(test)]
#[path = "vertex_tests.rs"]
mod tests;
