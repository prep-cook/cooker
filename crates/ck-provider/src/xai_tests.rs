//! The credentials, addresses and headers of xAI requests against the recordings of
//! `tests/fixtures/xai_go*.json`; ck-translate's `tests/exec_xai` replays their bodies.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::*;

#[path = "xai_tests/jobs.rs"]
mod jobs;

fn credential(s: &Value, cfg: &Config) -> Credential {
    let index = s["config_auth"].as_i64().unwrap();
    if index >= 0 {
        let xai: Vec<Credential> = crate::credentials::from_config(cfg)
            .into_iter()
            .filter(|c| c.provider == "xai")
            .collect();
        return xai[index as usize].clone();
    }
    let mut metadata = s["metadata"].as_object().cloned().unwrap_or_default();
    metadata.insert("type".into(), "xai".into());
    let mut c = Credential {
        id: "xai.json".into(),
        provider: "xai".into(),
        source: crate::credential::Source::Runtime,
        disabled: false,
        label: String::new(),
        attributes: s["attributes"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
            .collect(),
        metadata,
        group_prices: None,
        revision: 0,
    };
    c.refresh_derived();
    c
}

/// The recorded header lines of `raw` but those the transport writes, in lower case and order.
fn recorded_headers(raw: &str) -> Vec<(String, String)> {
    let mut headers: Vec<_> = raw
        .split_once("\r\n\r\n")
        .unwrap()
        .0
        .lines()
        .skip(1)
        .map(|line| line.split_once(": ").unwrap())
        .map(|(name, value)| (name.to_ascii_lowercase(), value.to_owned()))
        .filter(|(name, _)| !matches!(name.as_str(), "host" | "content-length" | "accept-encoding"))
        .collect();
    headers.sort();
    headers
}

/// A turn goes to the chat proxy with the CLI's headers or to the API, and compact to the API,
/// as the credential says; its own headers apply, and an API key names cooker.
#[test]
fn turns_take_the_recorded_address_and_headers() {
    let fixture = crate::payload_barrier::with_v8_0_35(
        include_str!("../tests/fixtures/xai_go.json"),
        include_str!("../tests/fixtures/xai_go_v8.0.35.json"),
        "scenarios",
    );
    let mut checked = 0;
    for s in fixture["scenarios"].as_array().unwrap() {
        let (name, op) = (s["name"].as_str().unwrap(), s["op"].as_str().unwrap());
        let (Some(url), Some(raw)) = (s["url"].as_str(), s["request"].as_str()) else {
            continue;
        };
        if !matches!(op, "execute" | "stream") {
            continue;
        }
        let cfg = Config::parse(s["config"].as_str().unwrap_or_default()).unwrap();
        let cred = credential(s, &cfg);
        let compact = s["alt"] == "responses/compact"
            || s["payload"]
                .as_str()
                .is_some_and(|body| crate::xai_exec::is_compaction_trigger(body.as_bytes()));
        let chosen = if compact {
            endpoint(&compact_base_url(&cred), "/responses/compact")
        } else {
            endpoint(&chat_base_url(&cred), "/responses")
        };
        assert_eq!(chosen, url, "{name}");

        let mut want = recorded_headers(raw);
        if crate::registry::dynamic::is_api_key(&cred) {
            want.retain(|(name, _)| name != "user-agent");
            want.push(("user-agent".into(), "cooker".into()));
            want.sort();
        } else {
            // The transport's default, sent when nothing names a client.
            want.retain(|(name, value)| name != "user-agent" || !value.starts_with("Go-http-client"));
        }
        let session = want.iter().find(|(name, _)| name == "x-grok-conv-id");
        let session = session.map_or("", |(_, value)| value);
        let (token, _) = creds(&cred);
        let mut got: Vec<_> = request_headers(&cred, (&token, !compact, session), (&HeaderMap::new(), None), !compact)
            .pairs()
            .iter()
            .map(|(name, value)| (name.to_ascii_lowercase(), value.to_string()))
            .collect();
        got.sort();
        assert_eq!(got, want, "{name}");
        checked += 1;
    }
    assert!(checked >= 60, "the recordings lost scenarios: {checked}");
}

/// An OAuth credential on the CLI chat proxy sends what the proxy lacks to the official API, and
/// its other media to the proxy.
#[test]
fn oauth_speech_and_video_extensions_go_to_the_official_api() {
    let s = serde_json::json!({
        "config_auth": -1,
        "metadata": {"access_token": "xai-token"},
        "attributes": {"base_url": CLI_CHAT_PROXY_BASE_URL, "auth_kind": "oauth"},
    });
    let credential = credential(&s, &Config::default());
    for (path, base) in [
        ("/tts", DEFAULT_API_BASE_URL),
        ("/stt", DEFAULT_API_BASE_URL),
        ("/videos/extensions", DEFAULT_API_BASE_URL),
        ("/videos/generations", CLI_CHAT_PROXY_BASE_URL),
        ("/videos/edits", CLI_CHAT_PROXY_BASE_URL),
        ("/videos/job", CLI_CHAT_PROXY_BASE_URL),
        ("/images/generations", CLI_CHAT_PROXY_BASE_URL),
    ] {
        assert_eq!(crate::xai_media::media_url(&credential, path), format!("{base}{path}"));
    }
}

#[test]
fn voice_uses_the_native_api_for_both_kinds_of_credential() {
    for attrs in [
        serde_json::json!({"auth_kind":"oauth", "base_url":CLI_CHAT_PROXY_BASE_URL}),
        serde_json::json!({"auth_kind":"oauth"}),
        serde_json::json!({"api_key":"test-key", "base_url":DEFAULT_API_BASE_URL}),
    ] {
        let spec = serde_json::json!({
            "config_auth": -1,
            "metadata": {"access_token": "test-token"},
            "attributes": attrs,
        });
        let account = credential(&spec, &Config::default());
        assert!(supports_voice(&account));
        assert_eq!(
            voice_url(&account, "grok-voice-latest"),
            "wss://api.x.ai/v1/realtime?model=grok-voice-latest"
        );
    }
}
