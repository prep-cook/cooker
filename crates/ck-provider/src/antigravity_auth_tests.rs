//! Antigravity auth against `tests/fixtures/antigravity_go.json`: Go's
//! `CompleteAntigravityOAuth`, `PrepareRequestAuth` and `Refresh` answered by scripted
//! replies. The Rust calls go to one local TLS server that
//! every Google host resolves to. The fixture checks the recorded wire requests and
//! outcomes, except preparation no longer retries a permanent project lookup failure.
//!
//! Go's internal/auth/antigravity auth_test.go cases are among them, with the same
//! requests and outcomes: TestFetchProjectIDFromLoadCodeAssist is `complete_basic` (the
//! loadCodeAssist request and its project), TestFetchProjectIDFallsBackToDailyOnboardUser
//! is `complete_onboard_default_tier` (onboardUser on the daily endpoint with the default
//! tier), and TestFetchProjectIDUpstreamForbiddenReturnsStatus403 is
//! `prepare_project_denied` (a 403 status error).
//!
//! So are the sdk/auth antigravity_headless_test.go cases on the login helpers:
//! TestAntigravityConstantsAndURLBuilder is the `auth_urls` cases (state, a custom
//! redirect, the code/offline/consent/cloud-platform query and the blank-redirect
//! fallback to http://localhost:51121/oauth-callback), TestExchangeAntigravityCode,
//! TestFetchAntigravityUserInfo, TestBuildAntigravityAuth and TestCompleteAntigravityOAuth
//! are `complete_basic` (the code exchange, userinfo and the saved record), and the
//! version tests' user agents cover TestAntigravityUserAgent.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::*;
use crate::proxy::Hooks;

/// Recorded at 6fecc6e, whose fallback client version 8fb633c9 raised to 2.23.0.
fn fixture() -> Value {
    let raw = include_str!("../tests/fixtures/antigravity_go.json");
    serde_json::from_str(&raw.replace("2.9.1", crate::antigravity_version::FALLBACK_VERSION)).unwrap()
}

/// The test CA and `*.googleapis.com` leaf recorded with the Vertex goldens.
fn tls() -> Value {
    let vertex: Value = serde_json::from_str(include_str!("../tests/fixtures/vertex_go.json")).unwrap();
    vertex["tls"].clone()
}

const HOSTS: [&str; 4] = [
    "oauth2.googleapis.com",
    "www.googleapis.com",
    "cloudcode-pa.googleapis.com",
    "daily-cloudcode-pa.googleapis.com",
];

/// A TLS server answering `replies` in order (599 when they run out) on keep-alive
/// connections, recording each raw request.
struct Mock {
    addr: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<String>>>,
}

enum Reply {
    Http(u16, String),
    Disconnect(&'static str),
}

impl Mock {
    async fn start(replies: Vec<(u16, String)>) -> Self {
        Self::scripted(
            replies
                .into_iter()
                .map(|(status, body)| Reply::Http(status, body))
                .collect(),
        )
        .await
    }

    async fn scripted(replies: Vec<Reply>) -> Self {
        let tls = tls();
        let cert = btls::x509::X509::from_pem(tls["leaf_pem"].as_str().unwrap().as_bytes()).unwrap();
        let key = btls::pkey::PKey::private_key_from_pem(tls["leaf_key_pem"].as_str().unwrap().as_bytes()).unwrap();
        let mut builder = btls::ssl::SslAcceptor::mozilla_intermediate_v5(btls::ssl::SslMethod::tls()).unwrap();
        builder.set_certificate(&cert).unwrap();
        builder.set_private_key(&key).unwrap();
        let acceptor = Arc::new(builder.build());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from(replies)));
        let log = requests.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (acceptor, log, replies) = (acceptor.clone(), log.clone(), replies.clone());
                tokio::spawn(async move {
                    let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
                    let mut stream = tokio_btls::SslStream::new(ssl, socket).unwrap();
                    if std::pin::Pin::new(&mut stream).accept().await.is_err() {
                        return;
                    }
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut raw = String::new();
                        let mut length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                                return;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                length = v.trim().parse().unwrap_or(0);
                            }
                            raw.push_str(&line);
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).await.unwrap();
                        raw.push_str(&String::from_utf8_lossy(&body));
                        log.lock().unwrap().push(raw);
                        let reply = replies.lock().unwrap().pop_front();
                        let (status, body) = match reply {
                            Some(Reply::Http(status, body)) => (status, body),
                            Some(Reply::Disconnect(partial)) => {
                                let _ = reader.get_mut().write_all(partial.as_bytes()).await;
                                let _ = reader.get_mut().shutdown().await;
                                return;
                            }
                            None => (599, "unscripted".into()),
                        };
                        let reply = format!(
                            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if reader.get_mut().write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        Self { addr, requests }
    }

    fn clients(&self) -> GoClients {
        let ca = tls()["ca_pem"].as_str().unwrap().to_owned();
        let trust = wreq::tls::trust::CertStore::from_pem_certs([ca.as_bytes()]).unwrap();
        GoClients::new(Hooks {
            trust: Some(trust),
            resolve: HOSTS.iter().map(|h| ((*h).to_owned(), self.addr)).collect(),
        })
        .http1_only()
    }
}

/// A wire request matches what Go handed its transport: method, target, Host, body,
/// and the header map plus only what a transport adds.
fn check_request(name: &str, wire: &str, go: &Value) {
    let (head, body) = wire.split_once("\r\n\r\n").unwrap();
    let mut lines = head.lines();
    let mut request_line = lines.next().unwrap().split(' ');
    let (method, target) = (request_line.next().unwrap(), request_line.next().unwrap());
    let url = url::Url::parse(go["url"].as_str().unwrap()).unwrap();
    let want_target = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    assert_eq!(
        (method, target),
        (go["method"].as_str().unwrap(), want_target.as_str()),
        "{name}"
    );
    assert_eq!(body, go["body"].as_str().unwrap(), "{name}: body");
    let wire_headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(": "))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
        .collect();
    let host = wire_headers.iter().find(|(n, _)| n == "host").map(|(_, v)| v.as_str());
    assert_eq!(host, url.host_str(), "{name}: host");
    let go_headers: Vec<(String, String)> = go["headers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h[0].as_str().unwrap().to_ascii_lowercase(),
                h[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for header in &go_headers {
        assert!(wire_headers.contains(header), "{name}: Go sent {header:?}");
    }
    for (n, v) in &wire_headers {
        let from_go = go_headers.iter().any(|(gn, gv)| gn == n && gv == v);
        assert!(
            from_go || matches!(n.as_str(), "host" | "user-agent" | "accept-encoding" | "content-length"),
            "{name}: extra {n}: {v}"
        );
    }
}

/// Go's recorded metadata view: clock fields as placeholders.
fn stable(metadata: &Map<String, Value>) -> Value {
    Value::Object(
        metadata
            .iter()
            .map(|(k, v)| {
                let v = if k == "timestamp" || k == "expired" {
                    json!("<clock>")
                } else {
                    v.clone()
                };
                (k.clone(), v)
            })
            .collect(),
    )
}

fn credential(case: &Value) -> Credential {
    let mut metadata = case["metadata"].as_object().unwrap().clone();
    let at =
        |delta: chrono::TimeDelta| (chrono::Local::now() + delta).to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    match metadata.get("expired").and_then(Value::as_str) {
        Some("FAR") => metadata.insert("expired".into(), json!(at(chrono::TimeDelta::hours(24)))),
        Some("PAST") => metadata.insert("expired".into(), json!(at(-chrono::TimeDelta::hours(1)))),
        _ => None,
    };
    let mut c =
        crate::credentials::from_document(Path::new("/fixture"), Path::new("/fixture/antigravity.json"), metadata)
            .unwrap()
            .unwrap();
    // Never an environment proxy: the Google hosts resolve to the local mock.
    c.attributes.insert("proxy_url".into(), "direct".into());
    c
}

/// Go's error text for `case`, with the token endpoint's body withheld: only its OAuth
/// error code (or Google API error status) is kept.
fn go_error(case: &Value) -> Option<String> {
    let go = case["error"].as_str()?;
    let token_reply = |status: u16| {
        case["replies"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["status"].as_u64() == Some(u64::from(status)))
            .and_then(|r| r["body"].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let code = |body: &str| {
        let error = gj::get(body.as_bytes(), "error");
        if error.kind == gj::Kind::String {
            error.str().into_owned()
        } else {
            error.get("status").str().into_owned()
        }
    };
    const EXCHANGE: &str = "antigravity: token exchange failed: antigravity token exchange: request failed: status ";
    if let Some(rest) = go.strip_prefix(EXCHANGE)
        && let Some((status, body)) = rest.split_once(": ")
    {
        let code = code(body);
        let suffix = if code.is_empty() {
            String::new()
        } else {
            format!(": {code}")
        };
        return Some(format!("{EXCHANGE}{status}{suffix}"));
    }
    // A failed refresh grant: Go's error is the body itself.
    if let Some(status) = case["status"].as_u64().map(|s| s as u16)
        && case["op"] != "complete"
        && go == token_reply(status)
        && !go.is_empty()
    {
        let code = code(go);
        let suffix = if code.is_empty() {
            String::new()
        } else {
            format!(": {code}")
        };
        return Some(format!("token refresh failed with status {status}{suffix}"));
    }
    Some(go.to_owned())
}

/// A login's code exchange: the file and metadata it makes, or Go's error.
async fn check_complete(case: &Value, name: &str, clients: &GoClients) {
    let oauth = OAuth::new(clients.get(&Proxy::Direct)).with_poll_delay(Duration::ZERO);
    let got = complete(
        &oauth,
        "4/fake-code",
        "http://localhost:51121/oauth-callback",
        Utc::now(),
    )
    .await;
    match go_error(case) {
        Some(error) => assert_eq!(got.map(|_| ()).map_err(|e| e.message), Err(error), "{name}"),
        None => {
            let (file, metadata) = got.unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(file, case["file_name"].as_str().unwrap(), "{name}: file");
            assert_eq!(stable(&metadata), case["result"], "{name}: metadata");
        }
    }
}

#[tokio::test]
async fn auth_matches_go() {
    let fixture = fixture();
    let cases = fixture["auth"].as_array().unwrap();
    assert!(cases.len() >= 30);
    let cfg = Config::parse("{}\n").unwrap();
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let replies = case["replies"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| {
                (
                    r["status"].as_u64().unwrap() as u16,
                    r["body"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        let mock = Mock::start(replies).await;
        let clients = mock.clients();
        match case["op"].as_str().unwrap() {
            "complete" => check_complete(case, name, &clients).await,
            op => {
                let credential = credential(case);
                if case["unchanged"] == true {
                    assert!(!must_prepare(&credential), "{name}: Go prepares nothing");
                } else {
                    assert!(op == "refresh" || must_prepare(&credential), "{name}");
                    let got = prepare(&clients, &credential, &cfg).await;
                    match go_error(case) {
                        Some(error) => {
                            let e = got.err().unwrap_or_else(|| panic!("{name}: no error"));
                            assert_eq!(String::from_utf8_lossy(&e.body), error, "{name}: error");
                            // Every failure to prepare a credential is the credential's, whatever
                            // the status: routes that hide local detail hide this text.
                            assert_eq!(e.scope, crate::exec::FailureScope::Credential, "{name}: scope");
                            if let Some(status) = case["status"].as_u64() {
                                assert_eq!(u64::from(e.status), status, "{name}: status");
                            }
                            assert_eq!(
                                e.retry_after.map(|d| d.as_secs_f64()),
                                case["retry_after"].as_f64(),
                                "{name}: retry"
                            );
                        }
                        None => {
                            let patch = got.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                            let mut metadata = credential.metadata.clone();
                            patch.apply(&mut metadata);
                            assert_eq!(stable(&metadata), case["result"], "{name}: metadata");
                        }
                    }
                }
            }
        }
        let wire = mock.requests.lock().unwrap().clone();
        // Go marshals an empty request list as null.
        let go = case["requests"].as_array().cloned().unwrap_or_default();
        assert_eq!(wire.len(), go.len(), "{name}: requests {wire:#?}");
        for (wire, go) in wire.iter().zip(&go) {
            check_request(name, wire, go);
        }
    }
}

async fn prepare_with_first_lookup(reply: Reply) -> (Result<MetadataPatch, ExecError>, usize) {
    let mock = Mock::scripted(vec![
        Reply::Http(200, r#"{"access_token":"new","expires_in":3600}"#.into()),
        reply,
        Reply::Http(200, r#"{"project":"proj-retried"}"#.into()),
    ])
    .await;
    let credential = credential(&json!({
        "metadata": {"access_token": "old", "expired": "PAST", "refresh_token": "fake-refresh", "type": "antigravity"}
    }));
    let cfg = Config::parse("{}\n").unwrap();
    let result = prepare(&mock.clients(), &credential, &cfg).await;
    let requests = mock.requests.lock().unwrap().len();
    (result, requests)
}

async fn check_project_lookup_retry(partial: &'static str) {
    let (result, requests) = prepare_with_first_lookup(Reply::Disconnect(partial)).await;
    assert_eq!(result.unwrap().set["project_id"], "proj-retried");
    assert_eq!(requests, 3);
}

#[tokio::test]
async fn prepare_retries_project_lookup_after_send_failure() {
    check_project_lookup_retry("").await;
}

#[tokio::test]
async fn prepare_retries_project_lookup_after_body_read_failure() {
    check_project_lookup_retry("HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{").await;
}

#[tokio::test]
async fn prepare_does_not_retry_project_lookup_after_decode_failure() {
    let (result, requests) = prepare_with_first_lookup(Reply::Http(200, "{".into())).await;
    let error = result.unwrap_err();
    assert_eq!(error.status, 400);
    assert!(
        error
            .body
            .starts_with(b"antigravity auth missing project_id: decode response:")
    );
    assert_eq!(requests, 2);
}

/// `BuildAntigravityAuthURL` as Go built it.
#[test]
fn auth_url_matches_go() {
    let fixture = fixture();
    let urls = fixture["auth_urls"].as_object().unwrap();
    assert!(urls.len() >= 3);
    for (input, want) in urls {
        let (state, redirect) = input.split_once('|').unwrap();
        assert_eq!(auth_url(state, redirect), want.as_str().unwrap(), "{input}");
    }
    assert_eq!(credential_file_name(" a@b.c "), "antigravity-a@b.c.json");
    assert_eq!(credential_file_name(""), "antigravity.json");
    assert_eq!(credential_file_name("x/..\\../n@h"), "antigravity-x_.._.._n@h.json");
}

/// Only a callback with the login's state reaches it; the others get the error page.
#[tokio::test]
async fn callback_listener_waits_for_the_logins_state() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/oauth-callback", listener.local_addr().unwrap());
    let (tx, mut callbacks) = tokio::sync::mpsc::channel(1);
    let server = tokio::spawn(login::serve_callbacks(listener, "right".into(), tx));
    let client = wreq::Client::builder().no_proxy().build().unwrap();
    for query in ["error=x", "error=x&state=wrong", "code=c&state=wrong", "code=c"] {
        let answer = client.get(format!("{base}?{query}")).send().await.unwrap();
        assert!(answer.text().await.unwrap().contains("Login failed"), "{query}");
    }
    assert!(callbacks.try_recv().is_err());
    let request = client.get(format!("{base}?error=denied&state=right"));
    request.send().await.unwrap();
    assert_eq!(callbacks.recv().await.unwrap().error, "denied");
    server.abort();
}

/// A sign-in answer is read up to the error-body limit, so no answer fills the memory.
#[tokio::test]
async fn an_oversized_token_answer_is_cut() {
    let padding = "x".repeat(proxy::MAX_ERROR_BODY);
    let reply = format!(r#"{{"access_token":"a","padding":"{padding}"}}"#);
    let mock = Mock::start(vec![(200, reply)]).await;
    let oauth = OAuth::new(mock.clients().get(&Proxy::Direct));
    let error = oauth
        .exchange_code("4/fake-code", "http://localhost:51121/oauth-callback")
        .await
        .unwrap_err();
    assert!(
        error
            .message
            .starts_with("antigravity token exchange: decode response:"),
        "{}",
        error.message
    );
}

#[test]
fn hide_follows_go_bytes() {
    assert_eq!(hide("proj-123456"), "proj...3456");
    assert_eq!(hide("abcdef"), "ab...ef");
    assert_eq!(hide("abc"), "a...c");
    assert_eq!(hide("ab"), "ab");
}

/// The wording of a message, an entry that does not parse, is negative or is longer than
/// any quota window, and several delays in one answer: the longest believable one wins.
#[test]
fn retry_delays_of_messages_and_details() {
    let cases: [(&str, Option<u64>); 18] = [
        (
            r#"{"error":{"message":"You have exhausted your capacity on this model. Your quota will reset after 1h43m56s."}}"#,
            Some(6_236_000),
        ),
        (r#"{"error":{"message":"Please retry after 4s."}}"#, Some(4_000)),
        (r#"{"error":{"message":"Retry AFTER 2M."}}"#, Some(120_000)),
        (r#"{"error":{"message":"Resets in 1h19m6s."}}"#, Some(4_746_000)),
        (r#"{"error":{"message":"retry after 500ms"}}"#, Some(500)),
        (
            r#"{"error":{"message":"retry after 99999999999999999999s or after 3m"}}"#,
            Some(180_000),
        ),
        (r#"{"error":{"message":"after the break, after 5m"}}"#, Some(300_000)),
        (r#"{"error":{"message":"after 0s"}}"#, Some(0)),
        (r#"{"error":{"message":"after 169h"}}"#, Some(608_400_000)),
        (r#"{"error":{"message":"after 169h1s"}}"#, None),
        (
            r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"1.5s"}],"message":"after 9s"}}"#,
            Some(9_000),
        ),
        (
            r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"bogus"}],"message":"after 9s"}}"#,
            Some(9_000),
        ),
        (
            r#"{"error":{"details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"-3s"},{"@type":"type.googleapis.com/google.rpc.ErrorInfo","metadata":{"quotaResetDelay":"bad"}}]}}"#,
            None,
        ),
        (r#"{"error":{"message":"Resets in 120mgarbage"}}"#, None),
        (r#"{"error":{"message":"Resets in 1h19m6"}}"#, None),
        (r#"{"error":{"message":"retry after 5s.later"}}"#, None),
        (r#"{"error":{"message":"(retry after 5s)"}}"#, Some(5_000)),
        (r#"{"error":{"message":""}}"#, None),
    ];
    for (body, want) in cases {
        let got = parse_retry_delay(&Default::default(), body.as_bytes(), crate::quota::MAX_WINDOW);
        assert_eq!(got, want.map(Duration::from_millis), "{body}");
    }
}

/// Each place an answer states its delay in, alone.
#[test]
fn retry_delays_of_each_form() {
    let detail = |kind: &str, fields: &str| {
        format!(r#"{{"error":{{"details":[{{"@type":"type.googleapis.com/google.rpc.{kind}",{fields}}}]}}}}"#)
    };
    let cases = [
        detail("RetryInfo", r#""retryDelay":"42s""#),
        detail("RetryInfo", r#""retry_delay":"42s""#),
        detail("ErrorInfo", r#""metadata":{"quotaResetDelay":"42s"}"#),
        detail("ErrorInfo", r#""metadata":{"quota_reset_delay":"42s"}"#),
        detail("LocalizedMessage", r#""locale":"en-US","message":"Resets in 42s.""#),
    ];
    for body in cases {
        let got = parse_retry_delay(&Default::default(), body.as_bytes(), crate::quota::MAX_WINDOW);
        assert_eq!(got, Some(Duration::from_secs(42)), "{body}");
    }
}

/// `Retry-After` counts like any other delay of the answer.
#[test]
fn retry_delays_of_the_header() {
    let body = br#"{"error":{"message":"after 9s"}}"#;
    for (header, want) in [("30", 30), ("5", 9), ("-1", 9), ("soon", 9), ("999999999", 9)] {
        let mut headers = http::HeaderMap::new();
        headers.insert(http::header::RETRY_AFTER, header.parse().unwrap());
        let got = parse_retry_delay(&headers, body, crate::quota::MAX_WINDOW);
        assert_eq!(got, Some(Duration::from_secs(want)), "{header}");
    }
}

/// A malformed wording leaves the header's delay standing.
#[test]
fn retry_delays_of_malformed_text_and_a_header() {
    let mut headers = http::HeaderMap::new();
    headers.insert(http::header::RETRY_AFTER, "30".parse().unwrap());
    let body = br#"{"error":{"message":"Resets in 120mgarbage"}}"#;
    let got = parse_retry_delay(&headers, body, crate::quota::MAX_WINDOW);
    assert_eq!(got, Some(Duration::from_secs(30)));
}

/// A new login ends a suspension; a login that a person disabled stays disabled.
#[test]
fn a_new_login_enables_a_suspended_credential_only() {
    let dir = std::env::temp_dir().join(format!("ck-antigravity-login-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let login = serde_json::json!({"type": "antigravity", "access_token": "new"});
    for (reason, disabled) in [(r#","disabled_reason":"terms_violation""#, false), ("", true)] {
        let old = format!(r#"{{"type":"antigravity","access_token":"old","note":"n","disabled":true{reason}}}"#);
        std::fs::write(dir.join("a.json"), old).unwrap();
        let path = login::write_login(&dir, "a.json", login.as_object().unwrap()).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            saved,
            serde_json::json!({"type": "antigravity", "access_token": "new", "note": "n", "disabled": disabled})
        );
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_new_login_keeps_a_credential_disabled_for_another_reason() {
    let dir = std::env::temp_dir().join(format!("ck-antigravity-login-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let old = r#"{"type":"antigravity","access_token":"old","disabled":true,"disabled_reason":"maintenance"}"#;
    std::fs::write(dir.join("a.json"), old).unwrap();
    let login = serde_json::json!({"type": "antigravity", "access_token": "new"});
    let path = login::write_login(&dir, "a.json", login.as_object().unwrap()).unwrap();
    let saved: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved,
        serde_json::json!({"type": "antigravity", "access_token": "new", "disabled": true, "disabled_reason": "maintenance"})
    );
    std::fs::remove_dir_all(dir).unwrap();
}
