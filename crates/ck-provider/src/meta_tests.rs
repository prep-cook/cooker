//! Meta sign-in, key minting and error classification against recordings and local mocks.

use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::json as gj;
use crate::kimi_fixture::{Captured, Mock, assert_same_request, fixture};
use crate::meta_auth::{
    self, MetaAuth, TokenStorage, credential_file_name, encode_token_file, go_map_from_json, login_with,
};
use futures_util::StreamExt;
#[path = "meta_auth_decode_tests.rs"]
mod auth_decode;
#[path = "meta_auth_fixture_tests.rs"]
mod auth_fixtures;
use auth_fixtures::login_auth;

/// A private directory under the system temp dir, removed on drop.
struct TempDir(std::path::PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cooker-meta-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cfg() -> Config {
    Config::parse("").unwrap()
}

/// The Go capture server's origin, `http://127.0.0.1:<port>`, found anywhere in a fixture.
fn go_origin(fx: &Value) -> Option<String> {
    let text = fx.to_string();
    let start = text.find("http://127.0.0.1:")?;
    let rest = &text[start + "http://127.0.0.1:".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some(format!("http://127.0.0.1:{digits}"))
}

fn replace_origin(value: &Value, origin: &str, url: &str) -> Value {
    match value {
        Value::String(s) => Value::String(s.replace(origin, url)),
        Value::Array(items) => Value::Array(items.iter().map(|v| replace_origin(v, origin, url)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), replace_origin(v, origin, url)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The credential Go executed with: metadata and attributes exactly as recorded, the
/// capture server's URL swapped for the Rust mock's.
fn meta_credential(fx: &Value, origin: &str, url: &str) -> Credential {
    let metadata = replace_origin(&fx["credential"], origin, url)
        .as_object()
        .cloned()
        .unwrap_or_default();
    let mut c = Credential {
        id: "meta-fixture.json".into(),
        provider: PROVIDER.into(),
        source: Source::File("/fixture/meta-fixture.json".into()),
        disabled: false,
        label: String::new(),
        attributes: Default::default(),
        metadata,
        group_prices: None,
        revision: 0,
    };
    c.refresh_derived();
    c.attributes = replace_origin(&fx["attributes"], origin, url)
        .as_object()
        .map(|attrs| {
            attrs
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
                .collect()
        })
        .unwrap_or_default();
    c
}

#[test]
fn retry_hint_follows_resets_at() {
    // TestMetaExecutor_ParseRetryAfter: a future resets_at about 45 minutes out.
    let future = chrono::Utc::now().timestamp() + 45 * 60;
    let body = format!(
        r#"{{"error":{{"code":"rate_limit_exceeded","message":"Subscription quota exhausted.","resets_at":{future},"type":"rate_limit_error"}}}}"#
    );
    let e = upstream_error(429, body.as_bytes());
    let secs = e.retry_after.unwrap().as_secs();
    assert!((40 * 60..=50 * 60).contains(&secs));
    assert_eq!(e.scope, FailureScope::Credential);
    let past = chrono::Utc::now().timestamp() - 600;
    let e = upstream_error(429, format!(r#"{{"error":{{"resets_at":{past}}}}}"#).as_bytes());
    assert_eq!(e.retry_after, None);
    assert_eq!(e.scope, FailureScope::Model);
    assert_eq!(upstream_error(400, body.as_bytes()).retry_after, None);
}

fn device_answer(expires_in: u32) -> Value {
    let body = json!({"device_code":"d","user_code":"u","verification_uri":"https://a.example.invalid",
        "interval":1,"expires_in":expires_in});
    json!({"status":200,"body":body.to_string()})
}

#[tokio::test]
async fn device_flow_errors_and_slow_down_follow_go() {
    let device = device_answer(600);
    let poll = |status: u16, body: &str| json!({"status":status,"body":body});
    let cases = [
        (
            poll(400, r#"{"error":"access_denied"}"#),
            "meta auth: access was denied by user",
        ),
        (
            poll(400, r#"{"error":"expired_token"}"#),
            "meta auth: device code has expired",
        ),
        (
            poll(400, r#"{"error":"invalid_client","error_description":"bad client"}"#),
            "meta auth: error from authorization server: invalid_client: bad client",
        ),
        (
            poll(200, r#"{"token_type":"bearer"}"#),
            "meta auth: response missing access_token",
        ),
    ];
    for (answer, message) in cases {
        let mock = Mock::start(&json!([device, answer])).await;
        let auth = login_auth(&mock.url);
        let code = auth.start_device_flow().await.unwrap();
        assert_eq!(auth.wait_for_authorization(&code).await.unwrap_err(), message);
    }
}

#[tokio::test]
async fn device_flow_polling_and_deadline_follow_go() {
    let device = device_answer(600);
    let poll = |status: u16, body: &str| json!({"status":status,"body":body});
    // slow_down adds five server seconds; unknown non-JSON answers keep polling.
    let mock = Mock::start(&json!([
        device,
        poll(400, r#"{"error":"slow_down"}"#),
        poll(502, "bad gateway"),
        poll(200, r#"{"access_token":"dca:t","expires_in":0}"#),
        poll(500, "mint down"),
    ]))
    .await;
    let auth = login_auth(&mock.url);
    let code = auth.start_device_flow().await.unwrap();
    let started = tokio::time::Instant::now();
    let bundle = auth.wait_for_authorization(&code).await.unwrap();
    assert!(
        started.elapsed() >= Duration::from_millis(10 + 60 + 60),
        "slow_down widened the interval"
    );
    assert_eq!(bundle.token.access_token, "dca:t");
    assert_eq!(bundle.minted, None, "a failed mint keeps the DCA-only bundle");
    // The deadline is the device code's expires_in.
    let mock = Mock::start(&json!([
        device_answer(3),
        poll(400, r#"{"error":"authorization_pending"}"#),
        poll(400, r#"{"error":"authorization_pending"}"#),
        poll(400, r#"{"error":"authorization_pending"}"#),
    ]))
    .await;
    let auth = login_auth(&mock.url);
    let code = auth.start_device_flow().await.unwrap();
    assert_eq!(
        auth.wait_for_authorization(&code).await.unwrap_err(),
        "meta auth: authorization timed out or canceled: context deadline exceeded"
    );
    // Device authorization failures.
    let mock = Mock::start(&json!([
        poll(400, " nope "),
        poll(200, r#"{"device_code":"d","user_code":" "}"#),
        poll(200, r#"{"device_code":"d","user_code":"u","interval":1.5}"#),
    ]))
    .await;
    let auth = login_auth(&mock.url);
    crate::kimi_fixture::assert_go_message_without_body(
        "device flow 400",
        &auth.start_device_flow().await.unwrap_err(),
        "meta device flow failed (HTTP 400): nope",
    );
    assert_eq!(
        auth.start_device_flow().await.unwrap_err(),
        "meta device flow: response missing required device_code or user_code"
    );
    assert!(
        auth.start_device_flow()
            .await
            .unwrap_err()
            .starts_with("meta device flow: parse response: ")
    );
}

#[test]
fn strict_error_body_read_surfaces_errors_past_the_kept_prefix() {
    let chunks: Vec<Result<Bytes, ExecError>> = vec![
        Ok(Bytes::from_static(b"0123456789")),
        Ok(Bytes::from_static(b"abcdef")),
        Err(ExecError::local(502, FailureScope::Transport, "unexpected EOF")),
    ];
    let body = futures_util::stream::iter(chunks).boxed();
    let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
    let error = rt.block_on(crate::kimi_http::read_all_strict(body, 4)).unwrap_err();
    assert_eq!(error.scope, FailureScope::Transport);
    let ok = futures_util::stream::iter(vec![Ok(Bytes::from_static(b"0123456789"))]).boxed();
    assert_eq!(rt.block_on(crate::kimi_http::read_all_strict(ok, 4)).unwrap(), "0123");
}
