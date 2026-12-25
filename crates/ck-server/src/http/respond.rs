//! Response plumbing shared by the inference routes.

use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_config::Config;

/// A JSON response with an explicit Content-Type.
pub fn json(status: u16, content_type: &'static str, body: impl Into<Body>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body.into(),
    )
        .into_response()
}

/// gin `c.JSON`: compact JSON with the charset parameter.
pub fn gin_json(status: u16, body: String) -> Response {
    json(status, "application/json; charset=utf-8", body)
}

/// gin `c.JSON(status, ErrorResponse{Error: ErrorDetail{Message, Type}})`.
pub fn error_detail(status: u16, message: &str, kind: &str) -> Response {
    let detail = crate::http::gojson::Obj::new()
        .str("message", message)
        .str("type", kind)
        .raw("param", "null")
        .raw("code", "null")
        .finish();
    gin_json(status, crate::http::gojson::Obj::new().raw("error", &detail).finish())
}

/// `requests.passthrough-headers` (Go `PassthroughHeadersEnabled`): upstream response
/// headers reach the client. Off by default.
pub fn passthrough_headers(cfg: &Config) -> bool {
    cfg.document
        .get("requests")
        .and_then(|r| r.get("passthrough-headers"))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false)
}

/// Go `cpaReservedResponseHeaders`: headers CPA manages itself.
pub fn reserved_response_header(name: &str) -> bool {
    [
        "access-control-allow-credentials",
        "access-control-allow-headers",
        "access-control-allow-methods",
        "access-control-allow-origin",
        "access-control-expose-headers",
        "access-control-max-age",
        "x-ck-trace-id",
    ]
    .iter()
    .any(|r| name.eq_ignore_ascii_case(r))
}

/// Go `hopByHopHeaders`: RFC 7230 hop-by-hop headers, `Set-Cookie`, and the framing
/// headers CPA sets itself.
fn hop_by_hop(name: &str) -> bool {
    [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
        "set-cookie",
        "content-length",
        "content-encoding",
    ]
    .iter()
    .any(|h| name.eq_ignore_ascii_case(h))
}

/// Go `FilterUpstreamHeaders`: upstream headers without hop-by-hop, reserved,
/// `Connection`-listed and AI-gateway headers (Claude Code reports gateways it sees).
pub fn filter_upstream_headers(src: &axum::http::HeaderMap) -> axum::http::HeaderMap {
    const GATEWAY_PREFIXES: [&str; 6] = ["x-litellm-", "helicone-", "x-portkey-", "cf-aig-", "x-kong-", "x-bt-"];
    let scoped: Vec<String> = src
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut out = axum::http::HeaderMap::new();
    for (name, value) in src {
        let key = name.as_str();
        if hop_by_hop(key)
            || reserved_response_header(key)
            || scoped.iter().any(|s| s == key)
            || GATEWAY_PREFIXES.iter().any(|p| key.starts_with(p))
        {
            continue;
        }
        out.append(name.clone(), value.clone());
    }
    out
}

/// The upstream headers of an answer from `provider` that reach the client: all of
/// [`filter_upstream_headers`] with passthrough on, else only Kimi's request proof.
pub fn sent_upstream_headers(cfg: &Config, provider: &str, upstream: &axum::http::HeaderMap) -> axum::http::HeaderMap {
    let filtered = filter_upstream_headers(upstream);
    if passthrough_headers(cfg) {
        return filtered;
    }
    let mut proof = axum::http::HeaderMap::new();
    if ck_provider::kimi::PROVIDERS.contains(&provider) {
        for name in ["msh-request-timestamp", "msh-request-signature"] {
            for value in filtered.get_all(name) {
                proof.append(name, value.clone());
            }
        }
    }
    proof
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_header_filter_matches_go() {
        use std::collections::BTreeMap;
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/server_go.json")).unwrap();
        let as_map = |v: &serde_json::Value| -> BTreeMap<String, Vec<String>> {
            v.as_object()
                .unwrap()
                .iter()
                .map(|(k, vs)| {
                    let values = vs.as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_owned());
                    (k.to_ascii_lowercase(), values.collect())
                })
                .collect()
        };
        let cases = fixture["upstream_headers"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        for case in cases {
            let mut src = axum::http::HeaderMap::new();
            for (name, values) in as_map(&case["in"]) {
                // Go's trace header is X-CPA-TRACE-ID.
                let name = name.replace("x-cpa-", "x-ck-");
                for value in values {
                    src.append(
                        axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                        HeaderValue::from_str(&value).unwrap(),
                    );
                }
            }
            let got = filter_upstream_headers(&src);
            let mut got_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for (name, value) in &got {
                got_map
                    .entry(name.as_str().to_owned())
                    .or_default()
                    .push(value.to_str().unwrap().to_owned());
            }
            assert_eq!(got_map, as_map(&case["out"]));
        }
    }
}
