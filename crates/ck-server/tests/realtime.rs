//! Realtime and Live through the real router against loopback upstreams. Fake tokens only.
//!
//! Go test cases (internal/client/codex/live) whose behaviour these goldens and the unit
//! tests in ck-provider `codex_live` and ck-server `realtime` reproduce:
//! - capabilities_test.go: TestHandleHangupForwardsPinnedOAuthCall, TestHandleHangupRejectsDifferentAPIPrincipal,
//!   TestUnsupportedRealtimeCapabilitiesUseStandardError.
//! - client_secret_test.go: TestCreateClientSecretMapsStandardRealtimeModel, TestStandardRealtimeCallMapsModelAndLocation,
//!   TestClientSecretStoreRejectsExpiredToken, TestNormalizeClientSecretSessionHandlesWhitespaceNullAndRejectsArrays,
//!   TestReadClientSecretBodyRejectsOversizedSession, TestCreateClientSecretRejectsUnsupportedSessionType,
//!   TestSidebandRejectsClientSecretScopeMismatch, TestSidebandRejectsStandardPrincipalScopeMismatch,
//!   TestApplyClientSecretCallSession.
//! - live_test.go: TestHandlerRewritesLiveCallAndSchedulesOAuth, TestProxyURLForAuthPrefersCredentialOverride,
//!   TestHandlerRelaysWebRTCMediaSDP, TestHandlerClosesUnretainedMediaSession, TestHandlerClosesMediaWhenResponseWriteFails,
//!   TestHandleSidebandPinsAuthAndRelaysBidirectionally, TestHandleSidebandDialErrorDoesNotForwardNonUnauthorizedBody,
//!   TestPrepareCallRequestRewritesMultipart, TestPrepareCallRequestPreservesRawSDPWhenRelayDisabled,
//!   TestMediaRelayWrapsRawSDPForCodexBackend, TestHandlerUpdatesMediaRelayConfig, TestPrepareCallRequestRejectsInvalidMultipart,
//!   TestSessionStoreClaimsAndExpiresSessions, TestSessionStoreCloseAllReleasesMediaAndResources, TestSidebandURLShapes.
//! - media_test.go: TestPionMediaRelayBridgesAudioAndDataChannel, TestIsPublicRemoteIP.
//! - websocket_test.go: TestHandleDirectWebsocketRejectsClientSecretModelMismatch,
//!   TestHandleDirectWebsocketAppliesClientSecretSession, TestHandleDirectWebsocketRelaysStandardRealtimeFrames.
//! - internal/config/codex_live_test.go: TestCodexLiveMediaRelayConfigMigratesLegacyPrivateIPSetting.
//!
//! Not reproduced: the Home dispatch cases (no Home selection in ck-server yet), request
//! logging (TestHeadersForLoggingRedactsAttestation; no request-log writer yet),
//! TestReadLimitedBodyPreservesPayloadOnReadError, TestMediaCredentialNameUsesSafeIdentity
//! beyond the label case, and the proxied media cases (TestPionMediaRelaySelectsRemoteProxyMode,
//! TestMediaForwardingStartedLogRedactsProxyCredentials, tcp_proxy_test.go): proxied relays fail closed.
//!
//! `realtime_http_go.json` comes from tests/reference/realtime/zz_rsfix_realtime_http_test.go:
//! the real Go server (routes, access manager, realtime middleware, live handler) with an
//! executor that records the upstream request instead of sending it. Each case replays
//! here in order, against the same two servers, with a mock upstream returning Go's
//! canned response.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use ck_config::Config;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use ck_provider::credential::Credential;
use ck_server::router;
use serde_json::Value;

#[derive(Default)]
struct Mock {
    next: Option<Value>,
    seen: Vec<(Uri, HeaderMap, Bytes)>,
}

type Shared = Arc<Mutex<Mock>>;

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

fn credential(id: &str, meta: Value, attrs: &[(&str, &str)]) -> Credential {
    let mut c = Credential::from_file(
        Path::new("/fake"),
        &Path::new("/fake").join(id),
        meta.as_object().unwrap().clone(),
    )
    .unwrap();
    c.attributes = attrs
        .iter()
        .map(|(k, v)| ((*k).into(), (*v).into()))
        .collect::<BTreeMap<_, _>>();
    c
}

/// A proxy whose live upstream is a loopback mock answering with `mock.next`.
async fn proxy(credentials: Vec<Credential>, mock: Shared) -> String {
    let upstream = axum::Router::new()
        .fallback(
            |State(mock): State<Shared>, uri: Uri, headers: HeaderMap, body: Bytes| async move {
                let mut mock = mock.lock().unwrap();
                mock.seen.push((uri, headers, body));
                let Some(next) = mock.next.clone() else {
                    return (StatusCode::from_u16(599).unwrap(), "unexpected upstream call").into_response();
                };
                let mut response = (
                    StatusCode::from_u16(next["status"].as_u64().unwrap() as u16).unwrap(),
                    next["body"].as_str().unwrap_or_default().to_owned(),
                )
                    .into_response();
                response.headers_mut().remove("content-type");
                if let Some(headers) = next["headers"].as_object() {
                    for (name, values) in headers {
                        for value in values.as_array().unwrap() {
                            response.headers_mut().append(
                                name.parse::<axum::http::HeaderName>().unwrap(),
                                value.as_str().unwrap().parse().unwrap(),
                            );
                        }
                    }
                }
                response
            },
        )
        .with_state(mock);
    let upstream_url = serve(upstream).await;
    let executor = CodexExecutor::with_client(wreq::Client::new(), CodexOAuth::new(wreq::Client::new()))
        .with_live_endpoints(
            format!("{upstream_url}/backend-api/codex/realtime/calls?intent=quicksilver&architecture=avas"),
            format!("ws{}/v1", upstream_url.trim_start_matches("http")),
        );
    let rt = ck_server::realtime_test_runtime(
        Config::parse("access: {api-keys: [good-key, other-key]}").unwrap(),
        credentials,
        executor,
    )
    .await;
    serve(router(rt)).await
}

fn go_credentials() -> Vec<Credential> {
    vec![
        credential(
            "a-codex-apikey",
            serde_json::json!({"type":"codex"}),
            &[("api_key", "sk-must-not-be-used")],
        ),
        credential(
            "b-codex-oauth",
            serde_json::json!({"type":"codex","access_token":"oauth-token","account_id":"acct-1","email":"user@example.com"}),
            &[("header:X-Operator", "op-value")],
        ),
    ]
}

/// The masking the Go harness applies to random values.
fn mask(text: &str, aliases: &BTreeMap<String, String>) -> String {
    let mut text = text.to_owned();
    for (real, alias) in aliases {
        text = text.replace(real, alias);
    }
    let re = |pattern: &str, with: &str, text: &str| regex_lite(pattern, with, text);
    let text = re("ek_", "ek_<secret>", &text);
    let text = re("sess_", "sess_<id>", &text);
    // "expires_at":<digits>
    let mut out = String::new();
    let mut rest = text.as_str();
    while let Some(i) = rest.find("\"expires_at\":") {
        out.push_str(&rest[..i + 13]);
        rest = &rest[i + 13..];
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        out.push_str(if digits > 0 { "0" } else { "" });
        rest = &rest[digits..];
    }
    out.push_str(rest);
    out
}

/// Replaces `prefix` + a base64url run of Go's random length with `with`.
fn regex_lite(prefix: &str, with: &str, text: &str) -> String {
    let len = if prefix == "ek_" { 43 } else { 24 };
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find(prefix) {
        let tail = &rest[i + prefix.len()..];
        let run = tail
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        out.push_str(&rest[..i]);
        if run == len {
            out.push_str(with);
            rest = &tail[run..];
        } else {
            out.push_str(prefix);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}

/// Headers a transport adds below Go's executor capture.
const TRANSPORT_HEADERS: [&str; 4] = ["host", "user-agent", "accept-encoding", "content-length"];
/// Response headers compared with Go (CORS and framing belong to other layers).
const COMPARED: [&str; 9] = [
    "content-type",
    "location",
    "retry-after",
    "x-request-id",
    "openai-request-id",
    "cache-control",
    "upgrade",
    "set-cookie",
    "x-live-session",
];

#[tokio::test]
async fn realtime_http_matches_go() {
    let cases: Vec<Value> = serde_json::from_str(include_str!("fixtures/realtime_http_go.json")).unwrap();
    let mocks: BTreeMap<&str, Shared> = [("main", Shared::default()), ("empty", Shared::default())].into();
    let mut servers = BTreeMap::new();
    servers.insert("main", proxy(go_credentials(), mocks["main"].clone()).await);
    servers.insert("empty", proxy(vec![], mocks["empty"].clone()).await);
    let client = wreq::Client::new();
    // Masked alias -> the token this run issued.
    let mut secrets: BTreeMap<String, String> = BTreeMap::new();
    let mut failures = Vec::new();
    for case in &cases {
        let name = case["name"].as_str().unwrap();
        let server = case["server"].as_str().unwrap();
        let mock = &mocks[server];
        {
            let mut mock = mock.lock().unwrap();
            mock.next = case.get("upstream").filter(|u| !u.is_null()).cloned();
            mock.seen.clear();
        }
        let request = &case["request"];
        let method: wreq::Method = request["method"].as_str().unwrap().parse().unwrap();
        let mut builder = client.request(
            method,
            format!("{}{}", servers[server], request["path"].as_str().unwrap()),
        );
        if let Some(headers) = request["headers"].as_object() {
            for (header, values) in headers {
                for value in values.as_array().unwrap() {
                    let mut value = value.as_str().unwrap().to_owned();
                    for (alias, real) in &secrets {
                        value = value.replace(alias, real);
                    }
                    builder = builder.header(header.as_str(), value);
                }
            }
        }
        let response = builder
            .body(request["body"].as_str().unwrap_or_default().to_owned())
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response.text().await.unwrap();
        let aliases: BTreeMap<String, String> = secrets.iter().map(|(a, r)| (r.clone(), a.clone())).collect();
        if name == "secret_create" {
            // Go masks this response before it names the key; later cases use the alias.
            let token = serde_json::from_str::<Value>(&body).unwrap()["value"]
                .as_str()
                .unwrap()
                .to_owned();
            secrets.insert("ek_<secret-1>".into(), token);
        }
        let mut problems = Vec::new();
        if status != case["status"].as_u64().unwrap() as u16 {
            problems.push(format!("status {status}, Go {}", case["status"]));
        }
        let go_body = case["body"].as_str().unwrap();
        if mask(&body, &aliases) != go_body {
            problems.push(format!("body {:?}\n      Go {go_body:?}", mask(&body, &aliases)));
        }
        let go_headers = case["headers"].as_object().unwrap();
        let go_header = |name: &str| -> Vec<String> {
            go_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| {
                    v.as_array()
                        .unwrap()
                        .iter()
                        .map(|s| s.as_str().unwrap().to_owned())
                        .collect()
                })
                .unwrap_or_default()
        };
        for name in COMPARED {
            let ours: Vec<String> = headers
                .get_all(name)
                .iter()
                .map(|v| mask(v.to_str().unwrap(), &aliases))
                .collect();
            let mut want = go_header(name);
            // httptest's recorder skips net/http's sniffing; a real Go server labels a
            // non-empty body without Content-Type as text.
            if name == "content-type" && want.is_empty() && !go_body.is_empty() && status != 101 {
                want = vec!["text/plain; charset=utf-8".into()];
            }
            if ours != want {
                problems.push(format!("header {name} {ours:?}, Go {want:?}"));
            }
        }
        if headers.contains_key("x-ck-trace-id") != !go_header("x-cpa-trace-id").is_empty() {
            problems.push("X-Ck-Trace-Id presence differs".into());
        }
        let seen = std::mem::take(&mut mock.lock().unwrap().seen);
        let sent = case["sent"].as_array().unwrap();
        if seen.len() != sent.len() {
            problems.push(format!("{} upstream requests, Go {}", seen.len(), sent.len()));
        }
        for ((uri, got_headers, got_body), want) in seen.iter().zip(sent) {
            let want_url = url::Url::parse(want["url"].as_str().unwrap()).unwrap();
            let want_target = format!(
                "{}{}",
                want_url.path(),
                want_url.query().map(|q| format!("?{q}")).unwrap_or_default()
            );
            if uri.to_string() != want_target {
                problems.push(format!("upstream target {uri}, Go {want_target}"));
            }
            if mask(&String::from_utf8_lossy(got_body), &aliases) != want["body"].as_str().unwrap() {
                problems.push(format!(
                    "upstream body {:?}, Go {:?}",
                    String::from_utf8_lossy(got_body),
                    want["body"]
                ));
            }
            let want_headers = want["headers"].as_object().unwrap();
            for (name, values) in want_headers {
                let ours: Vec<&str> = got_headers
                    .get_all(name.as_str())
                    .iter()
                    .map(|v| v.to_str().unwrap())
                    .collect();
                let theirs: Vec<&str> = values.as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
                if ours != theirs {
                    problems.push(format!("upstream header {name} {ours:?}, Go {theirs:?}"));
                }
            }
            for name in got_headers.keys() {
                let known = want_headers.keys().any(|k| k.eq_ignore_ascii_case(name.as_str()));
                if !known && !TRANSPORT_HEADERS.contains(&name.as_str()) {
                    problems.push(format!("extra upstream header {name}"));
                }
            }
        }
        if !problems.is_empty() {
            failures.push(format!("{name}:\n    {}", problems.join("\n    ")));
        }
    }
    assert!(cases.len() > 50, "fixture has {} cases", cases.len());
    assert!(
        failures.is_empty(),
        "{} cases differ from Go:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

// ---------------------------------------------------------------------------------------
// WebSockets

#[path = "realtime/ws.rs"]
mod ws;
