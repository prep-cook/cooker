//! AI Studio over the `/v1/ws` relay (internal/runtime/executor/aistudio_executor.go).
//!
//! A browser running the AI Studio bridge connects to `/v1/ws`; while it stays
//! connected the server holds a runtime-only `aistudio` credential named after the
//! session. Generation requests retain Gemini safety defaults, output limits and
//! schema dialects, with upper-case thinking levels, and travel as relay messages.

use ck_config::gostr::GoStr;
use std::sync::Arc;

use crate::credential::Credential;
use crate::exec::{CaptureEvent, CaptureSink, ExecError, FailureScope};
use crate::json as gj;
use bytes::Bytes;

use crate::gemini as g;
use crate::wsrelay::{self, HttpRequest, Relay};

pub const PROVIDER: &str = "aistudio";

/// Requests through the relay its sessions are attached to.
#[derive(Default)]
pub struct AiStudioExecutor {
    pub relay: Arc<Relay>,
}

/// A Go error without a status code: the handler answers it with 500.
pub(crate) fn plain_error(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Credential, message)
}

/// Go's `statusErr{code: status}`; a status outside HTTP's range is answered as 500. The body
/// is cut at the limit of the other upstreams' error bodies.
pub(crate) fn status_error(
    status: i64,
    headers: &std::collections::BTreeMap<String, Vec<String>>,
    mut body: Vec<u8>,
) -> ExecError {
    body.truncate(crate::proxy::MAX_ERROR_BODY);
    let status = u16::try_from(status).ok().filter(|s| *s >= 100).unwrap_or(500);
    let mut error = g::status_err(status, body).from_upstream();
    if status == 429 {
        error.retry_after =
            crate::antigravity_auth::parse_retry_delay(&header_map(headers), &error.body, std::time::Duration::MAX);
    }
    error
}

pub(crate) fn header_map(headers: &std::collections::BTreeMap<String, Vec<String>>) -> http::HeaderMap {
    let mut out = http::HeaderMap::new();
    for (name, values) in headers {
        let Ok(name) = http::HeaderName::from_bytes(name.as_bytes()) else {
            continue;
        };
        for value in values {
            if let Ok(value) = http::HeaderValue::from_bytes(value.as_bytes()) {
                out.append(name.clone(), value);
            }
        }
    }
    out
}

/// `normalizeAIStudioThinkingLevel`: AI Studio accepts only upper-case levels.
pub(crate) fn normalize_thinking_level(body: Vec<u8>) -> Vec<u8> {
    const PATH: &str = "generationConfig.thinkingConfig.thinkingLevel";
    let level = gj::get(&body, PATH);
    if level.kind != gj::Kind::String {
        return body;
    }
    let current = level.str().into_owned();
    let upper = current.go_upper();
    if !matches!(upper.as_str(), "MINIMAL" | "LOW" | "MEDIUM" | "HIGH") || upper == current {
        return body;
    }
    gj::try_set_str(&body, PATH, &upper).unwrap_or(body)
}

/// `buildEndpoint`.
pub(crate) fn endpoint(model: &str, action: &str, alt: &str) -> String {
    let base = format!("{}/{}/models/{model}:{action}", g::DEFAULT_BASE_URL, g::API_VERSION);
    if action == "streamGenerateContent" {
        return if alt.is_empty() {
            format!("{base}?alt=sse")
        } else {
            format!("{base}?$alt={}", crate::gostr::query_escape(alt))
        };
    }
    if !alt.is_empty() && action != "countTokens" {
        return format!("{base}?$alt={}", crate::gostr::query_escape(alt));
    }
    base
}

/// The relayed request: JSON content type and, except for countTokens, the
/// credential's custom headers (`Header.Set`, so a Host entry is relayed as a header).
pub(crate) fn http_request(url: String, body: Bytes, custom: Vec<(String, String)>) -> HttpRequest {
    let mut headers = vec![("Content-Type".to_owned(), vec!["application/json".to_owned()])];
    for (name, value) in custom {
        let name = crate::proxy::canonical_header(&name);
        headers.retain(|(n, _)| *n != name);
        headers.push((name, vec![value]));
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0));
    HttpRequest {
        method: "POST".into(),
        url,
        headers,
        body,
    }
}

/// A relayed header map as Go's `http.Header` pairs.
fn header_pairs<'a>(headers: impl IntoIterator<Item = (&'a String, &'a Vec<String>)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .flat_map(|(name, values)| values.iter().map(move |v| (name.clone(), v.clone())))
        .collect()
}

/// `RecordAPIRequest` for the relayed request.
pub(crate) fn capture_request(capture: &CaptureSink, credential: &Credential, relayed: &HttpRequest) {
    if capture.enabled() {
        let headers = header_pairs(relayed.headers.iter().map(|(n, v)| (n, v)));
        g::capture_request(capture, credential, PROVIDER, &relayed.url, &headers, &relayed.body);
    }
}

/// `RecordAPIResponseMetadata` for a relayed status and headers.
pub(crate) fn capture_metadata(
    capture: &CaptureSink,
    status: i64,
    headers: &std::collections::BTreeMap<String, Vec<String>>,
) {
    if capture.enabled() {
        let pairs = header_pairs(headers);
        capture.record(CaptureEvent::ResponseMetadata(
            u16::try_from(status).unwrap_or(0),
            &pairs,
        ));
    }
}

/// `NonStream` with Go's capture: the error, or the metadata and a non-empty body. The answer
/// has the limit of a private exchange, if any, below that of every Gemini body. `received`
/// keeps what a failed answer had streamed.
pub(crate) async fn non_stream_captured(
    relay: &Relay,
    capture: &CaptureSink,
    credential: &Credential,
    relayed: &HttpRequest,
    reply_limit: Option<usize>,
    received: &mut Vec<u8>,
) -> Result<wsrelay::HttpResponse, ExecError> {
    capture_request(capture, credential, relayed);
    let limit = reply_limit.map_or(g::MAX_LINE, |limit| limit.min(g::MAX_LINE));
    let answer = relay.non_stream_into(&credential.id, relayed, limit, received).await;
    let resp = answer.map_err(|error| {
        capture.record(CaptureEvent::ResponseError(&error));
        match reply_limit {
            _ if error != wsrelay::TOO_LARGE => plain_error(error),
            Some(_) => crate::pipeline::reply_too_large(),
            // As the ingress fails a document past its limit.
            None => ExecError::local(502, FailureScope::Credential, error),
        }
    })?;
    capture_metadata(capture, resp.status, &resp.headers);
    if !resp.body.is_empty() {
        capture.record(CaptureEvent::ResponseChunk(&resp.body));
    }
    Ok(resp)
}

/// The provider key AI Studio sessions register under.
pub fn handles(provider: &str) -> bool {
    provider == PROVIDER
}
