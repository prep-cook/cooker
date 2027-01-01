//! OpenAI-compatible upstreams (internal/runtime/executor/openai_compat_executor.go):
//! configured providers reached with a bearer API key at `base_url`, speaking Chat
//! Completions, Responses compact and the Images API.

use std::time::SystemTime;

use crate::credential::Credential;
use crate::exec::{ExecError, FailureScope};
use bytes::Bytes;
use ck_config::Config;

use crate::json as gj;
use crate::multipart;
use crate::openai_compat_http::Clients;
use crate::openai_compat_payload as payload;
use crate::upstream::scope_for;

pub const USER_AGENT: &str = "cooker";
/// `scanner.Buffer(nil, 52_428_800)`.
pub(crate) const MAX_LINE: usize = 52_428_800;

/// Providers this executor serves: `openai-compatibility` and `openai-compatible-<name>`
/// (util.OpenAICompatibleProviderKey).
pub fn handles(provider: &str) -> bool {
    provider == "openai-compatibility" || provider.starts_with("openai-compatible-")
}

/// Whether the upstream host or model identifies DeepSeek.
pub fn is_deepseek(base_url: &str, model: &str) -> bool {
    model.trim().starts_with("deepseek") || deepseek_host(base_url)
}

pub(crate) fn deepseek_host(base_url: &str) -> bool {
    url::Url::parse(base_url).is_ok_and(|url| url.host_str() == Some("api.deepseek.com"))
}

#[derive(Default)]
pub struct OpenAICompatExecutor {
    clients: Clients,
    // Only proved Chat routes. Fixed entry size, no retained header values or API keys.
    pub(crate) chat_routes: std::sync::Mutex<std::collections::HashSet<[u8; 32]>>,
}

/// A plain Go error (no status code): no status, scope or retry semantics, which the
/// server models as a transport fault; Go's handler answers 500 with its text.
pub(crate) fn plain_err(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Transport, message)
}

/// `statusErr{code, msg}`: an empty message reads `status N`.
pub(crate) fn status_err(status: u16, message: impl Into<String>) -> ExecError {
    let message = message.into();
    let message = if message.is_empty() {
        format!("status {status}")
    } else {
        message
    };
    ExecError::local(status, scope_for(status), message)
}

/// `newOpenAICompatStatusError`: the upstream's status and its body as received, an empty or
/// non-UTF-8 one included; the retry hint is read from the headers and body, never rewritten.
pub(crate) fn status_error(status: u16, headers: http::HeaderMap, body: Bytes) -> ExecError {
    let retry_after = payload::retry_after(status, &headers, &body, SystemTime::now());
    ExecError {
        status,
        scope: scope_for(status),
        body,
        headers: Box::new(headers),
        retry_after,
        direct: false,
        addon: None,
        upstream: true,
        stream_failure: None,
        reported_error: None,
    }
}

pub(crate) fn credentials(credential: &Credential) -> (String, String) {
    let attr = |k: &str| {
        credential
            .attributes
            .get(k)
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    (attr("base_url"), attr("api_key"))
}

pub(crate) fn missing_base_url() -> ExecError {
    ExecError::local(401, FailureScope::Credential, "missing provider baseURL")
}

/// `strings.TrimSuffix(baseURL, "/") + path`: one slash only, like Go.
pub(crate) fn endpoint(base_url: &str, path: &str) -> String {
    format!("{}{path}", base_url.strip_suffix('/').unwrap_or(base_url))
}

impl OpenAICompatExecutor {
    /// Uses `client` for credentials without a proxy (tests pass a plain client).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: Clients::new(client),
            chat_routes: Default::default(),
        }
    }

    /// The HTTP client of `credential`'s effective proxy.
    pub(crate) fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.for_credential(credential, cfg)
    }
}

/// `prepareOpenAICompatImagesPayload`.
pub(crate) fn prepare_images_payload(
    body: &[u8],
    model: &str,
    content_type: &str,
    stream: bool,
) -> Result<(Bytes, String), ExecError> {
    if crate::json::std_valid(body) {
        let mut body = body.to_vec();
        if !model.is_empty() {
            payload::set_str_if_different(&mut body, "model", model);
        }
        if stream {
            payload::set_bool_if_different(&mut body, "stream", true);
        } else {
            gj::delete(&mut body, "stream");
        }
        return Ok((Bytes::from(body), "application/json".into()));
    }
    let Some(boundary) = multipart::boundary(content_type) else {
        return Ok((Bytes::copy_from_slice(body), content_type.to_owned()));
    };
    // Go returns a plain error here; the handler answers 500.
    let boundary = boundary.map_err(plain_err)?;
    let form =
        multipart::read_form(body, &boundary).map_err(|e| plain_err(format!("read multipart form failed: {e}")))?;
    let (out, content_type) = multipart::rewrite_images_form(&form, model, stream, false);
    Ok((Bytes::from(out), content_type))
}

#[cfg(test)]
#[path = "openai_compat_tests.rs"]
mod tests;
