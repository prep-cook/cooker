//! Token refresh, the Alpha Search body and the quota signals of a Codex credential, against
//! `tests/fixtures/codex_go.json`. ck-translate's `tests/exec_codex` sends the requests.

use super::*;
use crate::codex_testkit::{Captured, GO, Mock, json};
use serde_json::Value;
use std::path::Path;

#[path = "codex_tests_siwc.rs"]
mod siwc;

#[test]
fn alpha_search_selects_client_or_server_identity() {
    let mut credential = crate::credentials::from_file(
        Path::new("/fake"),
        Path::new("/fake/codex.json"),
        br#"{"type":"codex","access_token":"fake"}"#,
    )
    .unwrap()
    .unwrap();
    let executor = CodexExecutor::default();
    let cfg = Config::parse("oauth: {providers: {codex: {header-defaults: {user-agent: configured/1}}}}").unwrap();
    let default = Config::default();
    let scenarios = [
        (
            "codex_cli_rs/0.160.0 (Linux)",
            &cfg,
            "codex_cli_rs/0.160.0 (Linux)",
            "client-origin",
            "0.160.0",
        ),
        ("opencode/1.2.0", &default, request::USER_AGENT, request::ORIGINATOR, ""),
        (
            "Python-urllib/3.13",
            &default,
            request::USER_AGENT,
            request::ORIGINATOR,
            "",
        ),
        ("Python-urllib/3.13", &cfg, "configured/1", request::ORIGINATOR, ""),
    ];
    let client = |ua: &str| {
        let mut headers = HeaderMap::new();
        headers.insert("user-agent", ua.parse().unwrap());
        headers.insert("originator", "client-origin".parse().unwrap());
        headers.insert("version", "0.160.0".parse().unwrap());
        headers
    };
    for (ua, cfg, agent, originator, version) in scenarios {
        let view = View::for_request(&credential, cfg);
        let settings = Settings::scoped(cfg, &view);
        let headers = executor
            .alpha_call(&view, &settings, b"{}", &client(ua), "")
            .unwrap()
            .headers;
        assert_eq!(headers["user-agent"], agent, "{ua}");
        assert_eq!(headers["originator"], originator, "{ua}");
        assert_eq!(request::header(&headers, "version"), version, "{ua}");
    }
    for (name, value) in [
        ("User-Agent", "operator/2"),
        ("Originator", "operator"),
        ("Version", "2"),
    ] {
        credential.attributes.insert(format!("header:{name}"), value.into());
    }
    let view = View::for_request(&credential, &cfg);
    let settings = Settings::scoped(&cfg, &view);
    let headers = executor
        .alpha_call(&view, &settings, b"{}", &client("Python-urllib/3.13"), "")
        .unwrap()
        .headers;
    assert_eq!(headers["user-agent"], "operator/2");
    assert_eq!(headers["originator"], "operator");
    assert_eq!(headers["version"], "2");
}

/// The credential's proxy wins over the global one. A loopback HTTP proxy answers the token
/// request, so the unresolvable token host proves the request went through it.
#[tokio::test]
async fn refresh_uses_the_credential_proxy_before_the_global_one() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn proxy_once(listener: tokio::net::TcpListener) -> String {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 8192];
        let n = socket.read(&mut buf).await.unwrap();
        let body = r#"{"access_token":"at-proxied","refresh_token":"rt-proxied","id_token":"","expires_in":3600}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        socket.write_all(reply.as_bytes()).await.unwrap();
        String::from_utf8_lossy(&buf[..n]).lines().next().unwrap().to_owned()
    }
    let own = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let own_addr = own.local_addr().unwrap();
    let oauth = CodexOAuth::with_endpoints(wreq::Client::new(), "http://token.invalid/oauth/token", "", "");
    let executor = CodexExecutor::with_transport(crate::codex_tls::Transport::new(Default::default()), oauth);
    // The global proxy is a closed port: using it would fail the refresh.
    let cfg = Config::parse("requests:\n  proxy-url: http://127.0.0.1:9\n").unwrap();
    let gone = (Utc::now() - chrono::TimeDelta::hours(2)).to_rfc3339();
    let credential = crate::credentials::from_document(
        Path::new("/fake"),
        Path::new("/fake/proxied.json"),
        serde_json::json!({
            "type": "codex",
            "refresh_token": "rt-proxy-test",
            "access_token": "opaque",
            "expired": gone,
            "proxy_url": format!("http://{own_addr}"),
        })
        .as_object()
        .unwrap()
        .clone(),
    )
    .unwrap()
    .unwrap();
    let seen = tokio::spawn(proxy_once(own));
    let patch = executor.prepare(&credential, &cfg).await.unwrap();
    assert_eq!(patch.set["access_token"], "at-proxied");
    assert_eq!(seen.await.unwrap(), "POST http://token.invalid/oauth/token HTTP/1.1");
}

#[tokio::test]
async fn prepare_refreshes_when_due_and_keeps_a_valid_token_on_failure() {
    let mock = Mock::start().await;
    let oauth = CodexOAuth::with_endpoints(wreq::Client::new(), &format!("{}/oauth/token", mock.url), "", "")
        .with_retry_delay(std::time::Duration::from_millis(1));
    let executor = CodexExecutor::with_client(wreq::Client::new(), oauth);
    let cfg = Config::default();
    let soon = (Utc::now() + chrono::TimeDelta::hours(2)).to_rfc3339();
    let gone = (Utc::now() - chrono::TimeDelta::hours(2)).to_rfc3339();
    let cred = |refresh: &str, expired: &str| {
        crate::credentials::from_document(
            Path::new("/fake"),
            Path::new("/fake/c.json"),
            serde_json::json!({"type":"codex","refresh_token":refresh,"access_token":"opaque","expired":expired})
                .as_object()
                .unwrap()
                .clone(),
        )
        .unwrap()
        .unwrap()
    };
    let due = cred("rt-1", &soon);
    assert!(executor.needs_prepare(&due, &cfg));
    mock.script("/oauth/token", vec![json(500, "{}"); 3]);
    let patch = executor.prepare(&due, &cfg).await.unwrap();
    assert!(patch.set.is_empty(), "valid token stays in use when refresh fails");
    assert_eq!(mock.take().len(), 1, "an answered grant is not sent again");
    assert!(
        !executor.needs_prepare(&due, &cfg),
        "the doubtful token waits while the access token works"
    );
    assert!(executor.needs_prepare_at(&due, &cfg, Utc::now() + chrono::TimeDelta::hours(3)));

    let expired = cred("rt-2", &gone);
    mock.script("/oauth/token", vec![json(400, r#"{"error":"invalid_grant"}"#); 3]);
    let error = executor.prepare(&expired, &cfg).await.unwrap_err();
    assert_eq!((error.status, error.scope), (401, FailureScope::Credential));

    mock.script(
        "/oauth/token",
        vec![json(
            200,
            r#"{"access_token":"at-new","refresh_token":"rt-new","id_token":"","expires_in":3600}"#,
        )],
    );
    let patch = executor.prepare(&cred("rt-3", &gone), &cfg).await.unwrap();
    assert_eq!(patch.set["access_token"], "at-new");
    assert_eq!(patch.set["refresh_token"], "rt-new");
    assert!(!executor.needs_prepare(
        &cred("rt-4", &(Utc::now() + chrono::TimeDelta::days(5)).to_rfc3339()),
        &cfg
    ));
}

#[test]
fn alpha_search_body_rules_match_go_marshal() {
    for case in GO["alpha_search"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap().as_bytes();
        let sanitized = sanitize_alpha_search(input);
        assert_eq!(
            String::from_utf8_lossy(&sanitized),
            case["sanitized"].as_str().unwrap(),
            "{case}"
        );
        let rewritten = rewrite_alpha_search_model(sanitized, "real-model");
        assert_eq!(
            String::from_utf8_lossy(&rewritten),
            case["rewritten"].as_str().unwrap(),
            "{case}"
        );
    }
}

#[test]
fn quota_events_and_signals_match_go() {
    for case in GO["quota"]["events"].as_array().unwrap() {
        let parsed = crate::codex_quota::event_headers(case["payload"].as_str().unwrap());
        let expected: Vec<(String, String)> = case["headers"]
            .as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| (k.to_ascii_lowercase(), v[0].as_str().unwrap().to_owned()))
                    .collect()
            })
            .unwrap_or_default();
        let mut actual: Vec<(String, String)> = parsed
            .unwrap_or_default()
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        actual.sort();
        let mut expected = expected;
        expected.sort();
        assert_eq!(actual, expected, "{}", case["payload"]);
    }
    let mut headers = HeaderMap::new();
    for (k, v) in [
        ("retry-after", "30"),
        ("x-codex-primary-used-percent", "42"),
        ("x-codex-plan-type", "pro"),
        ("x-ratelimit-limit-requests", "100"),
        ("x-codex-additional-foo-allowed", "true"),
        ("x-codex-unknown", "dropped"),
        ("anthropic-ratelimit-unified-status", "allowed"),
    ] {
        headers.insert(k, v.parse().unwrap());
    }
    headers.insert("x-codex-credits-balance", "9".repeat(600).parse().unwrap());
    headers.append("x-codex-secondary-used-percent", "1".parse().unwrap());
    headers.append("x-codex-secondary-used-percent", "2".parse().unwrap());
    let signals: serde_json::Map<String, Value> = crate::codex_quota::collect_signals(&headers)
        .into_iter()
        .map(|(k, v)| (k, Value::String(v)))
        .collect();
    assert_eq!(Value::Object(signals), GO["quota"]["signals"]);
}
