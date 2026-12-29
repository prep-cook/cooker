//! Error frames for the Responses WebSocket.

use axum::http::HeaderMap;
use ck_provider::reported_error::{TEXT_LIMIT, redact};
use serde_json::Value;

use crate::http::gojson::{self, Obj};
use crate::inference::errors::openai_error;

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
        return truncate(&redact(trimmed), TEXT_LIMIT);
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
        Value::String(s) => Value::String(truncate(&redact(s), TEXT_LIMIT)),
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

fn truncate(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        text.to_owned()
    } else {
        text.chars().take(limit).collect::<String>() + "…"
    }
}
