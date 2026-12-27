//! Anthropic Messages routes (sdk/api/handlers/claude/code_handlers.go).

use std::sync::Arc;

use axum::Extension;
use axum::extract::{Request, State, rejection::BytesRejection};
use axum::http::HeaderMap;
use ck_provider::exec::Caller;
use serde::Deserializer as _;
use serde::de::{IgnoredAny, MapAccess, Visitor};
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

/// An explicit empty value and `sse` both omit the upstream parameter. Only `sse` asks
/// for events, and only a valid query without either key allows the alias to choose.
#[derive(Default)]
pub(crate) struct Alt {
    pub upstream: Option<String>,
    pub sse: bool,
    pub absent: bool,
}

pub(crate) fn alt(query: &str) -> Alt {
    let value = crate::net::access::query_alt(query);
    let sse = value.as_deref() == Some(b"sse");
    let absent = value.is_none() && crate::net::access::query_error(query.as_bytes()).is_none();
    let upstream = value
        .filter(|v| !v.is_empty() && !sse)
        .map(|v| String::from_utf8_lossy(&v).into_owned());
    Alt { upstream, sse, absent }
}

/// Reads the top-level `model` and `stream` without materializing the rest. The last of a
/// repeated name counts, `null` is none, and a body that is not one JSON object has neither.
pub(crate) fn peek(body: &[u8]) -> serde_json::Map<String, Value> {
    struct Fields;
    impl<'de> Visitor<'de> for Fields {
        type Value = serde_json::Map<String, Value>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut fields = Self::Value::new();
            while let Some(name) = map.next_key::<String>()? {
                if !matches!(&*name, "model" | "stream") {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
                match map.next_value()? {
                    Value::Null => fields.remove(&name),
                    value => fields.insert(name, value),
                };
            }
            Ok(fields)
        }
    }
    let mut body = serde_json::Deserializer::from_slice(body);
    let fields = body.deserialize_map(Fields);
    fields
        .and_then(|fields| body.end().map(|()| fields))
        .unwrap_or_default()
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
            let got = alt(case["in"].as_str().unwrap()).upstream;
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

    #[test]
    fn peek_reads_the_last_of_a_repeated_field_and_leaves_the_rest_to_ingress() {
        let read = |body: &str| Value::Object(peek(body.as_bytes()));
        let deep = format!(r#"{{"x":{}1{},"model":"m"}}"#, "[".repeat(1000), "]".repeat(1000));
        for (body, want) in [
            (
                r#"{"model":"a","stream":false,"model":"b","stream":true}"#,
                serde_json::json!({"model":"b","stream":true}),
            ),
            (r#"{"model":"a","model":null}"#, serde_json::json!({})),
            (r#"{"x":{"model":"a"},"stream":1}"#, serde_json::json!({"stream":1})),
            (deep.as_str(), serde_json::json!({"model":"m"})),
            (r#"{"model":"a"} trailing"#, serde_json::json!({})),
            (r#"["model"]"#, serde_json::json!({})),
        ] {
            assert_eq!(read(body), want, "{body}");
        }
    }

    #[test]
    fn only_an_explicit_alt_sse_asks_for_events() {
        for (query, want) in [
            ("alt=sse", true),
            ("$alt=sse", true),
            ("key=k&alt=sse", true),
            ("", false),
            ("alt=", false),
            ("alt=json", false),
            ("alt=json&$alt=sse", false),
            ("$alt=sse&alt=", false),
            ("$alt=json&alt=sse", true),
        ] {
            assert_eq!(alt(query).sse, want, "{query}");
        }
    }
}
