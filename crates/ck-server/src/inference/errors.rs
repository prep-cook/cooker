//! Protocol-specific errors before HTTP commitment and within legacy SSE writers.

use axum::http::header;
use axum::response::Response;
use serde_json::Value;

use ck_provider::exec::FailureScope;

use crate::http::gojson::{self, Obj};
use crate::inference::dispatch::Failure;

/// Go `WriteErrorResponse`'s text: the error text trimmed, else the status text.
fn text_for(status: u16, text: &str) -> String {
    let v = gojson::trim(text);
    if v.is_empty() {
        gojson::status_text(status).to_owned()
    } else {
        v.to_owned()
    }
}

/// OpenAI errors always have an object envelope with `message`, `type` and nullable
/// `param` and `code`. Members an upstream or the scheduler adds (a numeric `code`,
/// `model`, `provider`, `reset_seconds`, ...) are kept.
pub fn openai_body(status: u16, text: &str) -> String {
    Obj::new().raw("error", &openai_error(status, text)).finish()
}

/// The `error` object of [`openai_body`], for a frame that wraps it.
pub(crate) fn openai_error(status: u16, text: &str) -> String {
    let status = if status == 0 { 500 } else { status };
    let text = if gojson::trim(text).is_empty() {
        gojson::status_text(status)
    } else {
        text
    };
    let kind = ck_translate::chat::egress::error_type(status);
    let mut detail = match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(mut root)) => match root.remove("error") {
            Some(Value::Object(error)) if error.get("message").is_some_and(Value::is_string) => error,
            _ => serde_json::Map::new(),
        },
        _ => serde_json::Map::new(),
    };
    if detail.is_empty() {
        detail.insert("message".into(), text.into());
    }
    if !detail.get("type").is_some_and(Value::is_string) {
        detail.insert("type".into(), kind.into());
    }
    for name in ["param", "code"] {
        detail.entry(name).or_insert(Value::Null);
    }
    // The four official members first, as OpenAI orders them; the rest follow sorted.
    let mut out = Obj::new();
    for name in ["message", "type", "param", "code"] {
        let value = detail.remove(name).unwrap_or(Value::Null);
        out = out.raw(name, &gojson::sorted(&value));
    }
    for (name, value) in &detail {
        out = out.raw(name, &gojson::sorted(value));
    }
    out.finish()
}

/// Go `claudeErrorTypeFromStatus`.
fn claude_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        409 => "conflict_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        // v8.0.27 (42d484f) adds 408.
        408 | 504 => "timeout_error",
        529 => "overloaded_error",
        500.. => "api_error",
        _ => "invalid_request_error",
    }
}

/// Anthropic SSE errors have no HTTP request identity.
pub fn claude_body(status: u16, text: &str) -> String {
    claude_envelope(status, text, false, false)
}

fn claude_envelope(status: u16, text: &str, normalize_type: bool, redact_message: bool) -> String {
    let mut message = text_for(status, text);
    let thread_not_found = ck_provider::classify::is_claude_thread_not_found(status, &message);
    let mut kind = claude_type(status).to_owned();
    let mut code = None;
    if let Ok(Value::Object(payload)) = serde_json::from_str::<Value>(&message) {
        let field = |obj: &serde_json::Map<String, Value>, key: &str| {
            obj.get(key)
                .and_then(Value::as_str)
                .map(gojson::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        if let Some(Value::Object(err)) = payload.get("error") {
            code = err
                .get("details")
                .and_then(|v| v.get("error_code"))
                .and_then(Value::as_str)
                .and_then(safe_claude_code);
            kind = field(err, "type").unwrap_or(kind);
            if let Some(m) = field(err, "message").or_else(|| field(err, "code")) {
                message = m;
            }
        } else {
            kind = field(&payload, "type").filter(|t| t != "error").unwrap_or(kind);
            if let Some(m) = field(&payload, "message") {
                message = m;
            }
        }
    }
    if redact_message {
        let reason = gojson::status_text(status);
        message = if reason.is_empty() {
            "The request failed."
        } else {
            reason
        }
        .to_owned();
    }
    if normalize_type
        && !matches!(
            kind.as_str(),
            "invalid_request_error"
                | "authentication_error"
                | "billing_error"
                | "permission_error"
                | "not_found_error"
                | "conflict_error"
                | "request_too_large"
                | "rate_limit_error"
                | "api_error"
                | "timeout_error"
                | "overloaded_error"
        )
    {
        kind = claude_type(status).to_owned();
    }
    let mut detail = Obj::new().str("type", &kind).str("message", &message);
    if let Some(code) = code.or(thread_not_found.then_some("thread_not_found")) {
        detail = detail.raw("details", &Obj::new().str("error_code", code).finish());
    }
    Obj::new().str("type", "error").raw("error", &detail.finish()).finish()
}

fn safe_claude_code(code: &str) -> Option<&'static str> {
    match code {
        "claude_code_version_too_old" => Some("claude_code_version_too_old"),
        "compaction_unavailable" => Some("compaction_unavailable"),
        "compaction_block_misplaced" => Some("compaction_block_misplaced"),
        "compaction_signature_invalid" => Some("compaction_signature_invalid"),
        "compaction_content_mismatch" => Some("compaction_content_mismatch"),
        "compaction_nothing_to_summarize" => Some("compaction_nothing_to_summarize"),
        "thread_not_found" => Some("thread_not_found"),
        _ => None,
    }
}

/// Use the published request fault if present; other failures keep their original envelope.
fn client_text(failure: &Failure, gemini: bool) -> String {
    if let Failure::Exec(error) = failure
        && let Some(detail) = error.reported_error.as_ref().and_then(|error| error.client.as_ref())
    {
        let message = detail.message.as_deref().unwrap_or("Response failed");
        if gemini {
            let rpc = detail
                .rpc_status
                .as_deref()
                .unwrap_or_else(|| ck_translate::gemini::egress::gemini_status(detail.status));
            return serde_json::json!({"error": {"code": failure.status(), "message": message, "status": rpc}})
                .to_string();
        }
        let kind = detail
            .kind
            .as_deref()
            .unwrap_or_else(|| ck_translate::chat::egress::error_type(detail.status));
        return serde_json::json!({"error": {
            "code": detail.code, "type": kind, "param": detail.param, "message": message,
        }})
        .to_string();
    }
    failure.text()
}

/// Builds the client's envelope even when an executor requested a direct response.
fn write(failure: &Failure, gemini: bool, render: impl FnOnce(u16, &str) -> Response) -> Response {
    let status = failure.status();
    let mut response = render(status, &client_text(failure, gemini));
    if let Some(error) = failure.direct() {
        let headers = crate::http::respond::filter_upstream_headers(&error.headers);
        for name in headers.keys() {
            if name == header::CONTENT_TYPE || name == "request-id" {
                continue;
            }
            for value in headers.get_all(name) {
                response.headers_mut().append(name.clone(), value.clone());
            }
        }
    }
    if let Some(seconds) = failure.retry_after() {
        response.headers_mut().insert(header::RETRY_AFTER, seconds.into());
    }
    response
}

/// An OpenAI route with no codec refuses every request with 501.
pub fn not_implemented(message: &str) -> Response {
    crate::http::errors::openai(
        501,
        message,
        "invalid_request_error",
        None,
        Some("unsupported_endpoint"),
    )
}

pub fn openai(failure: &Failure) -> Response {
    write(failure, false, |status, text| {
        crate::http::respond::json(status, "application/json", openai_body(status, text))
    })
}

pub fn claude(failure: &Failure) -> Response {
    // Only text this process wrote about its own executors, credentials or scheduling is
    // hidden. Upstream messages and local request-scoped 4xx errors, which name what the
    // client sent, pass through.
    let redact_message = match failure {
        Failure::Exec(error) => {
            error.reported_error.as_ref().and_then(|r| r.client.as_ref()).is_none()
                && !error.upstream
                && !(error.scope == FailureScope::Request && error.status < 500)
        }
        Failure::UnknownModel(_)
        | Failure::ModelNotFound(_)
        | Failure::ImageOnly(_)
        | Failure::SpeechOnly(_)
        | Failure::TranscriptionOnly(_)
        | Failure::Cooldown { .. } => false,
        Failure::Unavailable { .. } => true,
    };
    write(failure, false, |status, text| {
        crate::http::errors::anthropic_body(status, claude_envelope(status, text, true, redact_message))
    })
}

pub fn gemini(failure: &Failure) -> Response {
    write(failure, true, crate::http::errors::gemini)
}

/// Why a request was refused before dispatch. Each API's own builder
/// writes it: [`Refusal::openai`], `http::errors::anthropic` or `http::errors::gemini`.
#[derive(Clone, Copy)]
pub(crate) struct Refusal {
    pub(crate) status: u16,
    pub(crate) message: &'static str,
    /// Its name in the log, and its OpenAI `code`.
    pub(crate) code: &'static str,
    kind: &'static str,
}

/// No request ID or shared storage is free.
pub(crate) const BUSY: Refusal = Refusal {
    status: 503,
    message: "Too many requests are in flight; retry later.",
    code: "server_busy",
    kind: "server_error",
};

pub(crate) const TOO_LARGE: Refusal = Refusal {
    status: 413,
    message: "The request is too large for this server. Shorten or compact the conversation.",
    code: "request_too_large",
    kind: "invalid_request_error",
};

impl Refusal {
    /// Only before dispatch: a running stream can also exhaust storage while receiving an answer.
    pub(crate) fn storage(error: &ck_provider::exec::ExecError) -> Option<Self> {
        use ck_provider::exec::StreamFailure;
        match error.stream_failure? {
            StreamFailure::StoreFull => Some(BUSY),
            StreamFailure::StorageExhausted => Some(TOO_LARGE),
            _ => None,
        }
    }

    pub(crate) fn quota(reason: ck_quota::Refusal) -> Self {
        match reason {
            ck_quota::Refusal::Exhausted(unit) => Self {
                status: 429,
                message: match unit {
                    ck_quota::Unit::Tokens => "The API key has reached its token limit.",
                    ck_quota::Unit::NanoUsd => "The API key has reached its USD limit.",
                },
                code: "insufficient_quota",
                kind: "insufficient_quota",
            },
            ck_quota::Refusal::StorageUnavailable => Self {
                status: 503,
                message: "Quota storage is unavailable; requests on keys with a limit resume once it is saved again.",
                code: "quota_storage_unavailable",
                kind: "server_error",
            },
        }
    }

    pub(crate) fn openai(&self) -> Response {
        crate::http::errors::openai(self.status, self.message, self.kind, None, Some(self.code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Error text is written by Go's encoder, which HTML-escapes `<`, `>` and `&`.
    #[test]
    fn openai_errors_html_escape_like_go() {
        assert_eq!(
            openai_body(400, "a <b> & c"),
            r#"{"error":{"message":"a \u003cb\u003e \u0026 c","type":"invalid_request_error","param":null,"code":null}}"#
        );
    }

    // The cooldown body, byte for byte as the earlier service answered it.
    #[test]
    fn a_cooldown_body_matches_the_old_service() {
        let failure = Failure::Cooldown {
            model: "fast".into(),
            provider: String::new(),
            wait: std::time::Duration::from_millis(900),
            cause: Some(r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#.into()),
        };
        assert_eq!(
            openai_body(429, &failure.text()),
            r#"{"error":{"message":"All credentials for model fast are cooling down (last error: rate_limit_error: slow down)","type":"rate_limit_error","param":null,"code":"model_cooldown","reset_seconds":1,"last_upstream_error":"rate_limit_error: slow down","reset_time":"1s","model":"fast"}}"#
        );
    }

    #[test]
    fn uncommitted_upstream_failures_keep_the_existing_body() {
        use ck_provider::{exec::ExecError, reported_error::ReportedError};
        for (status, body, kind) in [
            (
                429,
                r#"{"status":429,"error":{"type":"usage_limit_reached","resets_at":2000000000}}"#,
                "usage_limit_reached",
            ),
            (
                503,
                r#"{"status":503,"error":{"type":"server_error","message":"unavailable","retry_hint":2}}"#,
                "server_error",
            ),
        ] {
            let mut error = ExecError::local(status, FailureScope::Credential, body).from_upstream();
            error.reported_error = Some(Box::new(ReportedError {
                log_code: "-".into(),
                log_type: kind.into(),
                client: None,
            }));
            let failure = Failure::Exec(error);
            assert_eq!(client_text(&failure, false), body);
            assert_eq!(client_text(&failure, true), body);
        }
    }

    #[test]
    fn openai_envelope_preserves_official_fields() {
        let input = r#"{"error":{"message":"invalid parameter","type":"invalid_request_error","param":"model","code":"unknown_parameter"}}"#;
        assert_eq!(
            serde_json::from_str::<Value>(&openai_body(400, input)).unwrap(),
            serde_json::from_str::<Value>(input).unwrap()
        );
        for text in ["plain text", "[]", "null", r#"{"ok":true}"#] {
            let value: Value = serde_json::from_str(&openai_body(400, text)).unwrap();
            assert_eq!(value["error"]["message"], text);
            assert_eq!(value["error"]["type"], "invalid_request_error");
            assert_eq!(value["error"].get("param"), Some(&Value::Null));
            assert_eq!(value["error"].get("code"), Some(&Value::Null));
        }
    }

    #[test]
    fn openai_envelope_keeps_members_the_upstream_or_scheduler_adds() {
        // (input, member, expected)
        let rows = [
            (
                r#"{"error":{"message":"m","code":429}}"#,
                "code",
                serde_json::json!(429),
            ),
            (
                r#"{"error":{"message":"m","type":"t","param":"p","code":"c","status":"RESOURCE_EXHAUSTED"}}"#,
                "status",
                serde_json::json!("RESOURCE_EXHAUSTED"),
            ),
            (
                r#"{"error":{"code":"model_cooldown","model":"x","provider":"claude","reset_seconds":3,"reset_time":"3s","last_upstream_error":"e","message":"m"}}"#,
                "reset_seconds",
                serde_json::json!(3),
            ),
            (
                r#"{"error":{"code":"model_cooldown","model":"x","provider":"claude","reset_seconds":3,"reset_time":"3s","last_upstream_error":"e","message":"m"}}"#,
                "last_upstream_error",
                serde_json::json!("e"),
            ),
        ];
        for (input, member, want) in rows {
            let value: Value = serde_json::from_str(&openai_body(429, input)).unwrap();
            assert_eq!(value["error"][member], want, "{input}");
            assert!(value["error"]["type"].is_string(), "{input}");
            assert!(value["error"].get("param").is_some(), "{input}");
            assert!(value["error"].get("code").is_some(), "{input}");
        }
    }

    #[test]
    fn claude_route_hides_local_executor_text_but_not_upstream_or_client_correctable_text() {
        use ck_provider::exec::ExecError;
        let local = ExecError::local(401, FailureScope::Credential, "missing refresh token");
        // An upstream answer need not carry headers (Meta, Antigravity, AI Studio).
        let upstream = ExecError::local(429, FailureScope::Model, "quota exhausted").from_upstream();
        // A refused token refresh keeps the endpoint's status; its scope is the credential's.
        let refresh = ExecError::local(
            400,
            FailureScope::Credential,
            "token refresh failed with status 400: invalid_grant",
        );
        let compact = ExecError::local(
            400,
            FailureScope::Request,
            "This model does not support compaction; choose a model that does.",
        );
        let unavailable = Failure::Unavailable {
            code: "auth_not_found",
            providers: vec!["claude".into()],
            model: "m".into(),
            cause: None,
            retry_after: None,
        };
        // (failure, message the client sees)
        let rows = [
            (Failure::Exec(local), "Unauthorized"),
            (Failure::Exec(refresh), "Bad Request"),
            (Failure::Exec(upstream), "quota exhausted"),
            (
                Failure::Exec(compact),
                "This model does not support compaction; choose a model that does.",
            ),
            (Failure::UnknownModel("nope".into()), "unknown provider for model nope"),
            (unavailable, "Service Unavailable"),
        ];
        for (failure, want) in rows {
            let response = claude(&failure);
            let bytes = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
                .unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(value["error"]["message"], want, "{value}");
        }
    }

    #[test]
    fn listed_served_claude_reconstruction_keeps_documented_codes() {
        // (status, upstream body, type, message, details.error_code)
        let rows = [
            (
                400,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"content mismatch","details":{"error_code":"compaction_content_mismatch","account":"secret"}},"request_id":"upstream-secret"}"#,
                "invalid_request_error",
                "content mismatch",
                Some("compaction_content_mismatch"),
            ),
            (
                529,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"try later","details":{"error_code":"compaction_unavailable"}}}"#,
                "overloaded_error",
                "try later",
                Some("compaction_unavailable"),
            ),
            (
                400,
                r#"{"error":{"type":"invalid_request_error","message":"update client","details":{"error_code":"claude_code_version_too_old","account":"secret"}}}"#,
                "invalid_request_error",
                "update client",
                Some("claude_code_version_too_old"),
            ),
            (409, "conflict", "conflict_error", "conflict", None),
            (
                429,
                r#"{"error":{"type":"vendor_quota_error","message":"usage limit reached","details":{"error_code":"private_code","account":"secret"}}}"#,
                "rate_limit_error",
                "usage limit reached",
                None,
            ),
        ];
        for (status, body, kind, message, code) in rows {
            let error = ck_provider::exec::ExecError::local(status, ck_provider::exec::FailureScope::Request, body)
                .from_upstream();
            let response = claude(&Failure::Exec(error));
            let bytes = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(response.into_body(), usize::MAX))
                .unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            let mut want = serde_json::json!({"type": kind, "message": message});
            if let Some(code) = code {
                want["details"] = serde_json::json!({"error_code": code});
            }
            assert_eq!(value["error"], want, "{body}");
            assert!(!value.to_string().contains("secret"), "{body}");
        }
    }

    #[test]
    fn claude_envelope_matches_go_detail_rules() {
        assert_eq!(
            claude_body(
                429,
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
            ),
            r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
        );
        assert_eq!(
            claude_body(400, r#"{"error":{"code":"bad_thing"}}"#),
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad_thing"}}"#
        );
        assert_eq!(
            claude_body(529, r#"{"type":"error","message":"busy"}"#),
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#
        );
        // Go: an empty upstream body becomes `status N` before formatting.
        assert_eq!(
            claude_body(500, "status 500"),
            r#"{"type":"error","error":{"type":"api_error","message":"status 500"}}"#
        );
        assert_eq!(
            claude_body(502, "  "),
            r#"{"type":"error","error":{"type":"api_error","message":"Bad Gateway"}}"#
        );
        assert_eq!(
            claude_body(408, "stream closed"),
            r#"{"type":"error","error":{"type":"timeout_error","message":"stream closed"}}"#
        );
    }

    /// v8.0.27 TestClaudeErrorMarks*MissingThreadForClientReplay: the executor's plain
    /// message and Anthropic's own JSON both get the replay marker; nothing else does.
    #[test]
    fn missing_thread_is_marked_for_client_replay() {
        const THREAD: &str = "No thread state was found for the requested previous_message_id. Replay the full conversation with thread create to start a new Thread.";
        let marked = format!(
            r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}","details":{{"error_code":"thread_not_found"}}}}}}"#
        );
        assert_eq!(claude_body(404, THREAD), marked);
        let upstream = format!(r#"{{"type":"error","error":{{"type":"not_found_error","message":"{THREAD}"}}}}"#);
        assert_eq!(claude_body(404, &upstream), marked);
        assert_eq!(
            claude_body(404, r#"{"error":{"type":"not_found_error","message":"Not Found"}}"#),
            r#"{"type":"error","error":{"type":"not_found_error","message":"Not Found"}}"#
        );
        assert!(!claude_body(500, THREAD).contains("thread_not_found"));
        // A direct (fast-mode) answer is rewritten on Claude routes only
        // (TestWriteClaudeDirectErrorMarksMissingThreadForClientReplay).
        let direct = |body: &str| {
            let mut error =
                ck_provider::exec::ExecError::local(404, ck_provider::exec::FailureScope::Request, body.to_owned());
            error.direct = true;
            Failure::Exec(error)
        };
        let read = |res: Response| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(axum::body::to_bytes(res.into_body(), usize::MAX))
                .unwrap()
        };
        let response: Value = serde_json::from_slice(&read(claude(&direct(&upstream)))).unwrap();
        assert_eq!(response["error"]["details"]["error_code"], "thread_not_found");
        assert!(response["request_id"].is_string());
        let response: Value = serde_json::from_slice(&read(openai(&direct(&upstream)))).unwrap();
        assert!(response["error"]["message"].is_string());
        assert!(response["error"].get("param").is_some());
        let response: Value = serde_json::from_slice(&read(claude(&direct("not found")))).unwrap();
        assert_eq!(response["error"]["type"], "not_found_error");
    }
}
