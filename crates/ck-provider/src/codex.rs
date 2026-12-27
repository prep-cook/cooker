//! Codex executor: OpenAI Responses on the ChatGPT Codex backend, with an OAuth token
//! (bearer + `Chatgpt-Account-Id`) or a configured API key (`codex-api-key`).
//!
//! HTTP paths port codex_executor_execute.go and codex_executor_stream.go. The WebSocket
//! upstream lives in `codex_ws`.

use crate::rawjson;
use std::sync::Arc;
use std::time::Instant;

use crate::credential::{AccountId, Credential, MetadataPatch};
use crate::exec::{ExecError, ExecRequest, ExecResponse, ExecStream, FailureScope, Operation, ResponseBody};
use crate::format::Format;
use bytes::Bytes;
use chrono::Utc;
use ck_config::Config;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::codex_capture::Wire;
use crate::codex_oauth::CodexOAuth;
use crate::codex_quota::QuotaSignals;
use crate::codex_request::{self as request, Call, Settings, View};
use crate::codex_response::{self as response, Bootstrap, Processor};

pub use crate::codex_request::DEFAULT_BASE_URL;
pub use crate::codex_ws::{Next, Successor, TurnControl};

mod alpha;
#[cfg(test)]
use alpha::rewrite_alpha_search_model;
pub use alpha::sanitize_alpha_search;
pub(crate) use alpha::{ALPHA_SEARCH_MAX_RESPONSE, AlphaCall};
mod output;
pub(crate) use output::events;
use output::{client_stream, non_stream_output};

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

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        if req.operation == Operation::CountTokens {
            return count_tokens(&req, cfg);
        }
        check_response_format(&req)?;
        crate::codex_siwc::require_token(credential)?;
        let view = View::for_request(credential, cfg).with_session(explicit_session(&req));
        let settings = Settings::scoped(cfg, &view);
        match (req.alt.as_deref(), req.stream) {
            (Some("responses/compact"), true) => Err(ExecError::local(
                400,
                FailureScope::Request,
                "streaming not supported for /responses/compact",
            )),
            (Some("responses/compact"), false) => self.compact(&view, &settings, req).await,
            (_, true) => self.stream_with_session(&view, &settings, req, None).await,
            (_, false) => self.buffered(&view, &settings, req).await,
        }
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

    /// [`Self::open`], then the body: SSE framed into events, anything else read whole.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn send(
        &self,
        view: &View<'_>,
        settings: &Settings,
        url: String,
        headers: HeaderMap,
        body: String,
        replay: &crate::codex_replay::Scope,
        wire: &Wire,
        error_body: ErrorBody,
    ) -> Result<ExecResponse, ExecError> {
        let upstream = self
            .open(view, settings, url, headers, body, replay, wire, error_body, None)
            .await?;
        let (status, headers) = (upstream.status, upstream.headers);
        let sse = headers
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.starts_with("text/event-stream"));
        let body = if sse {
            ResponseBody::Stream(crate::upstream::framed(upstream.body))
        } else {
            match crate::proxy::read_all(upstream.body, usize::MAX, false).await {
                Ok(body) => ResponseBody::Buffered(body),
                Err(error) => {
                    wire.exec_error(&error);
                    return Err(error);
                }
            }
        };
        Ok(ExecResponse { status, headers, body })
    }

    /// HTTP streaming. `ws_session` is the downstream WebSocket connection when an HTTP
    /// credential serves a WebSocket client (Go's execution session id).
    pub(crate) async fn stream_with_session(
        &self,
        view: &View<'_>,
        settings: &Settings,
        req: ExecRequest,
        ws_session: Option<&str>,
    ) -> Result<ExecResponse, ExecError> {
        let model = request::base_model(&req.model).to_owned();
        let request::Shaped {
            body,
            optimized: restore,
            finalize,
            ..
        } = request::shape(&req, view, settings, Call::Stream)?;
        let (body, scope) = crate::codex_replay::apply(&self.replay, &req, &view.credential.id, body);
        let (body, cache) = request::prompt_cache(&req, body, ws_session, false);
        let body = finalize.apply(&req, settings, request::sanitize_input_ids(body))?;
        report_request(&req, Format::Codex, &body);
        let headers = request::http_headers(view, settings, &req.headers, &body, &model, cache.as_deref(), true);
        let url = format!("{}/responses", view.base_url);
        let started = Instant::now();
        let wire = Wire::new(req.capture(), view.credential);
        let res = self
            .send(
                view,
                settings,
                url,
                headers,
                body.clone(),
                &scope,
                &wire,
                ErrorBody::Strict,
            )
            .await?;
        let upstream = events(res.body);
        let processor = Processor::new(request::is_native(&req), settings.model_level_cooling)
            .grok_keepalive(&req.headers)
            .restoring(restore)
            .replaying(self.replay.clone(), scope)
            .reporting(req.usage.clone())
            .capturing(wire);
        let stream = if settings.bootstrap_buffering {
            match response::bootstrap(upstream, processor, settings.bootstrap_timeout, started).await {
                Bootstrap::Reject(error) => return Err(error),
                Bootstrap::Stream(stream) => stream,
            }
        } else {
            response::processed(upstream, processor, 0)
        };
        Ok(ExecResponse {
            status: res.status,
            headers: res.headers,
            body: ResponseBody::Stream(client_stream(&req, &body, stream)),
        })
    }

    async fn buffered(
        &self,
        view: &View<'_>,
        settings: &Settings,
        req: ExecRequest,
    ) -> Result<ExecResponse, ExecError> {
        let model = request::base_model(&req.model).to_owned();
        let request::Shaped {
            body,
            optimized: restore,
            finalize,
            ..
        } = request::shape(&req, view, settings, Call::NonStream)?;
        let (body, scope) = crate::codex_replay::apply(&self.replay, &req, &view.credential.id, body);
        let (body, cache) = request::prompt_cache(&req, body, None, false);
        let body = finalize.apply(&req, settings, request::sanitize_input_ids(body))?;
        report_request(&req, Format::Codex, &body);
        let headers = request::http_headers(view, settings, &req.headers, &body, &model, cache.as_deref(), true);
        let url = format!("{}/responses", view.base_url);
        let wire = Wire::new(req.capture(), view.credential);
        async {
            let res = self
                .open(
                    view,
                    settings,
                    url,
                    headers,
                    body.clone(),
                    &scope,
                    &wire,
                    ErrorBody::Lossy,
                    None,
                )
                .await?;
            // Go reads the whole body (`io.ReadAll`, whatever its type), records every
            // byte that arrived, then parses it, a read error's partial tail included.
            let mut upstream = res.body;
            let (mut data, mut failed) = (Vec::new(), None);
            while let Some(chunk) = upstream.next().await {
                match chunk {
                    Ok(chunk) => data.extend_from_slice(&chunk),
                    Err(error) => {
                        failed = Some(error);
                        break;
                    }
                }
            }
            wire.chunk(&data);
            let mut processor = Processor::new(false, settings.model_level_cooling)
                .restoring(restore)
                .replaying(self.replay.clone(), scope)
                .reporting(req.usage.clone());
            // `bytes.Split(data, "\n")`: every line in order, an unterminated tail included.
            if let Some(completed) = processor.buffered(&data)? {
                return Ok(ExecResponse {
                    status: res.status,
                    headers: res.headers,
                    body: ResponseBody::Buffered(non_stream_output(&req, &body, &completed, Format::Codex)?),
                });
            }
            if let Some(error) = failed {
                wire.exec_error(&error);
            }
            Err(response::request_scoped(408, response::INCOMPLETE_MESSAGE))
        }
        .await
    }

    async fn compact(&self, view: &View<'_>, settings: &Settings, req: ExecRequest) -> Result<ExecResponse, ExecError> {
        let model = request::base_model(&req.model).to_owned();
        let request::Shaped {
            body,
            optimized: restore,
            finalize,
            ..
        } = request::shape(&req, view, settings, Call::Compact)?;
        let (body, cache) = request::prompt_cache(&req, body, None, false);
        let body = finalize.apply(&req, settings, request::sanitize_input_ids(body))?;
        report_request(&req, Format::OpenAIResponse, &body);
        let headers = request::http_headers(view, settings, &req.headers, &body, &model, cache.as_deref(), false);
        let url = format!("{}/responses/compact", view.base_url);
        let wire = Wire::new(req.capture(), view.credential);
        let res = self
            .send(
                view,
                settings,
                url,
                headers,
                body.clone(),
                &Default::default(),
                &wire,
                ErrorBody::Lossy,
            )
            .await
            .map_err(compact_error)?;
        let data = match res.body {
            ResponseBody::Buffered(bytes) => bytes,
            ResponseBody::Stream(mut stream) => {
                let mut out = Vec::new();
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) => out.extend_from_slice(&event),
                        Err(error) => {
                            wire.exec_error(&error);
                            return Err(compact_error(error));
                        }
                    }
                }
                Bytes::from(out)
            }
        };
        wire.chunk(&data);
        let text = String::from_utf8_lossy(&data);
        let text = response::restore(&text, restore);
        if req.usage.enabled() {
            // Go publishes `ParseOpenAIUsage` of the restored compaction body.
            req.usage.response_body(Format::OpenAIResponse, text.as_bytes());
        }
        Ok(ExecResponse {
            status: res.status,
            headers: res.headers,
            body: ResponseBody::Buffered(non_stream_output(&req, &body, &text, Format::OpenAIResponse)?),
        })
    }
}

/// `CountTokens` (codex_executor_tokens.go): no local tokenizer: refused like a destination without a token-counting endpoint.
fn count_tokens(_req: &ExecRequest, _cfg: &Config) -> Result<ExecResponse, ExecError> {
    Err(crate::pipeline::local_count_refused())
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

/// Go `SetTranslatedReasoningEffort`: the finalized upstream payload (prompt-cache key
/// set, input IDs sanitized), for the usage record's reasoning effort (c7b4d573).
pub(crate) fn report_request(req: &ExecRequest, upstream: Format, body: &str) {
    if req.usage.enabled() {
        req.usage.request(upstream, body.as_bytes());
    }
}

/// Go's request-context session for `$CPA-SESSION-ID` headers.
pub(crate) fn explicit_session(req: &ExecRequest) -> Option<String> {
    crate::session::cpa_session_id(req.session.as_deref())
}

fn check_response_format(req: &ExecRequest) -> Result<(), ExecError> {
    let identity = matches!(req.response_format, Format::Codex | Format::OpenAIResponse);
    if identity || crate::xlate::pair(req.response_format, Format::Codex).is_some() {
        return Ok(());
    }
    Err(ExecError::local(
        501,
        FailureScope::Request,
        format!(
            "codex -> {} response translation is not registered",
            req.response_format.as_str()
        ),
    ))
}

#[cfg(test)]
#[path = "codex_tests.rs"]
mod tests;
