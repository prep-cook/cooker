//! Devin parity tests. Expected values come from the Go fixtures
//! (tests/device_fixtures/devin, produced by the real Go executor, auth service and
//! helpers), never from this implementation.

use super::*;
use crate::devin_auth::{DevinAuth, parse_manual_paste, parse_user_status, save_record, user_status_request};
use crate::devin_request::{Parsed, parse_signature};
use crate::devin_wire::{Prompt, device_fingerprint, pb, sanitize_system_prompt, sanitize_tool_description};
use crate::format::Format;
use crate::kimi_fixture::{Captured, Mock, fixture};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::json;

#[path = "devin_tests/assembly.rs"]
mod assembly;
#[path = "devin_tests/executor.rs"]
mod executor;
#[path = "devin_tests/parsing.rs"]
mod parsing;
use executor::*;

fn vectors() -> Value {
    fixture("devin", "vectors")
}

fn b64(raw: &[u8]) -> String {
    STANDARD.encode(raw)
}

#[test]
fn catalog_matches_go_get_devin_models() {
    let v = vectors();
    let rust: Vec<Value> = crate::registry::devin::models()
        .into_iter()
        .map(|m| Value::Object(m.raw))
        .collect();
    assert_eq!(Value::Array(rust), v["catalog"]);
    for case in v["lookup"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let found = crate::registry::devin::lookup(id).map(|m| m.id);
        assert_eq!(found.as_deref(), case["found"].as_str(), "LookupDevinModel({id:?})");
    }
}

#[test]
fn catalog_validation_matches_go() {
    for case in vectors()["validate"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        match crate::registry::devin::validate(input.as_bytes()) {
            Ok(models) => {
                let rust: Vec<Value> = models.into_iter().map(|m| Value::Object(m.raw)).collect();
                assert_eq!(Value::Array(rust), case["models"], "{input}");
            }
            Err(e) => assert_eq!(Some(e.as_str()), case["error"].as_str(), "{input}"),
        }
    }
}

#[test]
fn catalog_store_loads_like_go() {
    let store = crate::registry::devin::Store::empty();
    let raw = br#"{"devin":[{"id":"x-1"},{"id":"x-1-high"}]}"#;
    assert_eq!(store.load(raw, "test"), Ok(true));
    assert!(store.lookup("swe-2").is_none());
    assert!(
        crate::registry::devin::static_models()
            .iter()
            .any(|m| m.id == "devin/swe-2")
    );
    assert_eq!(store.load(raw, "test"), Ok(false), "same bytes are no change");
    assert_eq!(store.snapshot().1, 1);
    let ids: Vec<String> = store.models().into_iter().map(|m| m.id).collect();
    assert_eq!(ids, ["devin/x-1", "devin/swe-1-6-slow"]);
    assert_eq!(store.lookup("X-1-LOW").map(|m| m.id).as_deref(), Some("devin/x-1"));
    assert!(
        store
            .load(b"[]", "remote")
            .unwrap_err()
            .starts_with("remote: invalid Devin models JSON")
    );
    assert_eq!(store.snapshot().1, 1, "a rejected catalog keeps the current one");
}

#[test]
fn model_uids_match_go() {
    let mut mismatches = Vec::new();
    for case in vectors()["resolve_uid"].as_array().unwrap() {
        let (model, level, budget) = (
            case["model"].as_str().unwrap(),
            case["level"].as_str().unwrap_or_default(),
            case["budget"].as_i64().unwrap_or(0),
        );
        let got = resolve_chat_model_uid(model, level, budget);
        if case["want"] != got {
            mismatches.push(format!("{case} -> {got}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn effort_variants_use_the_nearest_wire_level() {
    let catalog = crate::registry::devin::Store::empty();
    let raw = br#"{"devin":[{"id":"sample","thinking":{"levels":["high","low","ultra","persistent"]}}]}"#;
    assert_eq!(catalog.load(raw, "test"), Ok(true));
    for (requested, expected) in [
        ("minimal", "sample-low"),
        ("none", "sample-low"),
        ("medium", "sample-low"),
        ("ultra", "sample-high"),
        ("persistent", "sample-high"),
        ("bogus", "sample-high"),
    ] {
        assert_eq!(
            crate::devin_models::resolve_in(&catalog, "sample", requested, 0),
            expected
        );
        assert_eq!(
            crate::devin_models::resolve_in(&catalog, &format!("sample({requested})"), "", 0),
            expected
        );
    }
}

/// The catalog's keys and the resolver's lookup are both Go `strings.ToLower` (U+0130
/// becomes a plain `i`): a catalog model `MİNİ` reached as `devin/MİNİ` resolves to its
/// effort variant, as Go's `ResolveDevinChatModelUID` returns `mini-low`.
#[test]
fn model_uid_lookup_lowercases_like_go() {
    let catalog = crate::registry::devin::Store::empty();
    let raw = r#"{"devin":[{"id":"MİNİ","thinking":{"levels":["low","high"]}}]}"#;
    assert_eq!(catalog.load(raw.as_bytes(), "test"), Ok(true));
    assert_eq!(
        crate::devin_models::resolve_in(&catalog, "devin/MİNİ", "low", 0),
        "mini-low"
    );
}

#[test]
fn trailers_match_go() {
    for case in vectors()["trailers"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let got = parse_trailer_error(input.as_bytes());
        assert_eq!(
            got.as_ref().map_or(0, |(code, _)| i64::from(*code)),
            case["code"].as_i64().unwrap(),
            "{input}"
        );
        assert_eq!(got.map(|(_, m)| m).as_deref(), case["error"].as_str(), "{input}");
    }
}

#[test]
fn sanitizers_match_go() {
    let v = vectors();
    let words: Vec<String> = ["secret", " Ab ", "x", "zero\u{200b}width", "Ünïcode"]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let matcher = SensitiveWords::new(&words).unwrap();
    for case in v["sanitize"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap().as_bytes();
        assert_eq!(
            String::from_utf8(sanitize_system_prompt(input, None)).unwrap(),
            case["plain"].as_str().unwrap()
        );
        assert_eq!(
            String::from_utf8(sanitize_system_prompt(input, Some(&matcher))).unwrap(),
            case["matched"].as_str().unwrap()
        );
    }
    for case in v["tool_descriptions"].as_array().unwrap() {
        let got = sanitize_tool_description(
            case["name"].as_str().unwrap().as_bytes(),
            case["input"].as_str().unwrap().as_bytes(),
        );
        assert_eq!(String::from_utf8(got).unwrap(), case["want"].as_str().unwrap());
    }
}

#[test]
fn signatures_match_go() {
    for case in vectors()["signatures"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let (bytes, kind) = parse_signature(input.as_bytes());
        assert_eq!(b64(&bytes), case["bytes_b64"].as_str().unwrap(), "{input:?}");
        assert_eq!(kind, case["type"].as_str().unwrap(), "{input:?}");
    }
}

#[test]
fn identities_and_urls_match_go() {
    let v = vectors();
    assert_eq!(
        device_fingerprint("seed-1"),
        v["fingerprints"]["seed-1"].as_str().unwrap()
    );
    assert_eq!(device_fingerprint("tok"), v["fingerprints"]["tok"].as_str().unwrap());
    assert_eq!(device_fingerprint("").len(), 732);
    assert_ne!(device_fingerprint(""), device_fingerprint(""), "random without a seed");
    for case in v["uuids"].as_array().unwrap() {
        assert_eq!(
            normalize_uuid(case["input"].as_str().unwrap()),
            case["want"].as_str().unwrap()
        );
    }
    let auth = DevinAuth::new(wreq::Client::new());
    let urls = [
        auth.build_authorization_url("http://127.0.0.1:5555/callback", "chal+/=", "st ate"),
        auth.build_authorization_url("  ", "chal", ""),
        auth.build_authorization_url("", "c", "s"),
    ];
    assert_eq!(json!(urls), v["auth_urls"]);
    for (input, want) in v["format_tokens"].as_object().unwrap() {
        assert_eq!(crate::devin_auth::format_session_token(input), want.as_str().unwrap());
    }
    for case in fixture("devin", "paste_vectors").as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let got = parse_manual_paste(input, "st");
        let (code, token) = got.clone().unwrap_or_default();
        assert_eq!(code, case["code"].as_str().unwrap(), "{input:?}");
        assert_eq!(token, case["token"].as_str().unwrap(), "{input:?}");
        assert_eq!(got.err().as_deref(), case["error"].as_str(), "{input:?}");
    }
}

#[test]
fn user_status_matches_go() {
    let v = vectors();
    let raw = STANDARD
        .decode(v["user_status"]["input_b64"].as_str().unwrap())
        .unwrap();
    let s = parse_user_status(&raw).unwrap();
    let time = |t: Option<chrono::DateTime<chrono::Utc>>| {
        t.map_or("0001-01-01T00:00:00Z".to_owned(), |t| {
            t.format("%Y-%m-%dT%H:%M:%SZ").to_string()
        })
    };
    let go = &v["user_status"]["parsed"];
    assert_eq!(
        json!({
            "email": s.email, "user_name": s.user_name, "user_id": s.user_id, "team_id": s.team_id,
            "org_id": s.org_id, "org_name": s.org_name, "plan": s.plan,
            "daily_quota_remaining_percent": s.daily_quota_remaining_percent,
            "weekly_quota_remaining_percent": s.weekly_quota_remaining_percent,
            "daily_quota_reset_at": time(s.daily_quota_reset_at),
            "weekly_quota_reset_at": time(s.weekly_quota_reset_at),
            "plan_start": time(s.plan_start), "plan_end": time(s.plan_end),
        }),
        *go
    );
    if go_os_matches_fixture() {
        assert_eq!(
            b64(&user_status_request("tok", "fp")),
            v["user_status_request_b64"].as_str().unwrap()
        );
    }
}

#[test]
fn utf8_split_matches_go() {
    let mut buf = Utf8Split::default();
    for case in vectors()["utf8_feeds"].as_array().unwrap() {
        let input = STANDARD.decode(case["in_b64"].as_str().unwrap()).unwrap();
        assert_eq!(b64(&buf.feed(&input)), case["out_b64"].as_str().unwrap());
    }
}

/// An observer that drops response events, as the server's request log does while
/// `request-log` is off.
struct ResponsesOff;

impl crate::exec::CaptureObserver for ResponsesOff {
    fn record(&self, _: crate::exec::CaptureEvent<'_>) {}
    fn logs_responses(&self) -> bool {
        false
    }
}

/// The stream summary copies thinking, content and the signature only while response
/// logging is on; otherwise a long stream would be held in memory for nothing.
#[tokio::test]
async fn stream_summary_buffers_only_while_responses_are_logged() {
    use crate::exec::CaptureSink;
    let fx = fixture("devin", "chat-stream");
    let body = STANDARD
        .decode(fx["responses"][0]["body_b64"].as_str().unwrap())
        .unwrap();
    let logged = std::sync::Arc::new(crate::kimi_fixture::CaptureLog::default());
    for (sink, buffered) in [
        (CaptureSink::default(), false),
        (CaptureSink::new(std::sync::Arc::new(ResponsesOff)), false),
        (logged.sink(), true),
    ] {
        let reader = FrameReader::new(futures_util::stream::iter([Ok(Bytes::from(body.clone()))]).boxed());
        let mut stream = DevinStream::new("swe-2".into(), reader, Default::default(), sink);
        let (mut frames, mut held) = (0, 0);
        while stream.reader.is_some() {
            stream.step().await;
            let s = &stream.summary;
            frames = frames.max(s.frames);
            held = held.max(s.thinking.len() + s.content.len() + s.signature.len());
        }
        assert!(frames > 1, "frames read: {frames}");
        assert_eq!(held > 0, buffered, "summary buffered: {held} bytes");
    }
    assert!(
        logged
            .chunks()
            .iter()
            .any(|c| c.starts_with(b"\n=== DEVIN UPSTREAM RESPONSE SUMMARY ===")),
        "summary logged"
    );
}

#[tokio::test]
async fn refresh_matches_go_fixtures() {
    for name in [
        "refresh-user-status",
        "refresh-sparse-status",
        "refresh-error",
        "refresh-no-token",
    ] {
        let fx = fixture("devin", name);
        let mock = Mock::start(&fx["responses"]).await;
        let mut cred = crate::kimi_fixture::credential("devin", &fx, Some(("base_url", mock.url.clone())));
        cred.id = "devin-fixture.json".into();
        let exec = DevinExecutor::with_client(default_client());
        if let Some(before) = fx["extra"]["quota_before"].as_object() {
            exec.observe_quota(
                &AccountId::of(&cred),
                before
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap().to_owned()))
                    .collect(),
            );
        }
        let result = exec.prepare(&cred, &Config::parse("").unwrap()).await;
        let go: Vec<Captured> = fx["upstream"]
            .as_array()
            .map(|u| u.iter().map(Captured::from_fixture).collect())
            .unwrap_or_default();
        let rust = mock.captured();
        assert_eq!(rust.len(), go.len(), "{name}: upstream requests");
        let seeded = cred.str("device_seed").is_some_and(|s| !s.is_empty());
        for (r, g) in rust.iter().zip(&go) {
            let (mut r, mut g) = (r.clone(), g.clone());
            if !seeded {
                // Without a device seed the fingerprint is random.
                mask_proto(&mut r.body, &[1, 31]);
                mask_proto(&mut g.body, &[1, 31]);
            }
            if go_os_matches_fixture() {
                crate::kimi_fixture::assert_same_request(name, &g, &r, &["Host"]);
            }
        }
        match fx["downstream"]["err_body"].as_str() {
            Some(message) => {
                let rust = String::from_utf8(result.unwrap_err().body.to_vec()).unwrap();
                if name == "refresh-error" {
                    // Go appends the seat-management body; it is withheld.
                    crate::kimi_fixture::assert_go_message_without_body(name, &rust, message);
                } else {
                    assert_eq!(rust, message, "{name}");
                }
                continue;
            }
            None => {
                let patch = result.unwrap();
                let mut after = cred.metadata.clone();
                patch.apply(&mut after);
                after.remove("base_url");
                assert_eq!(Value::Object(after), fx["extra"]["metadata_after"], "{name}: metadata");
            }
        }
        let signals = exec.quota(&AccountId::of(&cred)).map(|s| s.signals).unwrap_or_default();
        let want = fx["extra"]["quota_signals"].as_object().cloned().unwrap_or_default();
        assert_eq!(json!(signals), Value::Object(want), "{name}: quota signals");
    }
}

#[test]
fn a_quota_report_stays_with_its_account() {
    let account = |user: &str, token: &str| {
        let mut credential = Credential::relay_session("devin-a.json");
        credential.metadata = serde_json::Map::from_iter([
            ("user_id".to_owned(), json!(user)),
            ("api_key".to_owned(), json!(token)),
        ]);
        AccountId::of(&credential)
    };
    let exec = DevinExecutor::with_client(default_client());
    let signals = BTreeMap::from([("plan".to_owned(), "pro".to_owned())]);
    exec.observe_quota(&account("user-1", "fake-1"), signals.clone());
    let renewed = exec.quota(&account("user-1", "fake-2")).unwrap();
    assert_eq!(renewed.signals, signals);
    assert_eq!(exec.quota(&account("user-2", "fake-3")), None);
}

#[tokio::test]
async fn auth_record_matches_go_fixtures() {
    for name in [
        "record-profile",
        "record-status-only",
        "record-nothing",
        "record-unsafe-name",
    ] {
        let fx = fixture("devin", name);
        let mock = Mock::start(&fx["responses"]).await;
        let auth = DevinAuth::new(default_client())
            .with_api_base(&mock.url)
            .with_server_base(&mock.url)
            .with_app_base(&mock.url);
        let record = auth
            .create_auth_record(fx["request"]["token"].as_str().unwrap())
            .await
            .unwrap();
        let go = &fx["extra"];
        assert_eq!(record.file_name, go["file_name"].as_str().unwrap(), "{name}");
        assert_eq!(record.label, go["label"].as_str().unwrap(), "{name}");
        assert_eq!(json!(record.attributes), go["attributes"], "{name}");
        assert_eq!(Value::Object(record.metadata.clone()), go["metadata"], "{name}");
        assert_eq!(json!(record.quota_signals), go["quota_signals"], "{name}");
        let go_requests: Vec<Captured> = fx["upstream"]
            .as_array()
            .unwrap()
            .iter()
            .map(Captured::from_fixture)
            .collect();
        let rust = mock.captured();
        assert_eq!(rust.len(), go_requests.len(), "{name}");
        for (r, g) in rust.iter().zip(&go_requests) {
            let (mut r, mut g) = (r.clone(), g.clone());
            if r.target.ends_with("GetUserStatus") {
                // The login fingerprint is random (no device seed).
                mask_proto(&mut r.body, &[1, 31]);
                mask_proto(&mut g.body, &[1, 31]);
                if !go_os_matches_fixture() {
                    continue;
                }
            }
            crate::kimi_fixture::assert_same_request(name, &g, &r, &["Host"]);
        }
    }
}

#[tokio::test]
async fn code_exchange_matches_go_fixtures() {
    for name in ["exchange-ok", "exchange-error", "exchange-no-token"] {
        let fx = fixture("devin", name);
        let mock = Mock::start(&fx["responses"]).await;
        let auth = DevinAuth::new(default_client()).with_api_base(&mock.url);
        let result = auth
            .exchange_code(fx["request"]["exchange"].as_str().unwrap(), " verifier-1 ")
            .await;
        let go = &fx["downstream"];
        match go["err_body"].as_str() {
            // Go appends the token endpoint's body, which can carry the session token; it
            // is withheld because login logs this error.
            Some(message) => {
                crate::kimi_fixture::assert_go_message_without_body(name, &result.unwrap_err().to_string(), message)
            }
            None => assert_eq!(result.unwrap(), go["body"].as_str().unwrap(), "{name}"),
        }
        let g = Captured::from_fixture(&fx["upstream"][0]);
        crate::kimi_fixture::assert_same_request(name, &g, &mock.captured()[0], &["Host"]);
    }
}

#[tokio::test]
async fn login_save_merges_like_go_manager() {
    let fx = fixture("devin", "login-save");
    let mock = Mock::start(&fx["responses"]).await;
    let auth = DevinAuth::new(default_client())
        .with_api_base(&mock.url)
        .with_server_base(&mock.url);
    let record = auth
        .create_auth_record(fx["request"]["token"].as_str().unwrap())
        .await
        .unwrap();
    let dir = std::env::temp_dir().join(format!("devin-login-save-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file_name = fx["extra"]["file_name"].as_str().unwrap();
    std::fs::write(dir.join(file_name), fx["extra"]["stale"].as_str().unwrap()).unwrap();
    let path = save_record(&dir, &record).unwrap();
    assert_eq!(path.file_name().unwrap().to_str().unwrap(), file_name);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        fx["extra"]["file"].as_str().unwrap()
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn devin_sessions_are_uuids() {
    // Go normalizeDevinUUID: v5 of a non-UUID session (same namespace and name as Go).
    let v5 = normalize_uuid("msg:abc");
    assert_eq!(v5, normalize_uuid(" msg:abc "));
    assert!(go_uuid_parses(&v5));
    assert!(go_uuid_parses(&normalize_uuid("")), "random v4");
}

#[test]
fn sensitive_words_drop_matching_lines_then_obfuscate() {
    let m = SensitiveWords::new(&["secret".into()]).unwrap();
    assert!(m.matches(b"a SECRET b"));
    assert_eq!(m.obfuscate(b"Secret"), "S\u{200b}ecret".as_bytes());
    // A line containing a word is dropped; nothing is left to obfuscate.
    assert_eq!(sanitize_system_prompt(b"keep\nhas secret\nend", Some(&m)), b"keep\nend");
}

#[test]
fn user_status_defaults_quota_only_when_plan_status_is_present() {
    fn status(plan: Option<&[u8]>) -> Vec<(&'static str, String)> {
        let mut user = Vec::new();
        pb::bytes(&mut user, 7, b"fixture@example.invalid");
        if let Some(plan) = plan {
            pb::bytes(&mut user, 13, plan);
        }
        let mut response = Vec::new();
        pb::bytes(&mut response, 1, &user);
        parse_user_status(&response).unwrap().quota_signals()
    }
    assert!(status(None).is_empty());
    assert_eq!(
        status(Some(&[])),
        [
            ("daily_quota_remaining_percent", "0%".into()),
            ("weekly_quota_remaining_percent", "0%".into()),
        ]
    );
    assert_eq!(
        status(Some(&[15 << 3, 25])),
        [
            ("daily_quota_remaining_percent", "0%".into()),
            ("weekly_quota_remaining_percent", "25%".into()),
        ]
    );
}
