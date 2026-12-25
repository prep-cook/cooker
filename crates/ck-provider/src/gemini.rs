//! Gemini API keys and native Interactions keys (internal/runtime/executor/gemini_executor.go).
//!
//! `gemini` credentials call `generateContent`, `streamGenerateContent` and
//! `countTokens` under `{base}/v1beta/models/{model}`. `gemini-interactions` credentials
//! send Interactions, OpenAI, Responses, Claude and Gemini clients to
//! `{base}/v1beta/interactions`; any other client format takes the generateContent path.
//! Both authenticate with `x-goog-api-key` and add the credential's custom headers
//! (`crate::headers`); config payload rules apply through `crate::payload`.
//!
//! Stream items are the bytes the client's Go route handler writes: Gemini clients get
//! `data: <chunk>\n\n`, or the bare chunk when the request named an `alt`; Interactions
//! clients of the native API get the upstream SSE frame itself.

use std::collections::VecDeque;

use crate::credential::Credential;
use crate::exec::{
    CaptureEvent, CaptureSink, ExecError, ExecRequest, ExecResponse, ExecStream, FailureScope, Operation, ResponseBody,
    UpstreamRequest, UsageSink,
};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{self, RequestThinking, parse_suffix};
use crate::xlate::{RequestCtx, ResponseCtx, StreamTranslator};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;

use crate::gemini_payload as payload;
use crate::gemini_stream::{self as sse, ClaudeInputTokens};
use crate::payload_barrier::Barrier;
use crate::proxy::{self, GoClients, GoHeaders, Hooks, Proxy, Upstream};
pub(crate) use crate::types::status_err;

mod execute;
mod output;
pub(crate) use output::{DropRule, Emit, Output};
mod lines;
use lines::*;
pub(crate) use lines::{
    LINE_END, LineState, antigravity_payloads, drive, gemini_lines, interactions_body, interactions_exchange,
    interactions_revision, join_payload, line_event,
};

/// Providers this executor serves (`NewGeminiExecutor`, `NewGeminiInteractionsExecutor`).
pub const PROVIDERS: [&str; 2] = ["gemini", "gemini-interactions"];

pub fn handles(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

pub(crate) const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub(crate) const API_VERSION: &str = "v1beta";
/// `streamScannerBuffer`.
pub(crate) const MAX_LINE: usize = 52_428_800;
/// `geminiInteractionsAPIRevision`.
const INTERACTIONS_REVISION: &str = "2026-05-20";
pub(crate) const COMPACT_ALT: &str = "responses/compact";
/// helps.ApplyPatchUpstreamErrorMessage: Go's answer to an empty or failed translation.
const EMPTY_TRANSLATION: &str = "Invalid apply_patch tool arguments received from upstream.";

pub struct GeminiExecutor {
    clients: GoClients,
}

impl Default for GeminiExecutor {
    fn default() -> Self {
        Self {
            clients: GoClients::new(Hooks::default()),
        }
    }
}

pub(crate) fn bad_gateway() -> ExecError {
    status_err(502, EMPTY_TRANSLATION)
}

/// `geminiAPIKey`: the attribute as stored.
pub(crate) fn api_key(credential: &Credential) -> &str {
    credential
        .attributes
        .get("api_key")
        .map(String::as_str)
        .unwrap_or_default()
}

/// `resolveGeminiBaseURL`.
pub(crate) fn base_url(credential: &Credential) -> String {
    let custom = credential
        .attributes
        .get("base_url")
        .map(|v| v.trim())
        .unwrap_or_default();
    let base = custom.trim_end_matches('/');
    if base.is_empty() {
        DEFAULT_BASE_URL.to_owned()
    } else {
        base.to_owned()
    }
}

/// `shouldExecuteNativeInteractions`.
fn native_interactions(credential: &Credential, source: Format) -> bool {
    credential.provider.trim().eq_ignore_ascii_case("gemini-interactions")
        && matches!(
            source,
            Format::Interactions | Format::OpenAI | Format::OpenAIResponse | Format::Claude | Format::Gemini
        )
}

/// Go `opts.Alt`: absent and empty are the same.
pub(crate) fn alt(req: &ExecRequest) -> Option<&str> {
    req.alt.as_deref().filter(|a| !a.is_empty())
}

/// `helps.ApplyPatchOriginalRequest`.
pub(crate) fn original_request(req: &ExecRequest) -> &Bytes {
    if req.original_body.is_empty() {
        &req.body
    } else {
        &req.original_body
    }
}

/// `TranslateRequestWithAPIKeyModelCompatibility` (`TranslateRequestWithCodexMultiAgentV2`
/// when `compat` is false) for one payload: the shared Codex-client rewrites, then the
/// registered pair or, for an is-compat model, its `...WithCompat` translator.
pub(crate) fn translate(
    req: &ExecRequest,
    cfg: &Config,
    target: Format,
    model: &str,
    body: &[u8],
    stream: bool,
    compat: bool,
) -> Result<Vec<u8>, ExecError> {
    let ctx = RequestCtx {
        model,
        stream,
        tool_search: false,
    };
    let client = crate::codex_client::Client::new(&req.headers, cfg, "", compat);
    deep_stack(body, || {
        crate::codex_client::translate_request(req.source_format, target, &ctx, body, &client)
    })
    .map_err(|e| ExecError::local(400, FailureScope::Request, e.to_string()))
}

/// Runs a translator on a thread with Go's maximum goroutine stack when the body nests
/// deeply, as `crate::xlate::translate_request` does for registered pairs: the ported
/// schema walkers recurse per nesting level like Go's, whose stacks grow.
// ponytail: duplicate of ck_translate's private guard until its exported `...WithCompat`
// entry points guard themselves (owner: translators).
pub(crate) fn deep_stack<T: Send>(body: &[u8], f: impl FnOnce() -> T + Send) -> T {
    const DEEP: usize = 256;
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for &b in body {
        if in_string {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                max = max.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    if max <= DEEP {
        return f();
    }
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(1 << 30)
            .spawn_scoped(scope, f)
            .map(|handle| handle.join())
    })
    .ok()
    .and_then(Result::ok)
    .expect("deep JSON translation thread")
}

/// `TranslateRequestPairWithAPIKeyModelCompatibility`: the payload-config baseline from
/// the original request, and the working body from the current one (translated once
/// when both are the same bytes).
fn translate_pair(
    req: &ExecRequest,
    cfg: &Config,
    target: Format,
    model: &str,
    compat: bool,
) -> Result<(Vec<u8>, Vec<u8>), ExecError> {
    // Go translates the original first; equal payloads once.
    let source = original_request(req);
    let original = translate(req, cfg, target, model, source, req.stream, compat);
    if *source == req.body {
        let original = original?;
        return Ok((original.clone(), original));
    }
    // Only the working payload is sent upstream, so only its refusal counts.
    let working = translate(req, cfg, target, model, &req.body, req.stream, compat)?;
    Ok((crate::translate::baseline_or_working(original, &working), working))
}

/// `helps.ApplyRequestThinking`.
pub(crate) fn apply_thinking(
    req: &ExecRequest,
    body: Vec<u8>,
    from: Format,
    to: Format,
    provider: &str,
    resolved: Option<&Resolved>,
) -> Result<Vec<u8>, ExecError> {
    thinking::apply_request_thinking(
        &RequestThinking {
            payload: Some(&req.body[..]),
            original: Some(&req.original_body[..]),
            model: &req.model,
            from: from.as_str(),
            to: to.as_str(),
            provider,
            resolved: resolved.map(|r| Some(&r.caps)),
            has_request_transformer: crate::xlate::pair(from, to).is_some(),
            updates_changed: false,
        },
        body.to_vec(),
    )
    .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))
}

/// The token-count baseline for `default` rules: the client's original request
/// translated without stream, else the translated body before thinking. Go counts with
/// a failed translation's partial body; this refuses with its error instead.
pub(crate) fn count_original(
    req: &ExecRequest,
    cfg: &Config,
    target: Format,
    model: &str,
    compat: bool,
    translated: &[u8],
) -> Result<Vec<u8>, ExecError> {
    if req.original_body.is_empty() {
        return Ok(translated.to_vec());
    }
    translate(req, cfg, target, model, &req.original_body, false, compat)
}

/// Content-Type, the API key and the credential's custom headers (`applyGeminiHeaders`).
fn request_headers(credential: &Credential, req: &ExecRequest) -> GoHeaders {
    let mut headers = GoHeaders::new();
    headers.set("Content-Type", "application/json");
    let key = api_key(credential);
    if !key.is_empty() {
        headers.set("x-goog-api-key", key);
    }
    set_custom_headers(&mut headers, credential, req);
    headers.set("User-Agent", "cooker");
    headers
}

/// `applyGeminiHeaders` (util.ApplyCustomHeadersFromAttrs). `$CPA-SESSION-ID` is the
/// attempt's canonical session: Go's conductor binds it to the context
/// (ensureCanonicalSessionMetadata + syncMetadataSessionToContext) before the executor
/// runs, and EnsureSessionContext keeps it. Dispatch puts the same bound identity,
/// derived and message-hash fallbacks included, in `req.session`.
pub(crate) fn set_custom_headers(headers: &mut GoHeaders, credential: &Credential, req: &ExecRequest) {
    let session = crate::session::cpa_session_id(req.session.as_deref());
    for (name, value) in crate::headers::custom_headers(&credential.attributes, &req.headers, session.as_deref()) {
        headers.set(&name, value);
    }
}

/// Go `cliproxyauth.ResolvedModelInfo(req)`: the capabilities dispatch bound to this
/// attempt, and `helps.APIKeyModelIsCompat`.
pub(crate) fn resolved(req: &ExecRequest) -> Option<Resolved> {
    req.resolved_model.as_ref().map(|r| Resolved {
        caps: crate::thinking::ModelCaps::from(&r.info),
        is_compat: r.is_compat(),
    })
}

/// Capabilities bound to an attempt, as thinking and translation read them.
pub(crate) struct Resolved {
    pub caps: crate::thinking::ModelCaps,
    pub is_compat: bool,
}

/// Go `helps.RecordAPIRequest` for one physical attempt: `headers` are the request's
/// header map in Go spelling (the observer sorts and masks them). The log may keep the
/// body for the whole exchange, so it gets a handle to the body being sent.
pub(crate) fn capture_request(
    capture: &CaptureSink,
    credential: &Credential,
    provider: &str,
    url: &str,
    headers: &[(String, String)],
    body: &Bytes,
) {
    if !capture.enabled() {
        return;
    }
    let (auth_type, auth_value) = crate::registry::dynamic::account_info(credential);
    capture.record_request(
        UpstreamRequest {
            url,
            method: "POST",
            headers,
            body,
            provider,
            auth_id: &credential.id,
            auth_label: &credential.label,
            auth_type,
            auth_value: &auth_value,
        },
        body,
    );
}

/// Go `helps.RecordAPIResponseMetadata` for an upstream answer, with the headers as
/// Go's `http.Response` holds them.
pub(crate) use crate::kimi_http::capture_metadata;

/// `http.NewRequest`, `RecordAPIRequest`, `Client.Do`, then `RecordAPIResponseMetadata`,
/// or `RecordAPIResponseError` when the request fails. A URL Go cannot parse fails
/// before it is logged; one its transport refuses (an unsupported scheme or no host,
/// [`crate::xai_url::transport_refusal`]) is logged and then fails, and nothing is sent
/// either way. `lines`: the caller scans the body line by line, so a body cut short
/// fails with Go's `unexpected EOF` ([`proxy::send_scanned`]).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn send_captured(
    capture: &CaptureSink,
    credential: &Credential,
    provider: &str,
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
    body: Bytes,
    lines: bool,
) -> Result<Upstream, ExecError> {
    crate::xai_url::new_request(url)?;
    capture_request(capture, credential, provider, url, headers.pairs(), &body);
    let sent = if let Some(error) = crate::xai_url::transport_refusal(url) {
        Err(error)
    } else if lines {
        proxy::send_scanned(client, url, headers, body, None).await
    } else {
        proxy::send(client, url, headers, body, None).await
    };
    match sent {
        Ok(upstream) => {
            capture_metadata(capture, upstream.status, &upstream.headers);
            Ok(upstream)
        }
        Err(error) => {
            capture.record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
            Err(error)
        }
    }
}

/// `io.ReadAll` of a response body, then `AppendAPIResponseChunk` of it, or
/// `RecordAPIResponseError` when the read fails.
pub(crate) async fn read_captured(capture: &CaptureSink, upstream: Upstream, limit: usize) -> Result<Bytes, ExecError> {
    match proxy::read_all(upstream.body, limit, false).await {
        Ok(data) => {
            capture.record(CaptureEvent::ResponseChunk(&data));
            Ok(data)
        }
        Err(error) => {
            capture.record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
            Err(error)
        }
    }
}

/// Go's scanner loops: `AppendAPIResponseChunk` of every line read and
/// `RecordAPIResponseError` of the scanner's error.
pub(crate) fn captured_lines(lines: ExecStream, capture: CaptureSink) -> ExecStream {
    if !capture.enabled() {
        return lines;
    }
    lines
        .inspect(move |item| match item {
            Ok(line) => crate::proxy::capture_line(&capture, line),
            Err(error) => capture.record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body))),
        })
        .boxed()
}

/// A non-2xx answer: its body (`AppendAPIResponseChunk`, read errors ignored as Go's
/// `b, _ := io.ReadAll` does) becomes the status error.
pub(crate) async fn error_from(capture: &CaptureSink, upstream: Upstream) -> ExecError {
    let status = upstream.status;
    let body = proxy::read_all(upstream.body, proxy::MAX_ERROR_BODY, true)
        .await
        .unwrap_or_default();
    capture.record(CaptureEvent::ResponseChunk(&body));
    status_err(status, body).from_upstream()
}

/// `io.ReadAll` of the whole response, then Go's status check (countTokens and
/// Interactions read before checking).
async fn read_then_check(capture: &CaptureSink, upstream: Upstream) -> Result<(http::HeaderMap, Bytes), ExecError> {
    let status = upstream.status;
    let headers = upstream.headers.clone();
    let ok = (200..300).contains(&status);
    let limit = if ok { usize::MAX } else { proxy::MAX_ERROR_BODY };
    let data = read_captured(capture, upstream, limit).await?;
    if !ok {
        return Err(status_err(status, data).from_upstream());
    }
    Ok((headers, data))
}

/// The executor identity Go logs for a Gemini-family key (`GeminiExecutor.Identifier`).
fn identifier(credential: &Credential) -> &'static str {
    if credential.provider == "gemini-interactions" {
        "gemini-interactions"
    } else {
        "gemini"
    }
}

/// `TranslateNonStream`: the registered transform, or the body itself when Go registers
/// none (a Codex client of a Gemini upstream); then Go's empty-output check and Responses
/// usage details.
pub(crate) fn translate_non_stream(
    req: &ExecRequest,
    upstream: Format,
    translated: &[u8],
    data: &[u8],
) -> Result<Bytes, ExecError> {
    let response = req.response_format;
    let ctx = ResponseCtx {
        model: &req.model,
        original_request: original_request(req),
        translated_request: translated,
        tool_search: false,
    };
    let mut out = match crate::xlate::pair(response, upstream) {
        Some(pair) => (pair.non_stream)(&ctx, data).map_err(|_| bad_gateway())?,
        None => data.to_vec(),
    };
    if out.is_empty() {
        return Err(bad_gateway());
    }
    if response == Format::OpenAIResponse {
        out = crate::openai_compat_payload::ensure_responses_usage_details(&out);
    }
    Ok(Bytes::from(out))
}

/// helps.TranslatedClaudeErrorPayload (Go 7f2f17d7): a Claude answer translated into an
/// `error` object fails the attempt with 502 and that object, keeping the body's usage.
pub(crate) fn claude_error(req: &ExecRequest, out: &[u8]) -> Result<(), ExecError> {
    if req.response_format != Format::Claude || *gj::get(out, "type").bytes() != *b"error" {
        return Ok(());
    }
    req.usage.publish_failure_with_usage(502, &String::from_utf8_lossy(out));
    Err(status_err(502, Bytes::copy_from_slice(out)).from_upstream())
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
pub(crate) mod tests;
