//! Codex executor: OpenAI Responses on the ChatGPT Codex backend, with an OAuth token
//! (bearer + `Chatgpt-Account-Id`) or a configured API key (`codex-api-key`).
//!
//! The credential, transport and failure side, which `codex_exec` calls. The WebSocket
//! upstream lives in `codex_ws`.

use crate::rawjson;
use std::sync::Arc;

use crate::credential::{AccountId, Credential, MetadataPatch};
use crate::exec::{ExecError, FailureScope};
use bytes::Bytes;
use chrono::Utc;
use ck_config::Config;
use http::HeaderMap;

use crate::codex_capture::Wire;
use crate::codex_oauth::CodexOAuth;
use crate::codex_quota::QuotaSignals;
use crate::codex_request::{self as request, Settings, View};
use crate::codex_response as response;

pub use crate::codex_request::DEFAULT_BASE_URL;
pub use crate::codex_ws::{Next, Successor, TurnControl};

mod alpha;
#[cfg(test)]
use alpha::rewrite_alpha_search_model;
pub use alpha::sanitize_alpha_search;
pub(crate) use alpha::{ALPHA_SEARCH_MAX_RESPONSE, AlphaCall};

pub struct CodexExecutor {
    /// Chrome profile for chatgpt.com, Go's standard transport elsewhere, per proxy.
    pub(crate) transport: crate::codex_tls::Transport,
    oauth: CodexOAuth,
    quota: Arc<QuotaSignals>,
    /// Upstream Responses WebSocket sockets per downstream session.
    pub(crate) ws: Arc<crate::codex_ws::Pool>,
    /// Claude clients' reasoning replay (process-wide in Go).
    pub(crate) replay: Arc<crate::codex_replay::Cache>,
    /// Base for OAuth Alpha Search, which Go never derives from credential attributes.
    alpha_base_url: String,
    /// Live call, sideband and hangup URLs (`codex_live`).
    pub(crate) live: crate::codex_live::Endpoints,
}

/// The production executor. Construction only fails if the TLS backend cannot initialise.
impl Default for CodexExecutor {
    fn default() -> Self {
        Self::new().expect("codex HTTP client")
    }
}

impl CodexExecutor {
    /// Production transports: uTLS Chrome for chatgpt.com, Go's standard transport
    /// elsewhere, both per effective proxy (crate::proxy). Token refreshes use the
    /// standard transport for the credential's effective proxy.
    pub fn new() -> wreq::Result<Self> {
        Ok(Self::with_transport(
            crate::codex_tls::Transport::new(crate::proxy::Hooks::default()),
            CodexOAuth::new(crate::proxy::default_client()),
        ))
    }

    /// Caller-built transports. Tests pass a plain client and an OAuth service pointed at
    /// a local mock so nothing reaches OpenAI. Unproxied non-chatgpt.com requests use
    /// `client`.
    pub fn with_client(client: wreq::Client, oauth: CodexOAuth) -> Self {
        Self::with_transport(crate::codex_tls::Transport::with_default(client), oauth)
    }

    fn with_transport(transport: crate::codex_tls::Transport, oauth: CodexOAuth) -> Self {
        Self {
            transport,
            oauth,
            quota: Arc::default(),
            ws: Default::default(),
            replay: Arc::default(),
            alpha_base_url: DEFAULT_BASE_URL.into(),
            live: Default::default(),
        }
    }

    /// Test hook: where OAuth Alpha Search requests go.
    pub fn with_alpha_base_url(mut self, base: impl Into<String>) -> Self {
        self.alpha_base_url = base.into().trim_end_matches('/').to_owned();
        self
    }

    /// Passive quota snapshots per credential, for the management API.
    pub fn quota(&self) -> &QuotaSignals {
        &self.quota
    }

    pub(crate) fn quota_handle(&self) -> Arc<QuotaSignals> {
        self.quota.clone()
    }

    /// Whether `credential` keeps upstream state on a WebSocket (Go:
    /// `websocketUpstreamSupportsIncrementalInput`).
    pub fn upstream_websocket(credential: &Credential) -> bool {
        View::new(credential).websockets()
    }

    /// Releases the session's upstream socket (downstream connection ended).
    pub fn close_session(&self, id: &str) {
        self.ws.close(id);
    }

    /// Refresh due: the outer tokens under Go's 96h Codex lead, or the Sign in with
    /// ChatGPT partition under its 5-minute lead (Go `shouldRefresh`), unless its refresh token is
    /// in doubt ([`CodexOAuth::due_partitions`]). Cheap and side-effect free.
    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<Utc>) -> bool {
        self.oauth.due_partitions(credential, now) != (false, false)
    }

    /// The refresh grants for `credential`, on the client its proxy selects
    /// (`NewCodexAuthWithProxyURL(cfg, auth.ProxyURL)`: the credential's proxy, then the
    /// global one, on Go's standard transport).
    pub fn refresher(&self, credential: &Credential, cfg: &Config) -> crate::codex_refresh::Refresher {
        let proxy = crate::proxy::Proxy::effective(credential, cfg);
        crate::codex_refresh::Refresher::new(self.oauth.with_client(self.transport.standard(&proxy)))
    }

    /// [`crate::codex_refresh::Refresher::prepare`].
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        self.refresher(credential, cfg).prepare(credential).await
    }

    /// [`crate::codex_refresh::Refresher::refresh_now`].
    pub async fn refresh_now(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        self.refresher(credential, cfg).refresh_now(credential).await
    }

    /// [`crate::codex_refresh::Refresher::refresh_all`].
    pub async fn refresh_all(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        self.refresher(credential, cfg).refresh_all(credential).await
    }

    /// Go's `http.Client.Do` through the Codex transport: the client is picked per hop
    /// (Chrome for chatgpt.com, Go's standard transport elsewhere), redirects are
    /// followed like Go's, and gzip is undone only when the transport asked for it.
    pub(crate) async fn post(
        &self,
        view: &View<'_>,
        url: &str,
        headers: &HeaderMap,
        body: Bytes,
        timing: Option<&crate::exec::UsageSink>,
    ) -> Result<crate::proxy::Upstream, ExecError> {
        let transport = &self.transport;
        let (proxy, keep_alive, handshake) = (&view.proxy, view.chatgpt_keep_alive, view.handshake);
        let route = |hop: &url::Url| {
            Ok(crate::proxy::Route {
                client: transport.for_url(hop.as_str(), proxy, keep_alive, handshake),
                order: None,
            })
        };
        crate::proxy::send_routed(&route, url, go_headers(headers), body, None, timing).await
    }

    /// One POST to the Codex backend, captured as Go's call sites record it: the
    /// request, a transport error, the response metadata and an error body. A non-2xx
    /// answer is the returned error; success bodies are read (and recorded) by the
    /// caller as its Go call site does.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn open(
        &self,
        view: &View<'_>,
        settings: &Settings,
        url: String,
        headers: HeaderMap,
        mut body: String,
        replay: &crate::codex_replay::Scope,
        wire: &Wire,
        error_body: ErrorBody,
        timing: Option<&crate::exec::UsageSink>,
    ) -> Result<crate::proxy::Upstream, ExecError> {
        // The shaped body names the base model, the key of per-model quota snapshots.
        let model = rawjson::get(&body, "model").str().to_owned();
        wire.request(&url, &headers, body.as_bytes());
        // Edits in place keep the buffer a body started with, and the transport holds it
        // for the whole exchange.
        body.shrink_to_fit();
        let mut upstream = match self.post(view, &url, &headers, Bytes::from(body), timing).await {
            Ok(upstream) => upstream,
            Err(error) => {
                // ponytail: the text is this executor's transport message, not net/http's
                // `Post "<url>": ...`.
                wire.exec_error(&error);
                return Err(error);
            }
        };
        wire.metadata(upstream.status, &upstream.headers);
        self.quota
            .observe(&AccountId::of(view.credential), &model, &upstream.headers);
        let status = upstream.status;
        upstream.headers.remove(http::header::CONTENT_ENCODING);
        upstream.headers.remove(http::header::CONTENT_LENGTH);
        if !(200..300).contains(&status) {
            let lossy = error_body == ErrorBody::Lossy;
            let body = match crate::proxy::read_all(upstream.body, crate::proxy::MAX_ERROR_BODY, lossy).await {
                Ok(body) => body,
                Err(error) => {
                    wire.exec_error(&error);
                    return Err(error);
                }
            };
            let body = response::without_error_headers(&body);
            wire.chunk(&body);
            crate::codex_replay::clear_on_invalid_signature(&self.replay, replay, status, &body);
            return Err(response::status_error(
                status,
                &body,
                upstream.headers,
                settings.model_level_cooling,
            ));
        }
        Ok(upstream)
    }
}

/// Go's compact policy (`isResponsesCompactRequestFaultError`,
/// `isResponsesCompactAvailabilityNeutralError`): an upstream without compact support must
/// not cool ordinary Responses traffic. Request faults stop the request; other failures
/// except auth/payment/quota fail over without cooldown.
// ponytail: Go also exempts Cloudflare challenges and invalid_grant bodies from both rules;
// those classifiers are not ported.
pub(crate) fn compact_error(mut error: ExecError) -> ExecError {
    let credential_quota = error.status == 429 && error.scope == FailureScope::Credential;
    if credential_quota || matches!(error.status, 401 | 402 | 403 | 429) || error.scope == FailureScope::Transport {
        return error;
    }
    let body = String::from_utf8_lossy(&error.body);
    error.scope = if matches!(error.status, 400 | 404 | 405 | 409 | 413 | 422 | 501)
        || response::request_fault(error.status, &body)
    {
        FailureScope::Request
    } else {
        FailureScope::Transport
    };
    error
}

/// The shaped headers as Go's `http.Header`: canonical keys, values in order. Go's
/// transport adds `Accept-Encoding: gzip` itself unless a header already set it.
/// How a call site reads a non-2xx body: Go's Execute and compact ignore a read error
/// (`b, _ := io.ReadAll`) and report what arrived; its stream and Images paths record the
/// read error and return it instead.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ErrorBody {
    Lossy,
    Strict,
}

fn go_headers(headers: &HeaderMap) -> crate::proxy::GoHeaders {
    let mut out = crate::proxy::GoHeaders::new();
    for (name, value) in headers {
        out.add_raw(
            &crate::proxy::canonical_header(name.as_str()),
            String::from_utf8_lossy(value.as_bytes()),
        );
    }
    out
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
