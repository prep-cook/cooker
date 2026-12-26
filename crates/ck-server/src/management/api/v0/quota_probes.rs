//! `POST /admin/v0/probes` (Go api_tools.go `APICall`): one HTTP request made on the
//! management caller's behalf, optionally with a credential's token substituted for
//! `$TOKEN$` and through that credential's proxy.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ck_config::go_url;
use ck_config::gostr::GoStr;
use ck_provider::credentials;
use ck_provider::proxy::{self, GoHeaders, Proxy, Route, Upstream};
use serde::Serialize;
use serde_json::Value;
use utoipa::ToSchema;

use super::Errors;
use crate::http::body_limit::FirstJson;
use crate::management::api::admin::AdminError;
use crate::management::api::api_call::{bind_struct, client_for, token_for};
use crate::management::api::{Management, json_ordered, read_status};

const TIMEOUT: Duration = Duration::from_secs(60);
/// ponytail: Go reads the upstream body without a bound; 64 MiB keeps a hostile
/// upstream from exhausting a small VPS and covers every provider usage endpoint.
const MAX_BODY: usize = 64 << 20;
const MAX_HEADERS: usize = 16_384;

/// One HTTP request to make. Member names are matched as Go's `encoding/json` matches
/// them, so case does not count.
#[derive(Default, ToSchema)]
pub(crate) struct ProbeRequest {
    /// `auth_index` of the credential whose token `$TOKEN$` stands for and whose proxy
    /// is used. Without it no token is substituted.
    #[schema(value_type = String, required = false)]
    auth_index: Option<String>,
    /// HTTP method, in any case.
    method: String,
    /// Absolute URL, with a scheme and a host.
    url: String,
    /// `direct` or a proxy URL for this request. Empty: the credential's proxy, else the
    /// global one, else a direct connection.
    #[schema(required = false)]
    proxy_url: String,
    /// Request headers. `Host` sets the host of the request. `$TOKEN$` in a value is
    /// replaced by the credential's token.
    #[schema(value_type = std::collections::BTreeMap<String, String>, required = false)]
    header: Option<Vec<(String, String)>>,
    /// Request body; none when empty. `$TOKEN$` is replaced by the credential's token.
    #[schema(required = false)]
    data: String,
}

/// What the probed server answered.
#[derive(Serialize, ToSchema)]
pub(crate) struct Probe {
    /// HTTP status of the probed server's answer. This operation answers 200 whatever it is.
    status_code: u16,
    /// Response headers by canonical name, each with its values.
    header: BTreeMap<String, Vec<String>>,
    /// Response body as text; bytes that are not UTF-8 are replaced.
    body: String,
}

/// A refused or failed probe: status, code and detail.
type Refusal = (u16, &'static str, &'static str);

fn invalid(detail: &'static str) -> Refusal {
    (400, "invalid_body", detail)
}

fn failed(detail: &'static str) -> Refusal {
    (502, "request_failed", detail)
}

/// gin `ShouldBindJSON` into Go's `apiCallRequest`: the first JSON value only (trailing data
/// is ignored); every member applied in order with field names matched exactly first
/// and then under Unicode case folding in struct order; null leaves a string as it was, clears
/// a pointer and nils the header map; a later header object merges into the map; any
/// type mismatch fails the bind.
fn decode(body: &[u8]) -> Option<ProbeRequest> {
    const FIELDS: [&str; 6] = ["auth_index", "method", "url", "proxy_url", "header", "data"];
    let members = bind_struct(body, &FIELDS)?;
    let mut req = ProbeRequest::default();
    let text = |v: &Value, slot: &mut String| -> Option<()> {
        match v {
            Value::String(s) => *slot = s.clone(),
            Value::Null => {}
            _ => return None,
        }
        Some(())
    };
    for (field, v) in members {
        match field {
            0 => {
                req.auth_index = match v {
                    Value::String(s) => Some(s),
                    Value::Null => None,
                    _ => return None,
                }
            }
            1 => text(&v, &mut req.method)?,
            2 => text(&v, &mut req.url)?,
            3 => text(&v, &mut req.proxy_url)?,
            4 => match v {
                Value::Null => req.header = None,
                Value::Object(m) => {
                    let header = req.header.get_or_insert_with(Vec::new);
                    for (k, v) in m {
                        let v = match v {
                            Value::String(s) => s,
                            Value::Null => String::new(),
                            _ => return None,
                        };
                        match header.iter_mut().find(|(name, _)| *name == k) {
                            Some(slot) => slot.1 = v,
                            None => header.push((k, v)),
                        }
                    }
                }
                _ => return None,
            },
            _ => text(&v, &mut req.data)?,
        }
    }
    Some(req)
}

/// A request ready to be sent.
struct Outgoing {
    client: wreq::Client,
    method: Method,
    url: String,
    header: GoHeaders,
    body: Option<Bytes>,
}

/// The request to send for `body`, with the token in its place.
fn prepare(state: &Management, body: &[u8]) -> Result<Outgoing, Refusal> {
    let mut req = decode(body).ok_or(invalid("invalid body"))?;
    let method = req.method.trim().go_upper();
    if method.is_empty() {
        return Err(invalid("missing method"));
    }
    let url = req.url.trim().to_owned();
    if url.is_empty() {
        return Err(invalid("missing url"));
    }
    if !go_url::parse(&url).is_some_and(|u| !u.scheme.is_empty() && !u.host().is_empty()) {
        return Err(invalid("invalid url"));
    }
    let request_proxy = req.proxy_url.trim().to_owned();
    if !request_proxy.is_empty() && matches!(Proxy::parse(&request_proxy), Proxy::Invalid) {
        return Err(invalid("invalid proxy_url"));
    }
    let auth_index = req.auth_index.as_deref().map(str::trim).unwrap_or_default().to_owned();
    let credential = (!auth_index.is_empty())
        .then(|| {
            state
                .rt
                .store()
                .snapshot()
                .into_iter()
                .find(|c| credentials::auth_index(c) == auth_index)
        })
        .flatten();
    // ponytail: Go refreshes antigravity, meta and xai tokens here when due; those
    // providers have no executor in cooker yet, so their stored token is used.
    let token = credential.as_deref().map(token_for).unwrap_or_default();
    let unknown = !auth_index.is_empty() && credential.is_none();
    substitute(&mut req, &token, unknown)?;
    let method = Method::from_bytes(method.as_bytes()).map_err(|_| invalid("failed to build request"))?;
    let headers = req.header.take().unwrap_or_default();
    // ponytail: `http::HeaderMap` panics past 32768 entries where Go's map would not;
    // such a request is refused instead of sent.
    if headers.len() > MAX_HEADERS {
        return Err(failed("request failed"));
    }
    let mut header = GoHeaders::new();
    for (key, value) in headers {
        if key.eq_ignore_ascii_case("host") {
            let host = value.trim();
            if !host.is_empty() {
                header.set("Host", host);
            }
            continue;
        }
        header.set(&key, value);
    }
    let client = client_for(state, credential.as_deref(), &request_proxy).ok_or(failed("request failed"))?;
    let body = (!req.data.is_empty()).then(|| Bytes::from(req.data));
    Ok(Outgoing {
        client,
        method,
        url,
        header,
        body,
    })
}

/// Puts `token` wherever `$TOKEN$` stands in a header value or in `data`. `unknown`:
/// the named credential does not exist.
fn substitute(req: &mut ProbeRequest, token: &str, unknown: bool) -> Result<(), Refusal> {
    let missing = || {
        let detail = if unknown {
            "auth credential not found for auth_index"
        } else {
            "auth token not found"
        };
        (400, "probe.no_token", detail)
    };
    for (_, value) in req.header.iter_mut().flatten() {
        if value.contains("$TOKEN$") {
            if token.is_empty() {
                return Err(missing());
            }
            *value = value.replace("$TOKEN$", token);
        }
    }
    if req.data.contains("$TOKEN$") {
        if token.is_empty() {
            return Err(missing());
        }
        let valid_json = serde_json::from_str::<serde::de::IgnoredAny>(&req.data).is_ok();
        let replacement = if valid_json && token.contains(['"', '\\', '\r', '\n', '\t']) {
            let mut quoted = Vec::new();
            ck_provider::json::marshal_str(&mut quoted, token.as_bytes(), true);
            String::from_utf8_lossy(&quoted[1..quoted.len() - 1]).into_owned()
        } else {
            token.to_owned()
        };
        req.data = req.data.replace("$TOKEN$", &replacement);
    }
    Ok(())
}

async fn send(out: Outgoing) -> Result<Probe, Refusal> {
    let client = out.client;
    let upstream = proxy::send_request(
        &|_| {
            Ok(Route {
                client: client.clone(),
                order: None,
            })
        },
        out.method,
        &out.url,
        out.header,
        out.body,
        Some(TIMEOUT),
    )
    .await
    .map_err(|_| failed("request failed"))?;
    answered(upstream).await
}

async fn answered(upstream: Upstream) -> Result<Probe, Refusal> {
    let status_code = upstream.status;
    // Go's transport moves these out of `Response.Header`: `Transfer-Encoding` always,
    // and a chunked response's `Trailer` declaration.
    let chunked = upstream
        .headers
        .get_all("transfer-encoding")
        .iter()
        .any(|v| v.to_str().is_ok_and(|v| v.to_ascii_lowercase().contains("chunked")));
    let mut header: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, value) in upstream.headers.iter() {
        if name == "transfer-encoding" || (chunked && name == "trailer") {
            continue;
        }
        header
            .entry(proxy::canonical_header(name.as_str()))
            .or_default()
            .push(String::from_utf8_lossy(value.as_bytes()).into_owned());
    }
    let data = match proxy::read_all(upstream.body, MAX_BODY + 1, false).await {
        Ok(d) if d.len() <= MAX_BODY => d,
        _ => return Err((502, "invalid_response", "failed to read response")),
    };
    Ok(Probe {
        status_code,
        header,
        body: String::from_utf8_lossy(&data).into_owned(),
    })
}

/// Send one request
///
/// Makes one HTTP request and answers with what came back, whatever its status. With
/// `auth_index`, `$TOKEN$` in a header value or in `data` is replaced by that
/// credential's token; the token is in the answer only if the probed server echoes it.
///
/// Limits: any host is allowed, given an absolute URL with a scheme and a host.
/// Redirects are followed as Go's client follows them. The request has 60 seconds. An
/// answer body over 64 MiB and more than 16384 request headers are refused with 502.
/// This operation's own body is limited by `server.max-request-body-bytes`.
///
/// No precondition: the server stores nothing and changes no resource.
#[utoipa::path(
    post,
    path = "/admin/v0/probes",
    operation_id = "createProbe",
    tag = "probes",
    request_body = ProbeRequest,
    responses(
        (status = 200, description = "What the probed server answered.", body = Probe,
            headers(("X-Request-Id" = String, description = "Id of this request, also in the access log."))),
        (status = 400, response = Errors),
        (status = 502, response = Errors),
    ),
)]
pub(crate) async fn create_probe(
    State(state): State<Arc<Management>>,
    body: Result<FirstJson, BytesRejection>,
) -> Result<Response, AdminError> {
    let refuse = |(status, code, detail): Refusal| AdminError::new(&state, status, code, detail);
    let FirstJson(body) = body.map_err(|rejection| {
        refuse(match read_status(&rejection) {
            StatusCode::PAYLOAD_TOO_LARGE => (413, "body_too_large", "invalid body"),
            _ => invalid("invalid body"),
        })
    })?;
    let outgoing = prepare(&state, &body).map_err(refuse)?;
    let probe = send(outgoing).await.map_err(refuse)?;
    // Written with Go's string escapes, as the answer always was.
    let probe = serde_json::to_value(probe).expect("strings, lists and maps");
    Ok(json_ordered(StatusCode::OK, &probe))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_like_gin_should_bind_json() {
        assert!(decode(b"").is_none());
        assert!(decode(b"  ").is_none());
        assert!(decode(b"[]").is_none());
        assert!(decode(br#"{"method":1}"#).is_none());
        assert!(decode(br#"{"header":{"a":1}}"#).is_none());
        let r = decode(br#"{"METHOD":"get","AUTH_INDEX":"c","authIndex":"p","header":{"x":null}} trailing"#).unwrap();
        assert_eq!(r.method, "get");
        assert_eq!(r.auth_index.as_deref(), Some("c"));
        assert_eq!(r.header.unwrap(), [("x".to_owned(), String::new())]);
        assert_eq!(decode(b"null").unwrap().method, "");
        // Go applies every duplicate member: a type error anywhere fails, null keeps a
        // string, header objects merge.
        assert!(decode(br#"{"method":1,"method":"GET"}"#).is_none());
        assert_eq!(decode(br#"{"method":"GET","method":null}"#).unwrap().method, "GET");
        let merged = decode(br#"{"header":{"a":"1","b":"x"},"header":{"b":"2"}}"#).unwrap();
        assert_eq!(
            merged.header.unwrap(),
            [("a".to_owned(), "1".to_owned()), ("b".to_owned(), "2".to_owned())]
        );
        assert!(
            decode(br#"{"header":{"a":"1"},"header":null}"#)
                .unwrap()
                .header
                .is_none()
        );
        assert_eq!(
            decode(br#"{"auth_index":"x","auth_index":null}"#).unwrap().auth_index,
            None
        );
    }
}
