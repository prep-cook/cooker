//! Configuration loading, replayed from the Go recordings.

use super::*;

/// The config text for one `yaml_bools` fixture case (same templates as Go's).
fn scalar_case_yaml(field: &str, spelling: &str) -> String {
    match field {
        "observability.logs.debug" => format!("config-version: 8\nobservability:\n  logs:\n    debug: {spelling}\n"),
        _ => format!("config-version: 8\nserver:\n  host: {spelling}\n"),
    }
}

#[test]
fn yaml_bool_spellings_and_durations_load_like_go() {
    // The recording also covers Go's plugin entries, which cooker does not have.
    let cases: Vec<&Value> = fixture()["yaml_bools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["field"] != "plugins.configs.x.enabled")
        .collect();
    assert_eq!(cases.len(), 78);
    for case in cases {
        let (field, spelling) = (case["field"].as_str().unwrap(), case["spelling"].as_str().unwrap());
        let at = format!("{field}: {spelling}");
        let parsed = Config::parse(&scalar_case_yaml(field, spelling));
        assert_eq!(
            parsed.is_err(),
            case["error"] == true,
            "{at}: {:?}",
            parsed.as_ref().err()
        );
        let Ok(cfg) = parsed else { continue };
        let flag = |path: &[&str]| {
            path.iter()
                .try_fold(&cfg.document, |node, part| node.get(*part))
                .and_then(serde_yaml_ng::Value::as_bool)
                .unwrap_or(false)
        };
        let got = match field {
            "observability.logs.debug" => json!(flag(&["observability", "logs", "debug"])),
            _ => json!(cfg.host),
        };
        assert_eq!(got, case["value"], "{at}");
    }
}

/// Go's typed decoding (`typed_scalars` in the fixture): load errors match; int fields
/// truncate floats.
#[test]
fn typed_scalars_load_like_go() {
    let hash = bcrypt::hash("fake-secret", 4).unwrap();
    // The recording also covers Go's plugin entries, which cooker does not have.
    let cases: Vec<&Value> = fixture()["typed_scalars"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| !c["yaml"].as_str().unwrap().contains("plugins:"))
        .collect();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let parsed = Config::parse(&case["yaml"].as_str().unwrap().replace("$HASH", &hash));
        assert_eq!(
            parsed.is_err(),
            case["error"] == true,
            "{name}: {:?}",
            parsed.as_ref().err()
        );
        let Ok(cfg) = parsed else { continue };
        assert_eq!(json!(cfg.routing.retry.request_retry), case["request_retry"], "{name}");
    }
}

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
        let logs = |key: &str| {
            cfg.document
                .get("observability")
                .and_then(|o| o.get("logs"))
                .and_then(|l| l.get(key))
                .and_then(serde_yaml_ng::Value::as_bool)
                .unwrap_or(false)
        };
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
            "request-retry": cfg.routing.retry.request_retry,
            "max-retry-interval": cfg.routing.retry.max_retry_interval,
            "debug": logs("debug"),
            "request-log": logs("request-log"),
            "claude": claude,
        });
        assert_eq!(&got, want, "{name}");
    }
}

/// Go records OAuth-only fields by legacy name; cooker by v8 path. Go's prefix
/// table for `oauth.providers` (internal/config/config_v8.go buildV8Paths) maps them.
/// Since Go 52d5507d, the shared Codex, Claude and xAI settings live under
/// `upstream.*`, and Go records only fields whose current path stays under
/// `oauth.providers.` (config_v8.go:259-264).
#[test]
fn oauth_only_presence_matches_go() {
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
    let cases = fixture()["oauth_only"].as_array().unwrap().clone();
    assert_eq!(cases.len(), 5);
    for case in &cases {
        let yaml = case["yaml"].as_str().unwrap();
        let want: std::collections::BTreeSet<String> = case["fields"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f.as_str().unwrap())
            // cooker removed the relay's `ws-auth` switch; only relay keys register.
            .filter(|f| *f != "ws-auth")
            .map(to_v8)
            .collect();
        assert_eq!(Config::parse(yaml).unwrap().oauth_only, want, "{yaml}");
    }
    // Go `ForAPIKey`: those fields read as zero for API-key credentials; the shared
    // `upstream.codex` value stays.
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
