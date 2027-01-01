//! xAI Grok (internal/runtime/executor/xai_executor*.go): the Responses API reached with
//! an API key at `api.x.ai` or with a Grok OAuth token at the Grok CLI chat proxy, plus
//! Responses compact and the media APIs.
//!
//! The credentials, endpoints and headers; `xai_exec` sends the requests. Request shaping
//! lives in xai_request, response rewrites in xai_response and reasoning replay in
//! xai_replay.

use std::sync::Arc;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::ExecError;
use crate::gostr::GoStr;
use crate::json::{self as gj};
use ck_config::Config;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::openai_compat_http::{self as wire, Clients, GoHeaders};
use crate::openai_compat_payload as compat;
use crate::xai_auth::{self, CLI_CHAT_PROXY_BASE_URL, DEFAULT_API_BASE_URL, metadata_string};
use crate::xai_replay as replay;

mod headers;
pub(crate) use headers::{endpoint, headers_for, path_escape, request_headers, scoped};

pub const PROVIDER: &str = "xai";

/// `scanner.Buffer(nil, 52_428_800)`.
pub(crate) const MAX_LINE: usize = 52_428_800;
/// Keep in sync with the Grok CLI version the chat proxy expects (`xaiClientVersionValue`).
pub(crate) const CLIENT_VERSION: &str = "1.0.122";

/// Go `url.Parse(raw)` succeeds with an `http` or `https` scheme and a host (the video
/// content URL check of the videos handler).
pub fn is_http_url(raw: &str) -> bool {
    crate::endpoint_url::parse(raw)
        .is_ok_and(|u| matches!(u.scheme.as_str(), "http" | "https") && !(u.hostname.is_empty() && u.port.is_empty()))
}

pub struct XaiExecutor {
    pub(crate) clients: Clients,
    pub(crate) replay: Arc<replay::Store>,
    /// The upstream Responses WebSocket sessions (xai_ws.rs).
    pub(crate) ws: Arc<crate::xai_ws::Ws>,
    /// Media and deferred jobs this process created or charged (xai_media.rs).
    pub(crate) jobs: crate::xai_media::JobTable,
}

impl Default for XaiExecutor {
    fn default() -> Self {
        Self {
            clients: Clients::default().timed(),
            replay: Default::default(),
            ws: Default::default(),
            jobs: Default::default(),
        }
    }
}

// --- credentials and endpoints (xai_executor_request.go) ---------------------------------

fn attribute<'a>(c: &'a Credential, key: &str) -> &'a str {
    c.attributes.get(key).map_or("", |v| v.trim())
}

/// `xaiCreds`: the bearer token and configured base URL.
pub(crate) fn creds(c: &Credential) -> (String, String) {
    let mut token = attribute(c, "api_key").to_owned();
    let mut base = attribute(c, "base_url").to_owned();
    if token.is_empty() {
        token = metadata_string(c, "access_token");
    }
    if base.is_empty() {
        base = metadata_string(c, "base_url");
    }
    (token, base)
}

/// `strconv.ParseBool`.
pub(crate) fn parse_bool(raw: &str) -> Option<bool> {
    match raw {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// `xaiUsingAPI`: the official API path for chat and media. OAuth defaults to the Grok
/// CLI chat proxy.
pub(crate) fn using_api(c: &Credential) -> bool {
    if let Some(value) = parse_bool(attribute(c, "using_api")) {
        return value;
    }
    match c.metadata.get("using_api") {
        Some(serde_json::Value::Bool(b)) => return *b,
        Some(serde_json::Value::String(s)) => {
            if let Some(value) = parse_bool(s.trim()) {
                return value;
            }
        }
        _ => {}
    }
    let kind = attribute(c, "auth_kind");
    if !kind.is_empty() {
        return !kind.go_eq_fold("oauth");
    }
    !metadata_string(c, "auth_kind").go_eq_fold("oauth")
}

fn normalize_base(url: &str) -> &str {
    url.trim().trim_end_matches('/')
}

fn is_default_api(url: &str) -> bool {
    normalize_base(url) == normalize_base(DEFAULT_API_BASE_URL)
}

fn is_cli_chat_proxy(url: &str) -> bool {
    normalize_base(url) == normalize_base(CLI_CHAT_PROXY_BASE_URL)
}

/// `xaiChatBaseURL`: chat and media. Without `using_api` an empty or default base URL
/// becomes the CLI chat proxy; an explicit other base URL is kept.
pub(crate) fn chat_base_url(c: &Credential) -> String {
    let (_, base) = creds(c);
    if using_api(c) {
        return if base.is_empty() {
            DEFAULT_API_BASE_URL.to_owned()
        } else {
            base
        };
    }
    if !base.is_empty() && !is_default_api(&base) {
        return base;
    }
    CLI_CHAT_PROXY_BASE_URL.to_owned()
}

/// Compaction and tokenization use the native API instead of the chat proxy.
pub(crate) fn compact_base_url(c: &Credential) -> String {
    let (_, base) = creds(c);
    if base.is_empty() || is_cli_chat_proxy(&base) {
        DEFAULT_API_BASE_URL.to_owned()
    } else {
        base
    }
}

/// Voice runs on the native API, even when the sign-in uses the chat proxy.
pub fn supports_voice(c: &Credential) -> bool {
    if c.provider != PROVIDER {
        return false;
    }
    let (token, base) = creds(c);
    let Some(kind) = crate::registry::dynamic::auth_kind(c) else {
        return false;
    };
    if token.is_empty() {
        return false;
    }
    #[cfg(any(test, feature = "testing"))]
    if url::Url::parse(&base).is_ok_and(|url| matches!(url.host_str(), Some("127.0.0.1" | "[::1]"))) {
        return true;
    }
    base.is_empty() || is_default_api(&base) || (kind == "oauth" && is_cli_chat_proxy(&base))
}

fn voice_url(credential: &Credential, model: &str) -> String {
    let base = compact_base_url(credential).replacen("http", "ws", 1);
    crate::codex_live::direct_url(&base, model)
}

impl XaiExecutor {
    /// Client headers and other subprotocols stay here: they may carry a downstream key. A browser
    /// that offers `realtime` needs it answered, and xAI selects it.
    pub async fn voice_websocket(
        &self,
        credential: &Credential,
        cfg: &Config,
        model: &str,
        realtime: bool,
    ) -> Result<crate::codex_live::LiveSocket, crate::codex_live::DialError> {
        use crate::codex_live::{DialError, dial};
        use http::{HeaderValue, header};

        let (token, _) = creds(credential);
        let bearer = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| DialError {
            response: None,
            status: Some(401),
            message: "Invalid Grok credential".into(),
        })?;
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, bearer);
        headers.insert(header::USER_AGENT, HeaderValue::from_static("cooker"));
        if realtime {
            headers.insert(header::SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static("realtime"));
        }
        let client = self.clients.for_credential(credential, scoped(credential, cfg));
        dial(client, &voice_url(credential, model), headers).await
    }
}

/// `TrackHTTPClient` on a response: the first body byte marks TTFT (the caller marked
/// the round-trip start before sending).
pub(crate) fn track_first_byte(mut upstream: wire::Upstream, usage: &crate::exec::UsageSink) -> wire::Upstream {
    if usage.enabled() {
        let usage = usage.clone();
        let mut marked = false;
        upstream.body = upstream
            .body
            .inspect(move |chunk| {
                if !marked && chunk.as_ref().is_ok_and(|b| !b.is_empty()) {
                    marked = true;
                    usage.first_byte();
                }
            })
            .boxed();
    }
    upstream
}

/// `xaiRemoveInputItemsByType`: the input array is always rebuilt.
pub(crate) fn remove_input_items(mut body: Vec<u8>, item_type: &str) -> Vec<u8> {
    let input = gj::get(&body, "input");
    if !input.is_array() {
        return body;
    }
    let kept: Vec<Vec<u8>> = input
        .array()
        .iter()
        .filter(|item| &*item.get("type").bytes() != item_type.as_bytes())
        .map(|item| item.raw().to_vec())
        .collect();
    let mut raw = b"[".to_vec();
    raw.extend_from_slice(&kept.join(&b","[..]));
    raw.push(b']');
    gj::set_raw(&mut body, "input", raw);
    body
}

impl XaiExecutor {
    /// Uses `client` for credentials without a proxy (tests pass a plain client).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: Clients::new(client),
            ..Self::default()
        }
    }

    /// Takes `address` for a public one in the check of a video's address (tests run the upstream
    /// on loopback).
    pub fn taking_for_public(mut self, address: std::net::IpAddr) -> Self {
        self.clients = self.clients.taking_for_public(address);
        self
    }

    /// Set the shared capacity for image, video and deferred Chat jobs in tests.
    pub fn with_job_capacity(mut self, capacity: usize) -> Self {
        self.jobs = crate::xai_media::JobTable::with_clock(std::sync::Arc::new(std::time::Instant::now), capacity);
        self
    }

    /// Background refresh when a refresh token is close to expiry.
    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        xai_auth::needs_refresh(credential, now)
    }

    /// `XAIExecutor.Refresh` through the credential's proxy.
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        let auth = xai_auth::XaiAuth::new(self.clients.for_credential(credential, cfg));
        xai_auth::refresh(&auth, credential).await
    }

    /// Closes the upstream socket the client connection `id` holds.
    pub fn close_session(&self, id: &str) {
        self.ws.close(id);
    }
}

#[cfg(test)]
#[path = "xai_tests.rs"]
mod tests;
