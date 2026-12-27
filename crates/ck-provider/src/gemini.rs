//! Gemini API keys and native Interactions keys (internal/runtime/executor/gemini_executor.go),
//! with the steps the Antigravity executor shares with them.
//!
//! `gemini` credentials call `generateContent`, `streamGenerateContent` and
//! `countTokens` under `{base}/v1beta/models/{model}`; `gemini-interactions` credentials
//! call `{base}/v1beta/interactions`. Both authenticate with `x-goog-api-key` and add the
//! credential's custom headers (`crate::headers`).
//!
//! Antigravity's stream items are the bytes the client's Go route handler writes: Gemini
//! clients get `data: <chunk>\n\n`, or the bare chunk when the request named an `alt`.

use std::collections::VecDeque;

use crate::credential::Credential;
use crate::exec::{CaptureEvent, CaptureSink, ExecError, ExecRequest, ExecStream, FailureScope, UpstreamRequest};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{self, RequestThinking};
use crate::xlate::{ResponseCtx, StreamTranslator};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;

use crate::gemini_stream as sse;
use crate::proxy::{self, GoClients, GoHeaders, Hooks, Proxy, Upstream};
pub(crate) use crate::types::status_err;

mod execute;
mod output;
pub(crate) use output::{Emit, Output};
mod lines;
use lines::is_terminal_chunk;
pub(crate) use lines::{antigravity_payloads, gemini_lines, join_payload};

/// Providers this executor serves (`NewGeminiExecutor`, `NewGeminiInteractionsExecutor`).
pub const PROVIDERS: [&str; 2] = ["gemini", "gemini-interactions"];

pub fn handles(provider: &str) -> bool {
    PROVIDERS.contains(&provider)
}

pub(crate) const DEFAULT_BASE_URL: &str = "https://generativelanguage.googleapis.com";
pub(crate) const API_VERSION: &str = "v1beta";
/// `streamScannerBuffer`.
pub(crate) const MAX_LINE: usize = 52_428_800;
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
        body,
    )
    .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))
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
/// attempt.
pub(crate) fn resolved(req: &ExecRequest) -> Option<Resolved> {
    req.resolved_model.as_ref().map(|r| Resolved {
        caps: crate::thinking::ModelCaps::from(&r.info),
    })
}

/// Capabilities bound to an attempt, as thinking reads them.
pub(crate) struct Resolved {
    pub caps: crate::thinking::ModelCaps,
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
/// [`crate::endpoint_url::transport_refusal`]) is logged and then fails, and nothing is sent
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
    crate::endpoint_url::new_request(url)?;
    capture_request(capture, credential, provider, url, headers.pairs(), &body);
    let sent = if let Some(error) = crate::endpoint_url::transport_refusal(url) {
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

/// `TranslateNonStream`: the registered transform; then Go's empty-output check and Responses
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
    };
    let pair = crate::xlate::pair(response, upstream).ok_or_else(bad_gateway)?;
    let mut out = (pair.non_stream)(&ctx, data).map_err(|_| bad_gateway())?;
    if out.is_empty() {
        return Err(bad_gateway());
    }
    if response == Format::OpenAIResponse {
        out = crate::openai_compat_payload::ensure_responses_usage_details(&out);
    }
    Ok(Bytes::from(out))
}

#[cfg(test)]
#[path = "gemini_tests.rs"]
pub(crate) mod tests;
