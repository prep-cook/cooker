use super::{Executors, Readiness, claude};
use crate::credential::Credential;
use chrono::{TimeDelta, Utc};
use ck_config::Config;
use serde_json::json;
use std::path::Path;

fn credential(metadata: serde_json::Value) -> Credential {
    crate::credentials::from_document(
        Path::new("/auth"),
        Path::new("/auth/a.json"),
        metadata.as_object().unwrap().clone(),
    )
    .unwrap()
    .unwrap()
}

fn rfc3339(offset: chrono::Duration) -> String {
    (chrono::Utc::now() + offset).to_rfc3339()
}

fn executors() -> Executors {
    Executors {
        claude: claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: Default::default(),
    }
}

/// Requests block only on Go `ShouldPrepareRequestAuth` (Claude: an OAuth token
/// without a canonical device pool or account UUID). Expiry, even past expiry, is a
/// background refresh.
#[test]
fn only_missing_identity_blocks_requests() {
    let executors = executors();
    let cfg = Config::default();
    let pool = serde_json::json!(["a".repeat(64)]);
    let identified = |expired: String| {
        credential(serde_json::json!({
            "type": "claude",
            "access_token": "sk-ant-oat01-fake",
            "refresh_token": "fake-refresh",
            "claude_device_ids": pool,
            "account_uuid": "fake-account",
            "expired": expired,
        }))
    };
    let cases = [
        (identified(rfc3339(chrono::Duration::days(2))), Readiness::Ready),
        (identified(rfc3339(chrono::Duration::hours(1))), Readiness::RefreshSoon),
        (identified(rfc3339(-chrono::Duration::hours(1))), Readiness::RefreshSoon),
        (
            credential(serde_json::json!({
                "type": "claude",
                "access_token": "sk-ant-oat01-fake",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(-chrono::Duration::hours(1)),
            })),
            Readiness::PrepareNow,
        ),
        (
            credential(serde_json::json!({"type": "claude", "access_token": "sk-ant-api03-fake"})),
            Readiness::Ready,
        ),
        (
            credential(serde_json::json!({
                "type": "kimi",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(-chrono::Duration::hours(1)),
            })),
            Readiness::RefreshSoon,
        ),
    ];
    let antigravity = antigravity_cases();
    for (i, (c, expected)) in cases.iter().chain(&antigravity).enumerate() {
        assert_eq!(executors.readiness(c, &cfg), *expected, "case {i}");
    }
}

fn antigravity_cases() -> [(Credential, Readiness); 7] {
    // Antigravity requests wait for a project ID and a token valid five more minutes;
    // otherwise the background refresh starts thirty minutes before expiry.
    [
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::hours(5)),
            })),
            Readiness::PrepareNow,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::minutes(20)),
            })),
            Readiness::RefreshSoon,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::minutes(6)),
            })),
            Readiness::RefreshSoon,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::minutes(4)),
            })),
            Readiness::PrepareNow,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::minutes(40)),
            })),
            Readiness::PrepareNow,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "access_token": "fake-access",
            })),
            Readiness::PrepareNow,
        ),
        (
            credential(serde_json::json!({
                "type": "antigravity",
                "project_id": "proj-1",
                "access_token": "fake-access",
                "refresh_token": "fake-refresh",
                "expired": rfc3339(chrono::Duration::minutes(40)),
            })),
            Readiness::Ready,
        ),
    ]
}

/// The refresh loop sleeps until `prepare_due`: each provider's own lead before
/// expiry (Claude 4 h, Kimi 5 min), to the second, `now` once due, and nothing past
/// the horizon.
#[test]
fn prepare_due_finds_each_providers_deadline() {
    let executors = executors();
    let cfg = Config::default();
    let now = chrono::Utc::now();
    let horizon = chrono::Duration::hours(1);
    let with_expiry = |provider: &str, expiry: chrono::DateTime<chrono::Utc>| {
        credential(serde_json::json!({
            "type": provider,
            "access_token": "fake-access",
            "refresh_token": "fake-refresh",
            "expired": expiry.to_rfc3339(),
        }))
    };
    let near = |got: Option<chrono::DateTime<chrono::Utc>>, want: chrono::DateTime<chrono::Utc>| {
        let got = got.expect("due inside the horizon");
        assert!((got - want).num_milliseconds().abs() <= 1000, "{got} vs {want}");
    };
    let offset = chrono::Duration::seconds(1337);
    let claude = with_expiry("claude", now + chrono::Duration::hours(4) + offset);
    near(executors.prepare_due(&claude, &cfg, now, horizon), now + offset);
    let kimi = with_expiry("kimi", now + chrono::Duration::minutes(5) + offset);
    near(executors.prepare_due(&kimi, &cfg, now, horizon), now + offset);
    let due = with_expiry("claude", now - chrono::Duration::hours(1));
    assert_eq!(executors.prepare_due(&due, &cfg, now, horizon), Some(now));
    let later = with_expiry("claude", now + chrono::Duration::hours(6));
    assert_eq!(executors.prepare_due(&later, &cfg, now, horizon), None);
    let api_key = credential(serde_json::json!({"type": "claude", "access_token": "sk-ant-api03-fake"}));
    assert_eq!(executors.prepare_due(&api_key, &cfg, now, horizon), None);
}

#[test]
fn renewal_requires_an_input_the_provider_can_use() {
    for (metadata, renewable) in [
        (json!({"type":"claude", "refreshToken":"fake"}), true),
        (json!({"type":"claude", "refresh_token":"  "}), false),
        (json!({"type":"codex", "refresh_token":"fake"}), true),
        (
            json!({"type":"codex", "siwc":{"refresh_token":"fake", "client_id":"c"}}),
            true,
        ),
        (json!({"type":"codex", "siwc":{"refresh_token":"fake"}}), false),
        (json!({"type":"meta", "access_token":"dca:fake"}), true),
        (json!({"type":"meta", "access_token":"fake-key"}), false),
        (json!({"type":"kimi", "refresh_token":"fake"}), true),
        (json!({"type":"kimi", "refreshToken":"fake"}), false),
        (json!({"type":"xai", "refresh_token":"fake"}), true),
        (json!({"type":"copilot", "refresh_token":"fake"}), true),
        (json!({"type":"antigravity", "refresh_token":"fake"}), true),
        (json!({"type":"devin", "refresh_token":"fake"}), false),
    ] {
        assert_eq!(
            Executors::can_renew(&credential(metadata.clone())),
            renewable,
            "{metadata}"
        );
    }
}

/// Go `authHasRefreshCredential`.
#[test]
fn refresh_credentials_follow_go() {
    let executors = executors();
    let has = |m: serde_json::Value| executors.has_refresh_credential(&credential(m));
    assert!(has(serde_json::json!({"type": "claude", "refresh_token": "fake"})));
    assert!(has(serde_json::json!({"type": "kimi", "refreshToken": "fake"})));
    assert!(!has(serde_json::json!({"type": "claude", "refresh_token": "  "})));
    // A Sign in with ChatGPT partition needs its refresh token and client ID.
    assert!(has(
        serde_json::json!({"type": "codex", "siwc": {"refresh_token": "fake", "client_id": "c"}})
    ));
    assert!(!has(
        serde_json::json!({"type": "codex", "siwc": {"refresh_token": "fake"}})
    ));
    assert!(
        !has(serde_json::json!({"type": "claude", "siwc": {"refresh_token": "fake", "client_id": "c"}})),
        "SIWC is Codex's"
    );
    assert!(has(serde_json::json!({"type": "meta", "dca_token": "fake"})));
    assert!(
        !has(serde_json::json!({"type": "claude", "dca_token": "fake"})),
        "dca_token is Meta's"
    );
    let mut meta = credential(serde_json::json!({"type": "meta"}));
    assert!(!executors.has_refresh_credential(&meta));
    meta.attributes.insert("dca_token".into(), "fake".into());
    assert!(executors.has_refresh_credential(&meta));
}

#[test]
fn capped_refresh_over_the_full_codex_lead_survives_restart() {
    let start = chrono::DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    let expiry = start + TimeDelta::hours(96);
    let cfg = Config::default();
    for restart in [false, true] {
        let mut exec = executors();
        let mut c = credential(json!({
            "type":"codex", "access_token":"fake-access", "refresh_token":"fake-refresh",
            "expired":expiry.to_rfc3339(), "last_refresh":(start - TimeDelta::days(2)).to_rfc3339(),
        }));
        assert!(!exec.needs_prepare_at(&c, &cfg, start - TimeDelta::seconds(1)));
        let mut now = start;
        let mut grants = 0;
        while now < expiry {
            assert!(exec.needs_prepare_at(&c, &cfg, now));
            grants += 1;
            c.metadata.insert("last_refresh".into(), json!(now.to_rfc3339()));
            let last = now;
            if restart && grants == 2 {
                exec = executors();
                c = credential(serde_json::Value::Object(c.metadata));
                now += TimeDelta::hours(12);
            }
            now = exec.prepare_due(&c, &cfg, now, expiry - now).unwrap();
            assert!(now > last, "immediately due after refresh {grants}");
            if grants == 1 {
                assert_eq!(now, start + TimeDelta::hours(48));
            }
            if grants == 2 {
                let due = start + TimeDelta::hours(72);
                assert!((due..=due + TimeDelta::seconds(1)).contains(&now));
            }
            if now == expiry {
                assert!((TimeDelta::seconds(11)..=TimeDelta::seconds(13)).contains(&(expiry - last)));
            }
        }
        assert_eq!(grants, 15);
        assert!(exec.needs_prepare_at(&c, &cfg, expiry));
    }
}

#[test]
fn capped_refresh_tracks_codex_partitions_independently() {
    let now = Utc::now();
    let c = credential(json!({
        "type":"codex", "access_token":"outer", "refresh_token":"fake-refresh",
        "expired":(now + TimeDelta::hours(72)).to_rfc3339(), "last_refresh":now.to_rfc3339(),
        "siwc": {"access_token":"inner", "client_id":"fake-client", "refresh_token":"fake-inner",
            "expired":(now + TimeDelta::seconds(180)).to_rfc3339(),
            "last_refresh": (now - TimeDelta::seconds(60)).to_rfc3339()},
    }));
    let exec = executors();
    let cfg = Config::default();
    assert_eq!(exec.readiness(&c, &cfg), Readiness::Ready);
    let due = now + TimeDelta::seconds(60);
    assert!(!exec.needs_prepare_at(&c, &cfg, due - TimeDelta::milliseconds(1)));
    assert!(exec.needs_prepare_at(&c, &cfg, due));
    let mut extended = c;
    extended.metadata["siwc"]["expired"] = json!((due + TimeDelta::hours(1)).to_rfc3339());
    extended.metadata["siwc"]["last_refresh"] = json!(due.to_rfc3339());
    assert!(!exec.needs_prepare_at(&extended, &cfg, due + TimeDelta::minutes(54)));
    assert!(exec.needs_prepare_at(&extended, &cfg, due + TimeDelta::minutes(55)));
}

#[test]
fn capped_refresh_requires_a_usable_access_token() {
    let now = Utc::now();
    let exec = executors();
    let cfg = Config::default();
    for provider in ["codex", "kimi", "copilot", "xai", "claude"] {
        let mut c = credential(json!({
            "type":provider, "access_token":"fake-access", "refresh_token":"fake-refresh",
            "expired":(now + TimeDelta::seconds(40)).to_rfc3339(),
        }));
        assert!(exec.needs_prepare_at(&c, &cfg, now), "{provider}");
        c.metadata.insert("last_refresh".into(), json!(now.to_rfc3339()));
        assert!(
            !exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(29)),
            "{provider}"
        );
        assert!(
            exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(30)),
            "{provider}"
        );
        c.metadata.remove("access_token");
        assert!(exec.needs_prepare_at(&c, &cfg, now), "{provider}");
    }
}

#[test]
fn capped_refresh_uses_antigravity_grant_timestamp_outside_the_safety_window() {
    let now = chrono::DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    let c = credential(json!({
        "type":"antigravity", "project_id":"proj-1", "access_token":"fake-access", "refresh_token":"fake-refresh",
        "expired":(now + TimeDelta::minutes(20)).to_rfc3339(), "timestamp":now.timestamp_millis(),
    }));
    let exec = executors();
    let cfg = Config::default();
    assert!(!exec.needs_prepare_at(&c, &cfg, now + TimeDelta::minutes(9)));
    assert!(exec.needs_prepare_at(&c, &cfg, now + TimeDelta::minutes(10)));
}

#[test]
fn capped_refresh_respects_a_shorter_configured_interval() {
    let now = Utc::now();
    let mut c = credential(json!({
        "type":"kimi", "access_token":"fake-access", "refresh_token":"fake-refresh",
        "expired":(now + TimeDelta::seconds(100)).to_rfc3339(),
        "last_refresh":now.to_rfc3339(), "refresh_interval":120,
    }));
    let exec = executors();
    let cfg = Config::default();
    assert!(!exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(49)));
    assert!(exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(50)));
    c.metadata
        .insert("expired".into(), json!((now + TimeDelta::hours(1)).to_rfc3339()));
    assert!(!exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(119)));
    assert!(exec.needs_prepare_at(&c, &cfg, now + TimeDelta::seconds(120)));
}
