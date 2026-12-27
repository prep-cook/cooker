//! `{:?}` of a type that holds a credential must not print it.

use std::collections::BTreeMap;
use std::fmt::Debug;

use bytes::Bytes;
use http::{HeaderMap, HeaderValue};
use serde_json::{Map, Value};

use crate::credential::{Credential, MetadataPatch};

const MARK: &str = "SEKRET";

fn s() -> String {
    MARK.into()
}

fn url() -> String {
    format!("https://user:{MARK}@host.example/path?key={MARK}")
}

fn map() -> Map<String, Value> {
    Map::from_iter([("access_token".into(), Value::String(s()))])
}

fn headers() -> BTreeMap<String, String> {
    BTreeMap::from([("authorization".into(), s())])
}

/// Neither form of `{:?}` may show the marker.
fn assert_hidden(table: Vec<Box<dyn Debug>>) {
    for item in table {
        for text in [format!("{item:?}"), format!("{item:#?}")] {
            assert!(!text.contains(MARK), "{text}");
        }
    }
}

#[test]
fn oauth_tokens_hide_secrets() {
    assert_hidden(vec![
        Box::new(crate::codex_oauth::Tokens {
            id_token: s(),
            access_token: s(),
            refresh_token: s(),
            account_id: "account".into(),
            email: "a@example.com".into(),
            plan_type: "plus".into(),
            expired: String::new(),
        }),
        Box::new(crate::codex_siwc::Tokens {
            access_token: s(),
            refresh_token: s(),
            id_token: s(),
            ..Default::default()
        }),
        Box::new(crate::antigravity_auth::Tokens {
            access_token: s(),
            refresh_token: s(),
            ..Default::default()
        }),
        Box::new(crate::kimi_auth::Tokens {
            access_token: s(),
            refresh_token: s(),
            ..Default::default()
        }),
        Box::new(crate::xai_auth::TokenData {
            access_token: s(),
            refresh_token: s(),
            id_token: s(),
            ..Default::default()
        }),
    ]);
}

#[test]
fn device_codes_hide_secrets() {
    assert_hidden(vec![
        Box::new(crate::kimi_auth::DeviceCode {
            device_code: s(),
            user_code: s(),
            verification_uri: url(),
            verification_uri_complete: url(),
            ..Default::default()
        }),
        Box::new(crate::xai_auth::Discovery {
            device_authorization_endpoint: url(),
            token_endpoint: url(),
        }),
        Box::new(crate::xai_auth::DeviceCode {
            device_code: s(),
            user_code: s(),
            verification_uri: url(),
            verification_uri_complete: url(),
            token_endpoint: url(),
            ..Default::default()
        }),
        Box::new(crate::meta_auth::DeviceCode {
            device_code: s(),
            user_code: s(),
            verification_uri: url(),
            verification_uri_complete: url(),
            ..Default::default()
        }),
    ]);
}

#[test]
fn meta_credentials_hide_secrets() {
    let meta_token = || crate::meta_auth::TokenData {
        access_token: s(),
        ..Default::default()
    };
    let minted = || crate::meta_auth::MintedKey {
        api_key: s(),
        base_url: url(),
        ..Default::default()
    };
    assert_hidden(vec![
        Box::new(meta_token()),
        Box::new(minted()),
        Box::new(crate::meta_auth::Bundle {
            token: meta_token(),
            minted: Some(minted()),
            ..Default::default()
        }),
        Box::new(crate::meta_auth::TokenStorage {
            access_token: s(),
            dca_token: s(),
            api_key: s(),
            base_url: url(),
            ..Default::default()
        }),
    ]);
}

#[test]
fn login_callbacks_hide_secrets() {
    assert_hidden(vec![
        Box::new(crate::devin_auth::Pkce {
            verifier: s(),
            challenge: "challenge".into(),
        }),
        Box::new(crate::devin_auth::CallbackResult {
            code: s(),
            ..Default::default()
        }),
        Box::new(crate::claude_login::Callback {
            code: s(),
            ..Default::default()
        }),
        Box::new(crate::codex_oauth::Callback {
            code: s(),
            state: "state".into(),
            error: None,
            client_id: "client".into(),
        }),
        Box::new(crate::antigravity_auth::LoginCallback {
            code: s(),
            ..Default::default()
        }),
    ]);
}

#[test]
fn stored_credentials_hide_secrets() {
    assert_hidden(vec![
        Box::new(Credential {
            attributes: BTreeMap::from([("api_key".into(), s())]),
            metadata: map(),
            ..Credential::relay_session("channel")
        }),
        Box::new(MetadataPatch {
            set: map(),
            remove: Vec::new(),
        }),
        Box::new(crate::claude::ClaudeKey {
            api_key: s(),
            base_url: url(),
            ..Default::default()
        }),
        Box::new(crate::credentials::ApiKeyEntry {
            index: 0,
            api_key: s(),
            base_url: url(),
            prefix: String::new(),
            proxy_url: url(),
            headers: headers(),
            excluded_models: Default::default(),
            models: Default::default(),
        }),
        Box::new(crate::vertex_auth::Upload {
            path: "vertex.json".into(),
            project: "project".into(),
            email: "a@example.com".into(),
            location: "global".into(),
            metadata: BTreeMap::from([("private_key".into(), crate::json::GoValue::String(s()))]),
        }),
        Box::new(crate::devin_auth::AuthRecord {
            file_name: "devin.json".into(),
            label: "devin".into(),
            attributes: headers(),
            metadata: map(),
            quota_signals: BTreeMap::new(),
        }),
        Box::new(crate::codex_refresh::Partition {
            before: map(),
            disk_before: map(),
            after: map(),
        }),
    ]);
}

#[test]
fn requests_and_proxies_hide_secrets() {
    // The table's trait objects borrow it for `'static`.
    let inbound: &'static HeaderMap = Box::leak(Box::new(HeaderMap::from_iter([
        (http::header::AUTHORIZATION, HeaderValue::from_static(MARK)),
        (http::header::COOKIE, HeaderValue::from_static(MARK)),
        (
            http::HeaderName::from_static("x-upstream-key"),
            HeaderValue::from_static(MARK),
        ),
    ])));
    assert_hidden(vec![
        Box::new(crate::wsrelay::Message {
            payload: Some(BTreeMap::from([("headers".into(), crate::json::GoValue::String(s()))])),
            ..Default::default()
        }),
        Box::new(crate::wsrelay::HttpRequest {
            url: url(),
            headers: vec![("authorization".into(), vec![s()])],
            body: Bytes::from_static(b"{}"),
            ..Default::default()
        }),
        Box::new(crate::proxy::Proxy::Url(url())),
        Box::new(crate::proxy::Proxy::Url(format!("user:{MARK}@host.example:1"))),
        Box::new(crate::proxy::EnvProxy {
            http: Some(url()),
            https: Some(url()),
            no_proxy: None,
        }),
        Box::new(crate::codex_ws::Target {
            credential: "c".into(),
            account: crate::credential::AccountId::of(&crate::credential::Credential::relay_session(MARK)),
            url: url(),
            proxy: crate::proxy::Proxy::Url(url()),
            setting: url(),
            global: url(),
            inherited: false,
            accepts_done: false,
        }),
        Box::new(crate::proxy::SendError::Timeout { url: url() }),
        Box::new(crate::payload::Request {
            headers: Some(inbound),
            ..Default::default()
        }),
    ]);
}

/// Bytes print as numbers, which never spell the marker: assert the mask itself.
#[test]
fn debug_output_masks_a_pem_block() {
    let block = crate::vertex_auth::PemBlock {
        kind: "PRIVATE KEY".into(),
        headers: BTreeMap::new(),
        bytes: MARK.into(),
    };
    let text = format!("{block:?}");
    assert!(text.contains(r#"bytes: "***""#), "{text}");
}

#[test]
fn harmless_headers_stay_readable() {
    assert_eq!(crate::redact::header("Content-Type", "text/plain"), "text/plain");
}
