//! Source: crates/ck-server/src/realtime/websocket_requests.rs@546ca49d.
//! Request edits and error frames for the Responses WebSocket.
//!
//! Every edit goes through the sjson-compatible editor below, so untouched request bytes
//! reach request ingress exactly as the client sent them.

use ck_provider::json as gj;

/// `sjson.SetRawBytes` through `ck_wire::json`; an edit sjson rejects keeps the input.
pub(crate) fn set_raw(json: &str, path: &str, raw: &str) -> String {
    edited(json, |out| gj::set_raw(out, path, raw))
}

/// `sjson.SetBytes` with a string value.
pub(crate) fn set_str(json: &str, path: &str, value: &str) -> String {
    edited(json, |out| gj::set_str(out, path, value))
}

/// `sjson.DeleteBytes`.
pub(crate) fn delete(json: &str, path: &str) -> String {
    edited(json, |out| gj::delete(out, path))
}

fn edited(json: &str, edit: impl FnOnce(&mut Vec<u8>) -> bool) -> String {
    let mut out = json.as_bytes().to_vec();
    if !edit(&mut out) {
        return json.to_owned();
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// encoding/json string encoding (`json.Marshal` escapes HTML).
fn go_quote(s: &str, escape_html: bool) -> String {
    let mut out = Vec::with_capacity(s.len() + 2);
    gj::marshal_str(&mut out, s.as_bytes(), escape_html);
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

pub(crate) const CREATE: &str = "response.create";
pub(crate) const APPEND: &str = "response.append";

pub(crate) fn status_text(status: u16) -> &'static str {
    match status {
        413 => "Request Entity Too Large",
        414 => "Request URI Too Long",
        416 => "Requested Range Not Satisfiable",
        422 => "Unprocessable Entity",
        418 => "I'm a teapot",
        s => http_status_text(s),
    }
}

fn http_status_text(status: u16) -> &'static str {
    axum::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or_default()
}

/// `handlers.BuildErrorResponseBodyWithError` (no terminal-auth classification).
fn error_body(status: u16, text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.is_empty() && gjson::valid(trimmed) {
        return compact_json(trimmed);
    }
    let (kind, code) = match status {
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "insufficient_quota"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        404 => ("invalid_request_error", "model_not_found"),
        408 => ("server_error", "request_timeout"),
        500.. => ("server_error", "internal_server_error"),
        _ => ("invalid_request_error", ""),
    };
    let mut body = format!(r#"{{"error":{{"message":{},"type":"{kind}""#, go_quote(text, true));
    if !code.is_empty() {
        body.push_str(&format!(r#","code":"{code}""#));
    }
    body.push_str("}}");
    body
}

/// `buildResponsesWebsocketErrorPayload`: `{"type":"error","status":S,"error":{...}}`,
/// with the first value of each `addon` header under `headers` (Go sets them in map
/// order, so only a single header has a fixed position).
pub(crate) fn error_payload(status: u16, message: &str, addon: Option<&axum::http::HeaderMap>) -> String {
    let status = if status == 0 { 500 } else { status };
    let text = if message.trim().is_empty() {
        status_text(status).to_owned()
    } else {
        message.to_owned()
    };
    let body = error_body(status, &text);
    let mut payload = set_str("{}", "type", "error");
    payload = set_raw(&payload, "status", &status.to_string());
    if let Some(addon) = addon.filter(|h| !h.is_empty()) {
        let mut headers = String::from("{}");
        for name in addon.keys() {
            let Some(value) = addon.get(name) else { continue };
            // Go's escaping, verbatim (its `\\.` splits a dotted name).
            let key = ck_provider::proxy::canonical_header(name.as_str())
                .replace(r"\\", r"\\\\")
                .replace('.', r"\\.");
            headers = set_str(&headers, &key, &String::from_utf8_lossy(value.as_bytes()));
        }
        payload = set_raw(&payload, "headers", &headers);
    }
    if gjson::valid(&body) {
        let error = gjson::get(&body, "error");
        payload = if error.exists() {
            set_raw(&payload, "error", error.json())
        } else {
            set_raw(&payload, "error", &body)
        };
    }
    if !gjson::get(&payload, "error").exists() {
        payload = set_str(&payload, "error.type", "server_error");
        payload = set_str(&payload, "error.message", &text);
    }
    payload
}

// Source: crates/ck-server/src/inference/errors.rs@546ca49d.
/// Go `json.Compact` of valid JSON: the white space between tokens dropped, strings
/// untouched (no HTML escaping), so an upstream error fits on one SSE `data:` line.
fn compact_json(json: &str) -> String {
    let mut out = Vec::with_capacity(json.len());
    let (mut in_string, mut escaped) = (false, false);
    for &b in json.as_bytes() {
        if in_string {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
        } else if !matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
            in_string = b == b'"';
            out.push(b);
        }
    }
    // Only ASCII white space was removed, outside strings.
    String::from_utf8(out).expect("compacting valid UTF-8 JSON keeps it UTF-8")
}

// Source: crates/ck-server/src/inference/openai.rs@546ca49d.
use crate::http::gojson;
use serde_json::Value;

/// Go `responsesStreamErrorText`: sensitive values redacted, long text truncated, JSON
/// errors reduced to their `error` object.
pub(super) fn sanitize_error_text(status: u16, text: &str) -> String {
    let trimmed = gojson::trim(text);
    let trimmed = if trimmed.is_empty() {
        gojson::status_text(status)
    } else {
        trimmed
    };
    let Ok(Value::Object(root)) = serde_json::from_str::<Value>(trimmed) else {
        return truncate(&redact(trimmed), 2048);
    };
    let error = root.get("error").filter(|e| e.is_object()).or_else(|| {
        root.get("response")
            .and_then(|r| r.get("error"))
            .filter(|e| e.is_object())
    });
    if let Some(error) = error {
        let mut out = serde_json::Map::new();
        out.insert("error".into(), sanitize_node(error));
        if let Some(seq) = root.get("sequence_number") {
            out.insert("sequence_number".into(), seq.clone());
        }
        return gojson::sorted(&Value::Object(out));
    }
    gojson::sorted(&sanitize_node(&Value::Object(root)))
}

fn sensitive_key(key: &str) -> bool {
    let k = key.trim().to_ascii_lowercase().replace('-', "_");
    if ["tokens", "token_count", "token_limit", "token_usage"]
        .iter()
        .any(|s| k.contains(s))
    {
        return false;
    }
    matches!(
        k.as_str(),
        "authorization"
            | "secret"
            | "password"
            | "passwd"
            | "api_key"
            | "apikey"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "session_token"
            | "api_token"
            | "client_secret"
            | "client_key"
    ) || ["_secret", "_password", "_api_key", "_token"]
        .iter()
        .any(|s| k.ends_with(s))
}

fn sanitize_node(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(truncate(&redact(s), 2048)),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if sensitive_key(k) {
                            "[REDACTED]".into()
                        } else {
                            sanitize_node(v)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(sanitize_node).collect()),
        other => other.clone(),
    }
}

fn redact(text: &str) -> String {
    static VALUE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)((?:"?(?:api[_-]?key|access[_-]?token|token|authorization|secret)"?)\s*[=:]\s*"?)([^\s"&,;}]+)"#,
        )
        .unwrap()
    });
    static BEARER: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]+").unwrap());
    let text = VALUE.replace_all(text, "${1}[REDACTED]");
    BEARER.replace_all(&text, "Bearer [REDACTED]").into_owned()
}

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}
