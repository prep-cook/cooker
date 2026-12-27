// `authenticate` asks data control whether a value is a client key that is on and not past its
// time. Authentication and routing use the same request snapshot.
//! Client-key auth, matching CLIProxyAPI's config access provider
//! (internal/access/config_access/provider.go, sdk/access/manager.go).
//!
//! Candidates, in order: `Authorization` (bearer token or the raw value), `X-Goog-Api-Key`,
//! `X-Api-Key`, then the first `key` and `auth_token` query values. Comparison is on raw
//! bytes, like Go strings. The first candidate that is a configured key decides, also when that
//! key is disabled or expired. With no keys configured access is open, but only to this computer
//! unless the operator chose otherwise ([`accept_peer`]).

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Extensions, HeaderMap};
use axum::middleware::Next;
use axum::response::Response;
use ck_config::Config;
use ck_data_control::{Denied, Full, KeyRecord, View};
use ck_provider::exec::Caller;

use super::listener;
use crate::runtime::state::Runtime;

/// Go `AuthMiddleware` over the config access provider: open without client keys, else
/// one of them must match. A matched caller carries the provider name Go records.
pub async fn require_client_key(State(rt): State<Arc<Runtime>>, mut req: Request, next: Next) -> Response {
    let snapshot = rt.routing_snapshot();
    let caller = accept_peer(snapshot.view.config(), peer(req.extensions()))
        .and_then(|()| client_caller(&snapshot.view, req.headers(), req.uri().query().unwrap_or_default()));
    let caller = match caller {
        Ok(caller) => caller,
        Err(message) => return crate::http::errors::local(&req, 401, message),
    };
    req.extensions_mut().insert(caller);
    req.extensions_mut().insert(snapshot);
    next.run(req).await
}

/// The address the request came from, as the listener noted it.
pub(crate) fn peer(extensions: &Extensions) -> Option<SocketAddr> {
    extensions.get::<ConnectInfo<SocketAddr>>().map(|peer| peer.0)
}

/// Refuses a caller on another computer, with the 401 message, while `config` would start on
/// loopback: it has no client key and no written host. The socket keeps the address of the
/// start, so removing the last key would otherwise open it to everyone.
pub(crate) fn accept_peer(config: &Config, peer: Option<SocketAddr>) -> Result<(), &'static str> {
    // The dual-stack socket reports an IPv4 peer as an IPv6 address.
    let remote = peer.is_some_and(|peer| !peer.ip().to_canonical().is_loopback());
    if remote && config.open_access() && listener::host(config) != config.host {
        return Err("No client key is set, so only this computer is accepted");
    }
    Ok(())
}

/// The record that the key value `key` opens now, or the 401 message. A turn on an open socket
/// gives the socket's `peer`; [`require_client_key`] has checked an HTTP request's.
pub(crate) fn record<'a>(view: &'a View, peer: Option<SocketAddr>, key: &[u8]) -> Result<KeyRecord<'a>, &'static str> {
    accept_peer(view.config(), peer)?;
    view.resolve(key).map_err(refusal)
}

/// Go `configaccess` provider name, recorded on callers a client key admitted.
pub(crate) const CONFIG_PROVIDER: &str = "config-inline";

/// The caller the configured client keys admit: an anonymous one without keys, else
/// the matching key with [`CONFIG_PROVIDER`]; the 401 message otherwise.
pub(crate) fn client_caller(view: &View, headers: &HeaderMap, query: &str) -> Result<Caller, &'static str> {
    let check = |value: &[u8]| view.resolve(value).map(|_| ());
    let keys: Option<KeyCheck<'_>> = view.requires_key().then_some(&check);
    let caller = authenticate(keys, headers, query)?;
    Ok(if keys.is_none() {
        caller
    } else {
        Caller {
            provider: CONFIG_PROVIDER.to_owned(),
            ..caller
        }
    })
}

/// Whether a presented value is a client key that opens the server.
pub(crate) type KeyCheck<'a> = &'a dyn Fn(&[u8]) -> Result<(), Denied>;

/// The 401 message of a value that opens nothing.
pub(crate) fn refusal(denied: Denied) -> &'static str {
    match denied {
        Denied::Unknown => "Invalid API key",
        Denied::Disabled => "API key is disabled",
        Denied::Expired => "API key has expired",
    }
}

/// The 403 message of a model the client key may not use.
pub(crate) fn model_refusal(model: &str) -> String {
    format!("API key may not use model {model}")
}

/// The 429 message of a client key without a free place, and after how many seconds one is free
/// where that is known.
pub(crate) fn full(full: Full) -> (&'static str, Option<u64>) {
    match full {
        Full::AtOnce => ("API key has too many requests at once", None),
        Full::Minute { wait } => (
            "API key has too many requests per minute",
            Some((wait.as_secs() + u64::from(wait.subsec_nanos() > 0)).max(1)),
        ),
    }
}

/// `keys` is `None` when no client key is configured (access is open), else the check of a
/// presented value.
pub(crate) fn authenticate(
    keys: Option<KeyCheck<'_>>,
    headers: &HeaderMap,
    query: &str,
) -> Result<Caller, &'static str> {
    let Some(check) = keys else {
        return Ok(Caller {
            principal: String::new(),
            source: "",
            provider: String::new(),
        });
    };
    let header = |name: &str| headers.get(name).map(|v| v.as_bytes()).unwrap_or_default();
    let authorization = header("authorization");
    let query_key = query_get(query, "key").unwrap_or_default();
    let query_token = query_get(query, "auth_token").unwrap_or_default();
    let bearer = bearer(authorization);
    let candidates: [(&[u8], &'static str); 5] = [
        (bearer, "authorization"),
        (header("x-goog-api-key"), "x-goog-api-key"),
        (header("x-api-key"), "x-api-key"),
        (&query_key, "query-key"),
        (&query_token, "query-auth-token"),
    ];
    // "Missing" is judged on the raw values, so `Authorization: Bearer ` is invalid, not missing.
    if authorization.is_empty() && candidates[1..].iter().all(|(v, _)| v.is_empty()) {
        return Err("Missing API key");
    }
    for (value, source) in candidates.into_iter().filter(|(value, _)| !value.is_empty()) {
        // A configured key is text.
        let Ok(principal) = std::str::from_utf8(value) else {
            continue;
        };
        match check(value) {
            Err(Denied::Unknown) => {}
            Err(denied) => return Err(refusal(denied)),
            Ok(()) => {
                return Ok(Caller {
                    principal: principal.to_owned(),
                    source,
                    provider: String::new(),
                });
            }
        }
    }
    Err(refusal(Denied::Unknown))
}

/// Go's extractBearerToken: "Bearer x" yields "x"; anything else is used verbatim.
fn bearer(header: &[u8]) -> &[u8] {
    match header.iter().position(|&b| b == b' ') {
        Some(i) if header[..i].eq_ignore_ascii_case(b"bearer") => header[i + 1..].trim_ascii(),
        _ => header,
    }
}

/// `url.ParseQuery(q).Get(name)`: the first value whose decoded name matches. Pairs with
/// a `;` or a malformed escape in the name or value are skipped, as Go does.
pub(crate) fn query_get(query: &str, name: &str) -> Option<Vec<u8>> {
    query_pairs(query).find_map(|(k, v)| (k == name.as_bytes()).then_some(v))
}

fn query_pairs(query: &str) -> impl Iterator<Item = (Vec<u8>, Vec<u8>)> {
    query
        .split('&')
        .filter(|p| !p.is_empty() && !p.contains(';'))
        .filter_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            Some((unescape(k)?, unescape(v)?))
        })
}

/// The first `alt` wins even when empty. Only use the first `$alt` if no `alt` follows.
pub(crate) fn query_alt(query: &str) -> Option<Vec<u8>> {
    let mut fallback = None;
    for (key, value) in query_pairs(query) {
        match key.as_slice() {
            b"alt" => return Some(value),
            b"$alt" if fallback.is_none() => fallback = Some(value),
            _ => {}
        }
    }
    fallback
}

/// The error `url.ParseQuery(query)` returns, if any: a `;` in any pair outranks the
/// first malformed escape, and more than 10,000 pairs fail before parsing.
pub(crate) fn query_error(query: &[u8]) -> Option<String> {
    if query.iter().filter(|&&b| b == b'&').count() >= 10_000 {
        return Some("number of URL query parameters exceeded limit".into());
    }
    let mut err = None;
    for pair in query.split(|&b| b == b'&') {
        if pair.contains(&b';') {
            return Some("invalid semicolon separator in query".into());
        }
        if err.is_none() {
            let (key, value) = match pair.iter().position(|&b| b == b'=') {
                Some(i) => (&pair[..i], &pair[i + 1..]),
                None => (pair, &[][..]),
            };
            err = escape_error(key).or_else(|| escape_error(value));
        }
    }
    err
}

/// Go's `url.EscapeError` for the first `%` without two hex digits: up to three bytes
/// from it, quoted.
fn escape_error(s: &[u8]) -> Option<String> {
    let hex = |i: usize| s.get(i + 1..i + 3).is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit));
    let i = (0..s.len()).find(|&i| s[i] == b'%' && !hex(i))?;
    let end = s.len().min(i + 3);
    Some(format!("invalid URL escape {}", ck_provider::gostr::quote(&s[i..end])))
}

/// Go's QueryUnescape: `+` is a space, `%XX` must be two hex digits, any bytes allowed.
pub(crate) fn unescape(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
                out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth_with(keys: &[&str], query: &str, headers: &[(&'static str, &str)]) -> Result<Caller, &'static str> {
        let mut map = HeaderMap::new();
        for (k, v) in headers {
            map.insert(*k, v.parse().unwrap());
        }
        let check = |value: &[u8]| {
            let known = keys.iter().any(|k| k.as_bytes() == value);
            known.then_some(()).ok_or(Denied::Unknown)
        };
        let keys: Option<KeyCheck<'_>> = (!keys.is_empty()).then_some(&check);
        authenticate(keys, &map, query)
    }

    fn auth(query: &str, headers: &[(&'static str, &str)]) -> Result<Caller, &'static str> {
        auth_with(&["good"], query, headers)
    }

    /// Go `AuthMiddleware` over the config provider: open without keys (no provider
    /// recorded), a matching key admits as [`CONFIG_PROVIDER`], anything else is gin's 401.
    #[tokio::test]
    async fn client_keys_record_the_config_provider_and_refuse_with_401() {
        use tower::ServiceExt as _;
        let entry = "api-keys: {openai-compatibility: [{base-url: http://127.0.0.1:1, keys: [{api-key: k}], models: [{name: m}]}]}\n";
        let call = |keys: &'static str, key: Option<&'static str>| async move {
            let rt = crate::testing::runtime(&format!("{keys}{entry}")).await;
            let app = axum::Router::new()
                .route(
                    "/",
                    axum::routing::get(
                        |axum::Extension(caller): axum::Extension<Caller>| async move { caller.provider },
                    ),
                )
                .layer(axum::middleware::from_fn_with_state(rt, require_client_key));
            let mut request = axum::http::Request::builder().uri("/");
            if let Some(key) = key {
                request = request.header("authorization", format!("Bearer {key}"));
            }
            let response = app
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            let status = response.status().as_u16();
            let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
            (status, String::from_utf8_lossy(&body).into_owned())
        };
        assert_eq!(call("", None).await, (200, String::new()));
        assert_eq!(
            call("access: {api-keys: [good]}\n", Some("good")).await,
            (200, CONFIG_PROVIDER.to_owned())
        );
        let (status, body) = call("access: {api-keys: [good]}\n", Some("bad")).await;
        assert_eq!((status, body.contains("Invalid API key")), (401, true), "{body}");
    }

    const LOCAL_ONLY: &str = "only this computer is accepted";

    /// Installs `text` in the running `rt`.
    fn publish(rt: &Runtime, text: &str) {
        let mut config = Config::parse(text).unwrap();
        config.auth_dir = rt.config().auth_dir.clone();
        assert!(rt.publish_config(config));
    }

    /// What `app` answers `method path` from `peer` with the key `key`.
    async fn ask(app: &axum::Router, peer: &str, (method, path): (&str, &str), key: &str) -> (u16, String) {
        use tower::ServiceExt as _;
        let peer: std::net::IpAddr = peer.parse().unwrap();
        let session = r#"{"session":{"type":"realtime","model":"gpt-realtime"}}"#;
        let request = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", format!("Bearer {key}"))
            .extension(ConnectInfo(SocketAddr::from((peer, 1))))
            .body(axum::body::Body::from(session))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let status = response.status().as_u16();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&body).into_owned())
    }

    const MODELS: (&str, &str) = ("GET", "/v1/models");
    const EPHEMERAL: (&str, &str) = ("POST", "/v1/realtime/client_secrets");

    #[tokio::test]
    async fn without_its_last_key_a_running_server_accepts_this_computer_only() {
        const KEYED: &str = "access: {api-keys: [good]}\n";
        let rt = crate::testing::runtime(KEYED).await;
        let app = crate::routes::router(rt.clone());
        let remotes = ["192.0.2.7", "::ffff:192.0.2.7", "2001:db8::7"];
        assert_eq!(ask(&app, remotes[0], MODELS, "good").await.0, 200);
        publish(&rt, "");
        for peer in remotes {
            for route in [MODELS, EPHEMERAL, ("GET", "/v1/live/call")] {
                let (status, body) = ask(&app, peer, route, "good").await;
                assert_eq!(
                    (status, body.contains(LOCAL_ONLY)),
                    (401, true),
                    "{peer} {route:?} {body}"
                );
            }
        }
        for peer in ["127.0.0.1", "::ffff:127.0.0.1", "::1"] {
            assert_eq!(ask(&app, peer, MODELS, "good").await.0, 200, "{peer}");
        }
        publish(&rt, KEYED);
        assert_eq!(ask(&app, remotes[0], MODELS, "good").await.0, 200);
        for host in ["''", "0.0.0.0"] {
            publish(&rt, &format!("server: {{host: {host}}}\n"));
            assert_eq!(ask(&app, remotes[0], MODELS, "").await.0, 200, "{host}");
        }
    }

    /// An ephemeral key made under open access names no client key.
    #[tokio::test]
    async fn an_ephemeral_key_of_an_open_server_works_on_this_computer_only() {
        let app = crate::routes::router(crate::testing::runtime("").await);
        let (status, issued) = ask(&app, "127.0.0.1", EPHEMERAL, "").await;
        assert_eq!(status, 200, "{issued}");
        let issued: serde_json::Value = serde_json::from_str(&issued).unwrap();
        let key = issued["value"].as_str().unwrap();
        let (status, body) = ask(&app, "192.0.2.7", ("GET", "/v1/realtime"), key).await;
        assert_eq!((status, body.contains(LOCAL_ONLY)), (401, true), "{body}");
        let (status, body) = ask(&app, "127.0.0.1", ("GET", "/v1/realtime"), key).await;
        assert_ne!(status, 401, "{body}");
    }

    #[test]
    fn query_matches_go_parse_query() {
        let get = |q, n| query_get(q, n).map(|v| String::from_utf8(v).unwrap());
        assert_eq!(
            get("key=wrong&key=good", "key").as_deref(),
            Some("wrong"),
            "first value wins"
        );
        assert_eq!(get("%6bey=good", "key").as_deref(), Some("good"), "names are decoded");
        assert_eq!(
            get("key=%zz&key=good", "key").as_deref(),
            Some("good"),
            "malformed pair skipped"
        );
        assert_eq!(
            get("key=a;b&key=good", "key").as_deref(),
            Some("good"),
            "semicolon pair skipped"
        );
        assert_eq!(get("key=a+b%2Bc", "key").as_deref(), Some("a b+c"));
        assert_eq!(get("key", "key").as_deref(), Some(""));
        assert_eq!(
            query_get("key=%FF&key=good", "key"),
            Some(vec![0xFF]),
            "invalid UTF-8 still wins first"
        );
    }

    #[test]
    fn candidates_and_errors_match_go() {
        assert_eq!(auth("key=wrong&key=good", &[]), Err("Invalid API key"));
        assert_eq!(auth("key=%FF&key=good", &[]), Err("Invalid API key"));
        assert_eq!(auth("%6bey=good", &[]).unwrap().source, "query-key");
        assert_eq!(auth("", &[]), Err("Missing API key"));
        assert_eq!(auth("", &[("authorization", "Bearer ")]), Err("Invalid API key"));
        assert_eq!(auth("", &[("authorization", "good")]).unwrap().source, "authorization");
        let caller = auth("", &[("x-api-key", "nope"), ("x-goog-api-key", "good")]).unwrap();
        assert_eq!((caller.principal.as_str(), caller.source), ("good", "x-goog-api-key"));
        assert_eq!(auth_with(&[], "", &[]).unwrap().principal, "", "no keys means open");
    }

    /// Every place a client can send its key in.
    fn places(key: &str) -> [(HeaderMap, String); 5] {
        let header = |name: &'static str, value: String| {
            let headers = HeaderMap::from_iter([(name.parse().unwrap(), value.parse().unwrap())]);
            (headers, String::new())
        };
        [
            header("authorization", format!("Bearer {key}")),
            header("x-goog-api-key", key.to_owned()),
            header("x-api-key", key.to_owned()),
            (HeaderMap::new(), format!("key={key}")),
            (HeaderMap::new(), format!("auth_token={key}")),
        ]
    }

    #[tokio::test]
    async fn a_disabled_or_expired_key_is_refused_wherever_it_is_sent() {
        let rt = crate::testing::runtime(
            "access:\n  api-keys:\n    - {key: fake-off, disabled: true, expires-at: '2020-01-01T00:00:00Z'}\n    \
             - {key: fake-old, expires-at: '2020-01-01T00:00:00Z'}\n    \
             - {key: fake-good, disabled: false, expires-at: '2999-01-01T00:00:00Z'}\n",
        )
        .await;
        let view = rt.routing_snapshot().view;
        for (key, answer) in [
            ("fake-good", None),
            ("fake-off", Some("API key is disabled")),
            ("fake-old", Some("API key has expired")),
            ("fake-other", Some("Invalid API key")),
        ] {
            for (headers, query) in places(key) {
                let caller = client_caller(&view, &headers, &query);
                assert_eq!(caller.err(), answer, "{key} {headers:?} {query}");
            }
        }
        // The key that was found first decides; a good one in a later place does not help it.
        let (headers, _) = &places("fake-off")[0];
        assert_eq!(
            client_caller(&view, headers, "key=fake-good").err(),
            Some("API key is disabled")
        );
        let (headers, _) = &places("fake-other")[0];
        assert!(client_caller(&view, headers, "key=fake-good").is_ok());
    }

    #[tokio::test]
    async fn a_server_whose_keys_are_all_off_is_not_open() {
        for keys in [
            "{key: fake-off, disabled: true}",
            "{key: fake-old, expires-at: '2020-01-01T00:00:00Z'}",
        ] {
            let rt = crate::testing::runtime(&format!("access: {{api-keys: [{keys}]}}\n")).await;
            let view = rt.routing_snapshot().view;
            let answer = |headers: &HeaderMap| client_caller(&view, headers, "").err();
            assert_eq!(answer(&HeaderMap::new()), Some("Missing API key"));
            assert_eq!(answer(&places("fake-other")[0].0), Some("Invalid API key"));
        }
    }

    /// Two known keys in different candidates select the earlier candidate's
    /// record (Authorization, x-goog-api-key, x-api-key, then the query).
    #[test]
    fn the_earlier_candidate_wins() {
        let keys = ["a", "b", "c", "d"];
        let order = |headers: &[(&'static str, &str)], query| auth_with(&keys, query, headers).unwrap().principal;
        assert_eq!(
            order(&[("authorization", "Bearer d"), ("x-api-key", "a")], "key=b"),
            "d"
        );
        assert_eq!(order(&[("x-api-key", "c"), ("x-goog-api-key", "b")], "key=a"), "b");
        assert_eq!(order(&[("x-api-key", "c")], "key=a"), "c");
        assert_eq!(order(&[], "auth_token=b&key=a"), "a");
    }

    #[test]
    fn replacement_char_key_does_not_match_raw_ff() {
        assert_eq!(auth_with(&["a\u{FFFD}"], "key=a%FF", &[]), Err("Invalid API key"));
        assert_eq!(
            auth_with(&["a\u{FFFD}"], "key=a%EF%BF%BD", &[]).unwrap().principal,
            "a\u{FFFD}"
        );
    }
}
