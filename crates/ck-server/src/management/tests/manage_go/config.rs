//! Configuration loading, replayed from the Go recordings.

use super::*;

#[test]
fn yaml_merge_keys_load_like_go() {
    for case in fixture()["yaml_merges"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let parsed = Config::parse(case["yaml"].as_str().unwrap());
        assert_eq!(
            parsed.is_err(),
            case["error"] == true,
            "{name}: {:?}",
            parsed.as_ref().err()
        );
        let Ok(cfg) = parsed else { continue };
        let want = &case["values"];
        let claude: Vec<Value> = credentials::from_config(&cfg)
            .iter()
            .filter(|c| c.provider == "claude")
            .map(|c| {
                json!({
                    "api-key": c.attributes["api_key"],
                    "priority": c.attributes.get("priority").map_or(0, |p| p.parse::<i64>().unwrap()),
                })
            })
            .collect();
        let got = json!({
            "request-retry": cfg.routing.request_retry,
            "max-retry-interval": cfg.routing.max_retry_interval.as_secs(),
            "debug": cfg.logs().debug,
            "request-log": cfg.logs().request_log,
            "claude": claude,
        });
        assert_eq!(&got, want, "{name}");
    }
}

#[test]
fn oauth_only_fields_are_tracked_and_cleared_for_api_keys() {
    const PREFIXES: &[(&str, &str)] = &[
        ("codex", "oauth.providers.codex"),
        ("codex-header-defaults", "oauth.providers.codex.header-defaults"),
        ("claude", "upstream.claude"),
        ("claude-code", "upstream.claude"),
        ("disable-claude-cloak-mode", "upstream.claude.disable-claude-cloak-mode"),
        ("claude-header-defaults", "upstream.claude.header-defaults"),
        ("antigravity", "oauth.providers.antigravity"),
        (
            "antigravity-signature-cache-enabled",
            "oauth.providers.antigravity.signature-cache-enabled",
        ),
        (
            "antigravity-signature-bypass-strict",
            "oauth.providers.antigravity.signature-bypass-strict",
        ),
        (
            "quota-exceeded.antigravity-credits",
            "oauth.providers.antigravity.antigravity-credits",
        ),
        ("xai", "upstream.xai"),
        ("devin", "oauth.providers.devin"),
    ];
    let to_v8 = |old: &str| {
        PREFIXES
            .iter()
            .find(|(p, _)| old == *p || old.starts_with(&format!("{p}.")))
            .map(|(p, current)| format!("{current}{}", &old[p.len()..]))
            .unwrap_or_else(|| panic!("no v8 prefix for {old}"))
    };
    let cases = fixture()["oauth_only"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let yaml = case["yaml"].as_str().unwrap();
        let want: std::collections::BTreeSet<String> = case["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            // The relay has no `ws-auth` setting.
            .filter(|f| *f != "ws-auth")
            .map(to_v8)
            .collect();
        assert_eq!(Config::parse(yaml).unwrap().oauth_only, want, "{yaml}");
    }
    // The API-key view clears OAuth-only fields and keeps shared upstream settings.
    let cfg = Config::parse(cases[0]["yaml"].as_str().unwrap()).unwrap();
    let view = cfg.for_api_key();
    assert_eq!(
        view.document["upstream"]["codex"]["disable-codex-cloaking"],
        serde_yaml_ng::Value::Bool(true)
    );
    let codex = &view.document["oauth"]["providers"]["codex"];
    assert_eq!(codex["header-defaults"]["user-agent"], serde_yaml_ng::Value::from(""));
    assert!(codex["live-media-relay"].get("ice-servers").is_none());
    assert!(view.oauth_only.is_empty());
}
