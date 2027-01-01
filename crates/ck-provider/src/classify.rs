//! Error classification the Go conductor applies on top of an executor's error
//! (sdk/cliproxy/auth/conductor_cooldown.go, internal/clienterror/client_error.go).
//!
//! Executors report a [`FailureScope`]; Go instead classifies the upstream status and
//! the error text (`err.Error()`, which is the upstream body or `status N`). Both feed
//! retry, failover and cooldown decisions here so they cannot drift apart.

use crate::codex_response::plan_lacks_model;
use crate::exec::{ExecError, FailureScope};
use crate::gostr::GoStr;
use serde_json::{Map, Value};

/// The Claude executor's missing-thread message.
pub const THREAD_NOT_FOUND: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";

/// Go `err.Error()` of an executor status error: the body, or `status N` when empty.
pub fn error_text(e: &ExecError) -> String {
    if e.body.is_empty() {
        format!("status {}", e.status)
    } else {
        String::from_utf8_lossy(&e.body).into_owned()
    }
}

/// Go `extractErrorBody`, what request-scoped error rules match: the error's text,
/// except for the Claude executor's own missing-thread error, whose structured body
/// (`claudeThreadNotFoundError.ResponseBody`, v8.0.27 e7b2226) is Anthropic's JSON
/// while its message stays plain. That error is the local 404 with exactly the
/// executor's message; an upstream answer carries headers.
pub fn rule_text(e: &ExecError) -> String {
    let text = error_text(e);
    if e.status == 404 && explicit_request_scoped(e) && text == THREAD_NOT_FOUND {
        return format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{text}"}}}}"#);
    }
    text
}

/// A local executor error (no upstream response) that the executor marked as a
/// request fault: Go's explicit `RequestScopedError`. Upstream responses always carry
/// headers, so an upstream 404 marked `Request` by a provider is still classified here
/// by status and body like Go does.
fn explicit_request_scoped(e: &ExecError) -> bool {
    e.scope == FailureScope::Request && e.headers.is_empty()
}

/// The status used for routing, not necessarily the status sent to the client.
pub fn go_status(e: &ExecError) -> u16 {
    match e.scope {
        FailureScope::Transport => 0,
        FailureScope::CredentialQuotaExhausted => 429,
        _ => e.status,
    }
}

/// Go's `empty_stream` error: a stream that ended before its first payload. Statusless,
/// so it cools the credential like an unclassified failure and renders as 500.
pub fn empty_stream() -> ExecError {
    ExecError::local(
        0,
        FailureScope::Credential,
        "empty_stream: upstream stream closed before first payload",
    )
}

/// Whether the failure came from an upstream attempt (Go `UpstreamAttempted`): an
/// upstream response, a connection fault, or a stream that ended empty.
pub fn upstream_attempted(e: &ExecError) -> bool {
    !e.headers.is_empty() || e.scope == FailureScope::Transport || e.status == 0
}

/// Go `isUnauthorizedError` for an attempt that was not an explicit request fault: a 401. The
/// text does not count, as it can repeat what the client sent.
pub fn is_unauthorized(e: &ExecError) -> bool {
    !explicit_request_scoped(e) && go_status(e) == 401
}

/// Downstream status for a terminal error. Without an upstream status it is 500, or 504 for a time limit.
pub fn response_status(e: &ExecError) -> u16 {
    match go_status(e) {
        0 if e.status != 504 => 500,
        _ => e.status,
    }
}

const REQUEST_FAULT_CODES: [&str; 9] = [
    "cyber_policy",
    "context_length_exceeded",
    "message_too_big",
    "string_above_max_length",
    "invalid_prompt",
    "invalid_value",
    "unsupported_value",
    "invalid_request_error",
    "previous_response_not_found",
];
const REQUEST_FAULT_TYPES: [&str; 4] = [
    "invalid_request",
    "invalid_request_error",
    "bad_request_error",
    "invalid_prompt",
];

fn json_body(text: &str) -> Option<Value> {
    serde_json::from_str(text.trim()).ok()
}

fn path_str<'a>(v: &'a Value, path: &str) -> Option<&'a str> {
    path.split('.').try_fold(v, |v, k| v.get(k))?.as_str()
}

fn any_path(v: &Value, paths: &[&str], pred: impl Fn(&str) -> bool) -> bool {
    paths
        .iter()
        .filter_map(|p| path_str(v, p))
        .any(|s| pred(&s.trim().go_lower()))
}

const CODE_PATHS: [&str; 4] = ["error.code", "code", "response.error.code", "body.error.code"];
const TYPE_PATHS: [&str; 4] = ["error.type", "type", "response.error.type", "body.error.type"];

/// Whether the error code or type an upstream set itself is `name`.
fn states(body: &Value, name: &str) -> bool {
    any_path(body, &CODE_PATHS, |code| code == name) || any_path(body, &TYPE_PATHS, |kind| kind == name)
}

/// `clienterror.IsClaudeThreadNotFound` (v8.0.27, 5c959cb, e7b2226): Claude's 404 for
/// a stale `previous_message_id` continuation, as a JSON error or plain text. Only a
/// replay of the whole conversation helps, so no credential is cooled or rotated.
pub fn is_claude_thread_not_found(status: u16, text: &str) -> bool {
    let body = text.trim();
    if status != 404 || body.is_empty() {
        return false;
    }
    let names_thread = |message: &str| {
        let lower = message.go_lower();
        lower.contains("thread state") && lower.contains("previous_message_id")
    };
    match json_body(body) {
        Some(value) => {
            path_str(&value, "error.type").is_some_and(|t| t.trim().eq_ignore_ascii_case("not_found_error"))
                && names_thread(path_str(&value, "error.message").unwrap_or_default())
        }
        None => names_thread(body),
    }
}

const CREDIT_BALANCE_EMPTY: [&str; 2] = [
    "Your credit balance is too low to access the Anthropic API.",
    "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.",
];

/// Anthropic's 400 for a key whose API credit is used up: the key's payment failure,
/// not a fault of the request. Only the whole message counts: Anthropic starts other
/// messages with the name of a field the client sent.
pub(crate) fn is_credit_balance_empty(status: u16, text: &str) -> bool {
    status == 400
        && json_body(text).is_some_and(|v| {
            path_str(&v, "error.type") == Some("invalid_request_error")
                && path_str(&v, "error.message").is_some_and(|m| CREDIT_BALANCE_EMPTY.contains(&m.trim()))
        })
}

/// `clienterror.IsRequestFault`.
pub fn is_request_fault(status: u16, text: &str) -> bool {
    if status == 402 || status == 429 {
        return false;
    }
    let body = json_body(text);
    if let Some(body) = &body
        && status == 401
        && any_path(body, &TYPE_PATHS, |t| t == "authentication_error")
    {
        return false;
    }
    if is_claude_thread_not_found(status, text) {
        return true;
    }
    if is_credit_balance_empty(status, text) {
        return false;
    }
    if let Some(body) = &body {
        if any_path(body, &CODE_PATHS, |c| {
            c == "model_not_found" || c == "model_not_found_error"
        }) {
            return false;
        }
        if any_path(body, &CODE_PATHS, |c| REQUEST_FAULT_CODES.contains(&c))
            || any_path(body, &TYPE_PATHS, |t| REQUEST_FAULT_TYPES.contains(&t))
        {
            return true;
        }
    }
    let lower = text.go_lower();
    if lower.contains("item with id")
        && lower.contains("not found")
        && lower.contains("items are not persisted when `store` is set to false")
    {
        return true;
    }
    matches!(status, 400 | 409 | 413 | 422)
}

/// A refusal of the model, by its code or as the whole message. A part of a message can repeat
/// what the client sent, which must not cool a credential the other clients share.
fn refuses_model(text: &str) -> bool {
    const MESSAGES: [&str; 3] = [
        "model_not_supported",
        "the requested model is not supported",
        "the model is not supported for this account",
    ];
    let whole = |message: &str| MESSAGES.contains(&trim_sentence(message).as_str()) || plan_lacks_model(message);
    match json_body(text) {
        Some(body) => {
            states(&body, "model_not_supported")
                || any_path(&body, &["error.message", "message", "error", "detail"], whole)
        }
        None => whole(text),
    }
}

/// `isModelSupportError`.
pub fn is_model_support(status: u16, text: &str) -> bool {
    explicit_model_not_found(text, "") || (matches!(status, 400 | 404 | 422) && refuses_model(text))
}

/// `isInvalidGrantError` of an attempt: the OAuth error an upstream states, or the whole text
/// of a token refresh the attempt itself made.
pub fn is_invalid_grant(status: u16, text: &str) -> bool {
    matches!(status, 0 | 400 | 401)
        && match json_body(text) {
            Some(body) => any_path(&body, &["error"], |e| e == "invalid_grant") || states(&body, "invalid_grant"),
            None => {
                let text = text.trim();
                text == "invalid_grant" || text == format!("token refresh failed with status {status}: invalid_grant")
            }
        }
}

/// Whether a refresh failed because its refresh token is dead: `invalid_grant`, or
/// OpenAI's own codes for a spent, expired or revoked one. `text` is of the refresh, which
/// carries nothing of a client's request, so the code counts wherever it stands.
pub fn is_refused_grant(status: u16, text: &str) -> bool {
    (matches!(status, 0 | 400 | 401) && text.go_lower().contains("invalid_grant"))
        || (matches!(status, 400 | 401)
            && [
                "refresh_token_reused",
                "refresh_token_expired",
                "refresh_token_invalidated",
            ]
            .iter()
            .any(|code| text.contains(code)))
}

/// `isCloudflareChallengeError`: the challenge page, by its title or the script it loads. A page
/// escapes the text it quotes, so what a client sent cannot stand in either.
pub fn is_cloudflare(status: u16, text: &str) -> bool {
    let page = text.trim().go_lower();
    let loads_challenge = |page: &str| {
        page.split("<script")
            .skip(1)
            .filter_map(|script| script.split("</script").next())
            .any(|script| script.contains("/cdn-cgi/challenge-platform/"))
    };
    status < 500
        && (page == "challenge-platform"
            || (page.starts_with('<')
                && (page.contains("<title>just a moment")
                    || page.contains("<html>just a moment")
                    || loads_challenge(&page))))
}

/// `isRequestInvalidError`: never failed over, never cooled.
pub fn is_request_invalid(e: &ExecError) -> bool {
    if explicit_request_scoped(e) {
        return true;
    }
    let status = go_status(e);
    let text = error_text(e);
    if is_cloudflare(status, &text) || is_invalid_grant(status, &text) || is_model_support(status, &text) {
        return false;
    }
    is_request_fault(status, &text)
}

/// How dispatch treats a failed `responses/compact` attempt. The call is
/// the probe: nothing is cached, so a credential that answered "unsupported" is tried again
/// by the next compact.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompactClass {
    /// The credential's own fault: the ordinary error policy and cooldown apply.
    Credential,
    /// The upstream has no compact endpoint (404, 405, 501): skip it, cool nothing.
    Unsupported,
    /// The request is at fault: stop, no failover, cool nothing.
    ClientFault,
    /// Transport, 408, 500 and the other 5xx: fail over and count a failure.
    Transient,
}

/// Classifies a compact failure by the first matching row, in this order.
pub fn compact_class(e: &ExecError) -> CompactClass {
    let status = go_status(e);
    let text = error_text(e);
    if credential_scoped(e)
        || is_cloudflare(status, &text)
        || is_invalid_grant(status, &text)
        || is_credit_balance_empty(status, &text)
        || matches!(status, 401 | 402 | 403 | 429)
    {
        CompactClass::Credential
    } else if matches!(status, 404 | 405 | 501) {
        CompactClass::Unsupported
    } else if explicit_request_scoped(e) || is_request_fault(status, &text) || matches!(status, 400 | 409 | 413 | 422) {
        CompactClass::ClientFault
    } else {
        CompactClass::Transient
    }
}

/// A count_tokens 404, 405 or 501 that names no model and is no Cloudflare challenge: the
/// endpoint is missing, not the model.
pub fn is_count_endpoint_missing(e: &ExecError, requested_model: &str) -> bool {
    let base = ck_quota::upstream::canonical_model(requested_model);
    let (status, text) = (go_status(e), error_text(e));
    matches!(status, 404 | 405 | 501) && !is_cloudflare(status, &text) && !explicit_model_not_found(&text, base)
}

/// Executor-reported credential-wide quota (`IsCredentialScoped`).
pub fn credential_scoped(e: &ExecError) -> bool {
    e.scope == FailureScope::CredentialQuotaExhausted || (e.scope == FailureScope::Credential && e.status == 429)
}

/// A statusless model-scoped error: a built-in executor's Go `fmt.Errorf` that is no connection fault (the
/// Claude and Antigravity compaction summary extraction and seal). Built-in executors
/// report connection faults as transport. Go classifies such an error by its message, in three separate decisions
/// (sdk/cliproxy/auth/conductor_cooldown.go): the result code (`resultErrorFromError`),
/// the cooldown skip on that result (`shouldSkipCredentialCooldown`) and the retry round
/// on the error (`isRequestRetryRoundError`).
fn statusless(e: &ExecError) -> Option<(String, String)> {
    (e.status == 0 && e.scope == FailureScope::Model).then(|| {
        let text = error_text(e);
        let lower = text.trim().go_lower();
        (text, lower)
    })
}

/// Cloudflare's plain-text refusal of the caller's address or client signature. It says
/// nothing about the credential: no cooldown and no retry round, but failover goes on.
fn is_cloudflare_client_block(e: &ExecError) -> bool {
    go_status(e) == 403 && error_text(e).trim().eq_ignore_ascii_case("error code: 1010")
}

/// Go `shouldSkipCredentialCooldown`: request faults and transport or connection
/// lifecycle faults never cool a credential. For a statusless error, the code
/// `resultErrorFromError` assigns (model-not-found first, then lifecycle, then
/// transient) and the result's message fallbacks decide; a model-not-found code leaves
/// both fallbacks to the message, where the transient one ignores a message naming a
/// TLS handshake timeout.
pub fn skips_cooldown(e: &ExecError) -> bool {
    if is_request_invalid(e) || is_transport(e) || is_cloudflare_client_block(e) {
        return true;
    }
    let Some((text, lower)) = statusless(e) else {
        return false;
    };
    let (lifecycle, transient) = (lifecycle_message(&lower), transient_message(&lower));
    if explicit_model_not_found(&text, "") {
        lifecycle || (transient && !lower.contains("tls handshake timeout"))
    } else {
        lifecycle || transient
    }
}

/// Go `isConnectionLifecycleMessage` on a trimmed, lowercased message.
fn lifecycle_message(lower: &str) -> bool {
    matches!(
        lower,
        "context canceled" | "context deadline exceeded" | "eof" | "unexpected eof"
    ) || [
        "websocket: close 1000",
        "websocket: close 1001",
        "websocket: close 1006",
        "unexpected eof",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || http2_closed(lower)
}

/// Go `isTransientTransportMessage` on a trimmed, lowercased message.
fn transient_message(lower: &str) -> bool {
    const NEEDLES: [&str; 16] = [
        "tls: tls handshake",
        "tls handshake timeout",
        "wsarecv",
        "wsasend",
        "a connection attempt failed",
        "connection refused",
        "connection reset",
        "i/o timeout",
        "no such host",
        "server misbehaving",
        "network is unreachable",
        "no route to host",
        "broken pipe",
        "connection aborted",
        "use of closed network connection",
        "unexpected eof",
    ];
    NEEDLES.iter().any(|needle| lower.contains(needle)) || http2_closed(lower)
}

/// Go `isHTTP2ClosedConnectionMessage`.
fn http2_closed(lower: &str) -> bool {
    lower.contains("http2: client connection force closed via clientconn.close")
        || lower.contains("http2: client conn is closed")
}

/// Transport, timeout and connection-lifecycle faults: no cooldown, retry-round eligible.
pub fn is_transport(e: &ExecError) -> bool {
    if e.scope == FailureScope::Transport {
        return true;
    }
    let lower = error_text(e).trim().go_lower();
    // ponytail: compatibility for executors that report transport faults untyped.
    e.headers.is_empty() && lower.starts_with("upstream request failed")
}

/// `isCredentialRetryRoundStatus` or a transport fault (`isRequestRetryRoundError`).
/// A statusless error counts when its message is Go's transient transport text
/// (`isTransientTransportError`), which leaves out the lifecycle-only texts.
pub fn is_retry_round(e: &ExecError) -> bool {
    is_transport(e)
        || (matches!(go_status(e), 403 | 408 | 429 | 500 | 502 | 503 | 504) && !is_cloudflare_client_block(e))
        || statusless(e).is_some_and(|(_, lower)| transient_message(&lower))
}

/// `isExplicitModelNotFoundError` on an error text. Only the objects an upstream states its
/// error in count: anything nested deeper can be the client's own JSON, sent back.
pub fn explicit_model_not_found(text: &str, requested: &str) -> bool {
    json_body(text).is_some_and(|v| {
        let bodies = v.as_array().map_or(std::slice::from_ref(&v), Vec::as_slice);
        bodies.iter().any(|body| {
            ["", "/error", "/response/error", "/body/error"]
                .iter()
                .filter_map(|path| body.pointer(path)?.as_object())
                .any(|error| names_missing_model(error, requested))
        })
    })
}

fn names_missing_model(error: &Map<String, Value>, requested: &str) -> bool {
    let mut not_found_type = false;
    let mut exact_reference = false;
    for (key, item) in error {
        let Value::String(text) = item else { continue };
        match key.trim().go_lower().as_str() {
            "code" if model_not_found_identifier(text) => return true,
            "type" => {
                if model_not_found_identifier(text) {
                    return true;
                }
                not_found_type |= not_found_identifier(text);
            }
            "error" | "message" | "detail" | "error_description" | "title" => {
                if explicit_not_found_message(text, requested) {
                    return true;
                }
                exact_reference |= exact_model_reference(text, requested);
            }
            _ => {}
        }
    }
    not_found_type && exact_reference
}

fn normalize_identifier(s: &str) -> String {
    s.replace(['-', ' '], "_")
}

pub(crate) fn model_not_found_identifier(value: &str) -> bool {
    let mut candidate = value.trim().go_lower();
    match candidate.rfind('#') {
        Some(i) if i + 1 < candidate.len() => candidate = candidate[i + 1..].to_owned(),
        _ => {
            if let Some(q) = candidate.find('?') {
                candidate.truncate(q);
            }
            let trimmed = candidate.trim_end_matches('/');
            candidate = match trimmed.rfind(['/', ':']) {
                Some(i) => trimmed[i + 1..].to_owned(),
                None => trimmed.to_owned(),
            };
        }
    }
    matches!(
        normalize_identifier(&candidate).as_str(),
        "model_not_found" | "model_not_found_error" | "unknown_model" | "model_does_not_exist" | "model_not_exist"
    )
}

fn not_found_identifier(value: &str) -> bool {
    matches!(
        normalize_identifier(&value.trim().go_lower()).as_str(),
        "not_found" | "not_found_error"
    )
}

fn trim_sentence(s: &str) -> String {
    s.trim()
        .go_lower()
        .trim_matches(|c| " .!;\t\r\n".contains(c))
        .to_owned()
}

fn strip_prefix<'a>(lower: &'a str, prefix: &str) -> Option<&'a str> {
    if lower == prefix {
        return Some("");
    }
    let rest = lower
        .strip_prefix(&format!("{prefix} "))
        .or_else(|| lower.strip_prefix(&format!("{prefix}:")))?;
    let rest = rest.trim();
    Some(rest.strip_prefix(':').unwrap_or(rest).trim())
}

/// Whether the whole message says that the model is missing.
fn explicit_not_found_message(message: &str, requested: &str) -> bool {
    let lower = trim_sentence(message);
    if matches!(lower.replace('-', "_").as_str(), "model_not_found" | "unknown_model") {
        return true;
    }
    for prefix in ["no such model", "unknown model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            if rest.is_empty() {
                return true;
            }
            return trim_model_reference(rest, requested).is_some_and(|s| s.is_empty());
        }
    }
    for prefix in ["the requested model", "requested model", "the model", "model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            if missing_phrase(rest) {
                return true;
            }
            return trim_model_reference(rest, requested).is_some_and(missing_phrase);
        }
    }
    false
}

fn exact_model_reference(message: &str, requested: &str) -> bool {
    let lower = trim_sentence(message);
    for prefix in ["the requested model", "requested model", "the model", "model"] {
        if let Some(rest) = strip_prefix(&lower, prefix) {
            return trim_model_reference(rest, requested).is_some_and(|s| s.is_empty());
        }
    }
    false
}

fn trim_model_reference<'a>(value: &'a str, requested: &str) -> Option<&'a str> {
    let model = requested.trim().go_lower();
    if model.is_empty() {
        return None;
    }
    for candidate in [
        model.clone(),
        format!("'{model}'"),
        format!("\"{model}\""),
        format!("`{model}`"),
    ] {
        if value == candidate {
            return Some("");
        }
        if let Some(rest) = value.strip_prefix(&candidate)
            && (rest.is_empty() || rest.starts_with([' ', ':', ',']))
        {
            return Some(rest.trim_start_matches([' ', ':', ',']));
        }
    }
    None
}

fn missing_phrase(value: &str) -> bool {
    matches!(
        value.trim_matches(|c| " .!;\t\r\n".contains(c)),
        "not found"
            | "was not found"
            | "could not be found"
            | "does not exist"
            | "doesn't exist"
            | "not exist"
            | "is unknown"
            | "does not exist or you do not have access to it"
    )
}

#[cfg(test)]
mod tests;
