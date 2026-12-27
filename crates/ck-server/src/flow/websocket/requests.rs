//! Request edits and error frames for the Responses WebSocket.
//!
//! An edit replaces only the member it names, so the other request bytes reach request ingress
//! exactly as the client sent them.

use axum::http::HeaderMap;
use ck_provider::json as gj;
use serde_json::Value;

use crate::http::gojson::{self, Obj};
use crate::inference::errors::openai_error;

/// Sets `path` to the JSON `raw`. An edit the editor rejects keeps the input.
pub(super) fn set_raw(json: &str, path: &str, raw: &str) -> String {
    edited(json, |out| gj::set_raw(out, path, raw))
}

/// Removes `path`.
pub(super) fn delete(json: &str, path: &str) -> String {
    edited(json, |out| gj::delete(out, path))
}

fn edited(json: &str, edit: impl FnOnce(&mut Vec<u8>) -> bool) -> String {
    let mut out = json.as_bytes().to_vec();
    if !edit(&mut out) {
        return json.to_owned();
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// The error frame of a refused request: `{"type":"error","status":S,"error":{...}}`, with the
/// first value of each `addon` header under `headers`. `message` is a text or an error body.
pub(super) fn error_payload(status: u16, message: &str, addon: Option<&HeaderMap>) -> String {
    let mut payload = Obj::new().str("type", "error").raw("status", &status.to_string());
    if let Some(addon) = addon.filter(|headers| !headers.is_empty()) {
        let headers = addon.keys().fold(Obj::new(), |headers, name| {
            let value = String::from_utf8_lossy(addon[name].as_bytes());
            headers.str(&ck_provider::proxy::canonical_header(name.as_str()), &value)
        });
        payload = payload.raw("headers", &headers.finish());
    }
    payload.raw("error", &openai_error(status, message)).finish()
}

/// The text of a stream error: sensitive values redacted, long text truncated, JSON errors
/// reduced to their `error` object.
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

fn sanitize_node(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(truncate(&redact(s), 2048)),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if ck_config::sensitive::name(k) {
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
