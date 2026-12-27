//! xAI Grok (internal/runtime/executor/xai_executor*.go): the Responses API reached with
//! an API key at `api.x.ai` or with a Grok OAuth token at the Grok CLI chat proxy, plus
//! Responses compact, token counting and the image and video APIs.
//!
//! Chat always streams upstream (`/responses` with `stream: true`); a non-streaming
//! client gets the translated terminal event. Request shaping lives in xai_request,
//! response rewrites in xai_response and reasoning replay in xai_replay.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::Arc;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, ExecRequest, ExecResponse, ExecStream, Operation, ResponseBody};
use crate::format::Format;
use crate::gostr::{GoStr, trim_space};
use crate::json::{self as gj};
use crate::xlate::{ResponseCtx, StreamTranslator};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::gemini_stream::ClaudeInputTokens;
use crate::openai_compat::status_err;
use crate::openai_compat_http::{self as wire, Clients, GoHeaders};
use crate::openai_compat_payload::{self as compat, ensure_responses_usage_details};
use crate::xai_auth::{self, CLI_CHAT_PROXY_BASE_URL, DEFAULT_API_BASE_URL, metadata_string};
use crate::xai_replay::{self as replay, ReplayScope};
use crate::xai_request::{self as request, Prepared};
use crate::xai_response::{self as response, NamespaceRestorer, OutputItems, text};
use crate::xlate::apply_patch_responses as apply_patch;

mod headers;
pub(crate) use headers::{endpoint, path_escape, plain_headers, request_headers, scoped};
mod pipeline;
use pipeline::{Pipeline, buffered};

pub const PROVIDER: &str = "xai";

pub(crate) const COMPACT_ALT: &str = "responses/compact";
/// `scanner.Buffer(nil, 52_428_800)`.
pub(crate) const MAX_LINE: usize = 52_428_800;
const DISCONNECTED: &str = "xai stream error: stream disconnected before response.completed or response.incomplete";
/// Keep in sync with the Grok CLI version the chat proxy expects (`xaiClientVersionValue`).
const CLIENT_VERSION: &str = "1.0.44";

/// Go `url.Parse(raw)` succeeds with an `http` or `https` scheme and a host (the video
/// content URL check of the videos handler).
pub fn is_http_url(raw: &str) -> bool {
    crate::xai_url::parse(raw)
        .is_ok_and(|u| matches!(u.scheme.as_str(), "http" | "https") && !(u.hostname.is_empty() && u.port.is_empty()))
}

/// Rewrites upstream URLs (tests point the fixed xAI hosts at a local mock).
type UrlRewrite = Arc<dyn Fn(&str) -> String + Send + Sync>;

#[derive(Default)]
pub struct XaiExecutor {
    pub(crate) clients: Clients,
    pub(crate) replay: Arc<replay::Store>,
    rewrite: Option<UrlRewrite>,
    /// The upstream Responses WebSocket sessions (xai_ws.rs).
    pub(crate) ws: Arc<crate::xai_ws::Ws>,
    /// Media and deferred jobs this process created or charged (xai_media.rs).
    pub(crate) jobs: crate::xai_media::VideoJobs,
}

pub(crate) fn apply_patch_error() -> ExecError {
    status_err(502, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR)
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

/// `xaiCompactBaseURL`: the chat proxy has no `/responses/compact`.
pub(crate) fn compact_base_url(c: &Credential) -> String {
    let (_, base) = creds(c);
    if base.is_empty() || is_cli_chat_proxy(&base) {
        DEFAULT_API_BASE_URL.to_owned()
    } else {
        base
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

/// Go's deferred `TrackFailure` (or the scanner's `PublishFailure`) when the client goes
/// away mid-request: the canceled context fails the pending HTTP send or body read with
/// `context canceled`, status 499. Dropping a pending future runs none of the executor's
/// error paths, so this publishes that failure when `op` is dropped before it settles,
/// ahead of the server's own end-of-attempt record.
pub(crate) async fn fail_if_canceled<F: std::future::Future>(usage: &crate::exec::UsageSink, op: F) -> F::Output {
    struct Pending<'a>(Option<&'a crate::exec::UsageSink>);
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if let Some(usage) = self.0 {
                // Go's url.Error for a canceled send also names the method and URL; the
                // URL is left out, as in every transport error here.
                usage.publish_failure(499, "context canceled");
            }
        }
    }
    let mut pending = Pending(Some(usage));
    let out = op.await;
    pending.0 = None;
    out
}

/// An error Go returns before creating its usage reporter: the attempt publishes no
/// record (`UsageSink::discard`).
pub(crate) fn before_reporter<T>(usage: &crate::exec::UsageSink, result: Result<T, ExecError>) -> Result<T, ExecError> {
    if result.is_err() {
        usage.discard();
    }
    result
}

/// `recordXAIRequest` with the request's own headers. Go logs every xAI request as a POST;
/// this logs the method actually sent, so a video poll shows as a GET.
pub(crate) fn capture_request(
    req: &ExecRequest,
    credential: &Credential,
    method: &str,
    url: &str,
    headers: &GoHeaders,
    body: &[u8],
) -> wire::Capture {
    wire::Capture::request(req, credential, PROVIDER, url, method, headers.pairs(), body)
}

/// The terminal events whose usage Go's HTTP paths observe (`ParseCodexUsage` on
/// completed and incomplete).
pub(crate) const HTTP_USAGE_EVENTS: [&str; 2] = ["response.completed", "response.incomplete"];

/// A non-2xx response: `xaiStatusErr` over the whole body (captured), upstream headers
/// kept. Like Go, a failed body read is returned (and captured) instead.
async fn upstream_error(upstream: wire::Upstream, capture: &wire::Capture) -> ExecError {
    let (status, headers) = (upstream.status, upstream.headers.clone());
    let body = wire::read_all(upstream).await;
    capture.read(&body);
    match body {
        Ok(body) => {
            let mut error = response::status_error(status, &body);
            error.headers = Box::new(headers);
            error
        }
        Err(error) => error,
    }
}

/// `sdktranslator.TranslateNonStream(to, responseFormat)`: identity without a pair. An
/// empty or rejected translation is the apply_patch 502.
fn translate_non_stream(req: &ExecRequest, p: &Prepared, to: Format, data: &[u8]) -> Result<Bytes, ExecError> {
    let ctx = ResponseCtx {
        model: &req.model,
        original_request: &p.original_payload,
        translated_request: &p.body,
        tool_search: false,
    };
    let out = match crate::xlate::pair(req.response_format, to) {
        Some(pair) => (pair.non_stream)(&ctx, data).map_err(|_| apply_patch_error())?,
        None => data.to_vec(),
    };
    if out.is_empty() {
        return Err(apply_patch_error());
    }
    Ok(Bytes::from(if req.response_format == Format::OpenAIResponse {
        ensure_responses_usage_details(&out)
    } else {
        out
    }))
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

    /// The executor with a video job table that holds at most `capacity` jobs and pending creates
    /// (the default is 4096).
    pub fn with_video_capacity(mut self, capacity: usize) -> Self {
        self.jobs = crate::xai_media::VideoJobs::with_clock(std::sync::Arc::new(std::time::Instant::now), capacity);
        self
    }

    /// Sends every upstream request to `rewrite(url)` instead of `url`.
    #[cfg(test)]
    pub(crate) fn with_url_rewrite(mut self, rewrite: impl Fn(&str) -> String + Send + Sync + 'static) -> Self {
        self.rewrite = Some(Arc::new(rewrite));
        self
    }

    pub(crate) fn url(&self, url: String) -> String {
        match &self.rewrite {
            Some(rewrite) => rewrite(&url),
            None => url,
        }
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

    /// Execute / ExecuteStream / CountTokens. `downstream_websocket` marks a turn of a
    /// downstream Responses WebSocket (Go `DownstreamWebsocket(ctx)`).
    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        downstream_websocket: bool,
    ) -> Result<ExecResponse, ExecError> {
        let cfg = scoped(credential, cfg);
        let cfg = cfg.as_ref();
        if req.operation == Operation::CountTokens {
            return self.count_tokens(&req, cfg).await;
        }
        if req.alt.as_deref() == Some(COMPACT_ALT) {
            if req.stream {
                // Go answers before creating its usage reporter.
                req.usage.discard();
                return Err(status_err(400, "streaming not supported for /responses/compact"));
            }
            return self.compact(credential, &req, cfg, downstream_websocket).await;
        }
        self.chat(credential, req, cfg, downstream_websocket).await
    }

    async fn chat(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        downstream_websocket: bool,
    ) -> Result<ExecResponse, ExecError> {
        let (token, _) = creds(credential);
        let base = chat_base_url(credential);
        let mut prepared = before_reporter(
            &req.usage,
            request::prepare(&req, cfg, true, Format::Codex, &self.replay, downstream_websocket),
        )?;
        // Execute and ExecuteStream publish only usage they parsed (no EnsurePublished).
        req.usage.usage_required();
        req.usage.request_for(PROVIDER, &prepared.body);
        prepared.finalize_body(cfg, &req)?;
        let client_headers = (&req.headers, req.session.as_deref());
        let headers = request_headers(credential, (&token, true, &prepared.session_id), client_headers, true);
        let client = self.clients.for_credential(credential, cfg);
        let url = self.url(endpoint(&base, "/responses"));
        let capture = capture_request(&req, credential, "POST", &url, &headers, &prepared.body);
        req.usage.round_trip_started();
        let send = wire::send(&client, &url, headers, Bytes::from(prepared.body.clone()));
        let upstream = fail_if_canceled(&req.usage, send).await;
        capture.sent(&upstream);
        let upstream = track_first_byte(upstream?, &req.usage);
        if !(200..300).contains(&upstream.status) {
            return Err(fail_if_canceled(&req.usage, upstream_error(upstream, &capture)).await);
        }
        let headers = upstream.headers.clone();
        let body = if req.stream {
            let lines = wire::lines(upstream, MAX_LINE);
            ResponseBody::Stream(Pipeline::new(&req, prepared, self.replay.clone(), capture).run(lines))
        } else {
            let data = fail_if_canceled(&req.usage, wire::read_all(upstream)).await;
            capture.read(&data);
            let data = data?;
            ResponseBody::Buffered(buffered(&req, prepared, &self.replay, &data)?)
        };
        Ok(ExecResponse {
            status: 200,
            headers,
            body,
        })
    }

    /// `executeCompactRequest`: the compact call on the official API, replay cleared on
    /// success.
    pub(crate) async fn compact_request(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        downstream_websocket: bool,
    ) -> Result<(Prepared, Bytes, HeaderMap), ExecError> {
        let (token, _) = creds(credential);
        let base = compact_base_url(credential);
        let mut p = before_reporter(
            &req.usage,
            request::prepare(
                req,
                cfg,
                false,
                Format::OpenAIResponse,
                &self.replay,
                downstream_websocket,
            ),
        )?;
        let previous = text(&gj::get(&req.body, "previous_response_id"));
        let body = crate::xai_shape::compact_body(std::mem::take(&mut p.body), &previous);
        req.usage.request_for(PROVIDER, &body);
        p.body = p.finalize(cfg, req, body)?;
        let headers = plain_headers(credential, &token, false, &p.session_id, req);
        let client = self.clients.for_credential(credential, cfg);
        let url = self.url(endpoint(&base, "/responses/compact"));
        let capture = capture_request(req, credential, "POST", &url, &headers, &p.body);
        req.usage.round_trip_started();
        let send = wire::send(&client, &url, headers, Bytes::from(p.body.clone()));
        let upstream = fail_if_canceled(&req.usage, send).await;
        capture.sent(&upstream);
        let upstream = track_first_byte(upstream?, &req.usage);
        let status = upstream.status;
        let headers = upstream.headers.clone();
        let data = fail_if_canceled(&req.usage, wire::read_all(upstream)).await;
        capture.read(&data);
        let data = data?;
        if !(200..300).contains(&status) {
            let mut error = response::status_error(status, &data);
            error.headers = Box::new(headers);
            return Err(error);
        }
        // ObserveResponseModel(data), then Publish(ParseOpenAIUsage(data)).
        if req.usage.enabled() {
            req.usage.response_body(Format::OpenAIResponse, &data);
        }
        replay::clear(&self.replay, &p.replay_scope);
        Ok((p, data, headers))
    }

    async fn compact(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        downstream_websocket: bool,
    ) -> Result<ExecResponse, ExecError> {
        let (mut p, data, headers) = self.compact_request(credential, req, cfg, downstream_websocket).await?;
        let converted = p
            .apply_patch
            .bridge
            .transform_non_stream(&data)
            .map_err(|_| apply_patch_error())?;
        let out = translate_non_stream(req, &p, Format::OpenAIResponse, &converted)?;
        // Publish(ParseOpenAIUsage(data)): the compact body reported by compact_request.
        req.usage.publish();
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Buffered(out),
        })
    }

    /// CountTokens: no local tokenizer: refused like a destination without a token-counting endpoint.
    async fn count_tokens(&self, _req: &ExecRequest, _cfg: &Config) -> Result<ExecResponse, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }
}

// --- token counting (xai_executor_tokens.go) ----------------------------------------------

#[cfg(test)]
#[path = "xai_tests.rs"]
mod tests;
