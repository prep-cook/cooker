// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/claude.rs
//! Anthropic Messages routes (sdk/api/handlers/claude/code_handlers.go).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Request, State, rejection::BytesRejection};
use axum::http::HeaderMap;
use ck_provider::exec::Caller;
use serde_json::Value;

use crate::Runtime;
use crate::flow::{self, Protocol};
use crate::http::body_limit::Limit;
use axum::response::Response;

use crate::http::respond;

/// gin `GetRawData` failure: 400 `Invalid request: ...`.
pub fn read_failed(rejection: &BytesRejection) -> Response {
    let (status, reason) = read_error(rejection);
    respond::error_detail(status, &format!("Invalid request: {reason}"), "invalid_request_error")
}

/// The status and text for a failed body read: Go's `HTTPStatusFromErrorOr(err, 400)`
/// and `err.Error()`, which is 413 for the configured body limit.
pub(crate) fn read_error(rejection: &BytesRejection) -> (u16, String) {
    if crate::http::body_limit::is_too_large(rejection)
        || rejection.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE
    {
        (413, crate::http::body_limit::MESSAGE.to_owned())
    } else {
        (400, rejection.body_text())
    }
}

/// `POST /v1/messages` uses the same admission, dispatch and settlement as Chat.
pub(crate) async fn messages(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: Request,
) -> Response {
    flow::handle(Protocol::Anthropic, None, rt, caller, headers, limit, req).await
}

/// `POST /v1/messages/count_tokens` is an upstream-only count on the shared flow.
pub(crate) async fn count_tokens(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: Request,
) -> Response {
    flow::handle(Protocol::AnthropicCount, None, rt, caller, headers, limit, req).await
}

const DD_PREFIX: &str = "claude-fable-5-dd-";

/// Baseline `EnsureClaudeModelIDPrefix`: non-Claude models in an Anthropic catalog
/// use the same reversible spelling the Messages handler accepts.
pub(super) fn ensure_dd(id: &str) -> String {
    if id.is_empty() || id.starts_with("claude-") {
        id.to_owned()
    } else {
        format!("{DD_PREFIX}{}", id.chars().rev().collect::<String>())
    }
}

/// Go `ResolveClaudeModelIDPrefix`: `claude-fable-5-dd-<reversed>` names the reversed
/// model, which the Anthropic catalog advertises for non-Claude IDs.
pub fn resolve_dd(id: &str) -> String {
    let (base, suffix) = match id.rfind('(') {
        Some(i) if id.ends_with(')') => (&id[..i], Some(&id[i + 1..id.len() - 1])),
        _ => (id, None),
    };
    let Some(encoded) = base.strip_prefix(DD_PREFIX).filter(|e| !e.is_empty()) else {
        return id.to_owned();
    };
    let resolved: String = encoded.chars().rev().collect();
    match suffix {
        Some(s) => format!("{resolved}({s})"),
        None => resolved,
    }
}

/// Go `GetAlt`: `alt` when present (even empty), else `$alt`; `sse` and the empty
/// string both mean none, as Go's `""`.
pub fn alt(query: &str) -> Option<String> {
    let value = crate::net::access::query_get(query, "alt").or_else(|| crate::net::access::query_get(query, "$alt"))?;
    let value = String::from_utf8_lossy(&value).into_owned();
    (!value.is_empty() && value != "sse").then_some(value)
}

/// Reads the top-level fields a route needs without materializing the rest.
pub(crate) fn peek(body: &[u8]) -> serde_json::Map<String, Value> {
    #[derive(serde::Deserialize, Default)]
    struct Peek {
        #[serde(default)]
        model: Option<Value>,
        #[serde(default)]
        stream: Option<Value>,
    }
    let peek: Peek = serde_json::from_slice(body).unwrap_or_default();
    let mut out = serde_json::Map::new();
    if let Some(m) = peek.model {
        out.insert("model".into(), m);
    }
    if let Some(s) = peek.stream {
        out.insert("stream".into(), s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Go `GetAlt` goldens (tests/reference/server/main.go `alts`): an empty `alt`
    /// stops the `$alt` fallback and means none.
    #[test]
    fn alt_matches_go() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/fixtures/server_go.json")).unwrap();
        let cases = fixture["alt"].as_array().unwrap();
        assert_eq!(cases.len(), 13);
        for case in cases {
            let want = case["out"].as_str().unwrap();
            let got = alt(case["in"].as_str().unwrap());
            assert_eq!(got.as_deref().unwrap_or(""), want, "query {}", case["in"]);
            assert_eq!(got.is_some(), !want.is_empty());
        }
    }

    #[test]
    fn encoded_catalog_ids_resolve_to_their_original_route() {
        assert_eq!(resolve_dd("claude-fable-5-dd-5-tpg"), "gpt-5");
        assert_eq!(resolve_dd("claude-fable-5-dd-5-tpg(high)"), "gpt-5(high)");
        assert_eq!(resolve_dd("claude-opus-4-6"), "claude-opus-4-6");
    }

    #[test]
    fn peek_fields_are_independent() {
        let fields = peek(br#"{"model":" claude-opus-5 ","stream":"yes","x":[1]}"#);
        assert_eq!(
            crate::http::gojson::gjson_string(fields.get("model")),
            " claude-opus-5 "
        );
        assert_eq!(fields.get("stream"), Some(&Value::String("yes".into())));
        assert!(peek(b"not json").is_empty());
    }
}
