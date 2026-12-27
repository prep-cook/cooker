//! Replays tests/fixtures/codex_catalog_go.json.gz, written by Go's catalog builder at
//! v8.0.35 with the registry facts it looked up (tests/reference/codex_catalog/README.md).

use super::*;
use ck_provider::registry::codex_client_models::{CLIENT_MODELS_JSON, validate};
use serde_json::Value;

fn fixture() -> Value {
    use std::io::Read;
    let gz = include_bytes!("../tests/fixtures/codex_catalog_go.json.gz");
    let mut text = String::new();
    flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

struct Recorded<'a>(&'a Value);

fn facts(v: &Value) -> Option<ModelFacts> {
    if v.is_null() {
        return None;
    }
    let s = |k: &str| v[k].as_str().unwrap_or_default().to_owned();
    let strings = |k: &str| {
        v[k].as_array()
            .map(|a| a.iter().map(|x| x.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default()
    };
    Some(ModelFacts {
        id: s("id"),
        kind: s("type"),
        owned_by: s("owned_by"),
        display_name: s("display_name"),
        description: s("description"),
        context_length: v["context_length"].as_i64().unwrap_or_default(),
        metadata_model_id: s("metadata_model_id"),
        thinking: (!v["thinking"].is_null()).then(|| serde_json::from_value(v["thinking"].clone()).unwrap()),
        explicit_thinking: v["explicit_thinking"].as_bool().unwrap_or_default(),
        input_modalities: strings("input_modalities"),
        explicit_input_modalities: v["explicit_input_modalities"].as_bool().unwrap_or_default(),
    })
}

impl Registry for Recorded<'_> {
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelFacts> {
        let key = match provider {
            Some(p) => format!("{id}|{p}"),
            None => id.to_owned(),
        };
        let recorded = self.0["lookups"]
            .get(&key)
            .unwrap_or_else(|| panic!("Go never looked up {key:?}"));
        facts(recorded)
    }

    fn providers(&self, id: &str) -> Vec<String> {
        self.0["providers"][id]
            .as_array()
            .map(|a| a.iter().map(|p| p.as_str().unwrap().to_owned()).collect())
            .unwrap_or_default()
    }

    fn web_search(&self, id: &str) -> Option<bool> {
        self.0["web_search"][id].as_bool()
    }
}

#[test]
fn catalogs_match_go() {
    let fixture = fixture();
    let available: Vec<Map> = fixture["available"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| GoValue::from_json(m).into_object().expect("an object"))
        .collect();
    let registry = Recorded(&fixture);
    let patch_table = &fixture["apply_patch"];
    let patch = |id: &str| patch_table[id].as_bool().unwrap_or(false);
    let search_table = &fixture["tool_search"];
    let search = |id: &str| search_table[id].as_bool().unwrap_or(false);
    let vectors = fixture["vectors"].as_array().unwrap();
    assert_eq!(vectors.len(), 6);
    for v in vectors {
        let capability: Option<&dyn Fn(&str) -> bool> = if v["apply_patch"] == true { Some(&patch) } else { None };
        let tool_search: Option<&dyn Fn(&str) -> bool> = if v["tool_search"] == true { Some(&search) } else { None };
        let out = build_response(
            &available,
            &registry,
            capability,
            tool_search,
            v["optimize"].as_bool().unwrap(),
            v["version"].as_str().unwrap(),
            &Metadata::new(),
        );
        let got = String::from_utf8(marshal_compact(&out)).unwrap();
        let mut want: Value = serde_json::from_str(v["out"].as_str().unwrap()).unwrap();
        // Go advertises the template's verbosity for every model; here only Codex models have one.
        for model in want["models"].as_array_mut().unwrap() {
            if !capabilities::pure_codex(model["slug"].as_str().unwrap(), &registry) {
                model["support_verbosity"] = false.into();
                model["default_verbosity"] = Value::Null;
            }
        }
        let want = String::from_utf8(marshal_compact(&GoValue::from_json(&want))).unwrap();
        if got != want {
            let (g, w): (Value, Value) = (
                serde_json::from_str(&got).unwrap(),
                serde_json::from_str(&want).unwrap(),
            );
            for (gm, wm) in g["models"]
                .as_array()
                .unwrap()
                .iter()
                .zip(w["models"].as_array().unwrap())
            {
                assert_eq!(gm, wm, "version {:?}: model {}", v["version"], wm["slug"]);
            }
            assert_eq!(got, want, "version {:?}", v["version"]);
        }
    }
}

/// Resolved metadata replaces what a synthesized entry has only from the generic
/// template, and never what the listed model says itself.
#[test]
fn metadata_replaces_only_what_the_generic_template_says() {
    let no_facts = serde_json::json!({"lookups": {"bare": null, "configured": null, "unknown": null}});
    let available: Vec<Map> = [
        serde_json::json!({"id": "bare"}),
        serde_json::json!({"id": "configured", "max_context_length": 5000}),
        serde_json::json!({"id": "unknown"}),
    ]
    .iter()
    .map(|m| GoValue::from_json(m).into_object().expect("an object"))
    .collect();
    let fill = || {
        vec![crate::metadata::ListingEdit {
            key: "context_length",
            known: &["context_length"],
            value: Some(200_000.into()),
            replace: false,
        }]
    };
    let metadata = Metadata::from([("bare".to_owned(), fill()), ("configured".to_owned(), fill())]);
    let out = build_response(&available, &Recorded(&no_facts), None, None, false, "", &metadata);
    let out: Value = serde_json::from_slice(&marshal_compact(&out)).unwrap();
    let context = |slug: &str| {
        let models = out["models"].as_array().unwrap();
        let entry = models.iter().find(|m| m["slug"] == slug).unwrap();
        (entry["context_window"].clone(), entry["max_context_window"].clone())
    };
    assert_eq!(context("bare"), (200_000.into(), 200_000.into()));
    assert_eq!(context("configured"), (5000.into(), 5000.into()));
    assert_eq!(context("unknown"), (272_000.into(), 272_000.into()));
}

#[test]
fn validation_matches_go() {
    let fixture = fixture();
    for case in fixture["validation"].as_array().unwrap() {
        let want = case["err"].as_str().unwrap();
        let got = validate(case["in"].as_str().unwrap().as_bytes())
            .err()
            .unwrap_or_default();
        if want.starts_with("decode Codex client model catalog:") {
            // encoding/json's wording differs; the prefix and the failure match.
            assert!(got.starts_with("decode Codex client model catalog:"), "{got}");
        } else {
            assert_eq!(got, want, "{}", case["in"]);
        }
    }
    assert!(validate(CLIENT_MODELS_JSON.as_bytes()).is_ok());
    // Since e240bd84 a catalog without `gpt-5.5` is valid; its first model becomes the
    // default template.
    let other = r#"{"models":[{"slug":"other","display_name":"a","description":"b","base_instructions":"c","minimal_client_version":"0","visibility":"list","default_reasoning_level":"low","context_window":1,"max_context_window":5,"priority":0,"supported_reasoning_levels":[{"effort":"low"}]}]}"#;
    assert_eq!(validate(other.as_bytes()), Ok(()));
}

#[test]
fn versions_compare_like_go() {
    assert!(extended_levels(""));
    assert!(extended_levels("garbage"));
    assert!(extended_levels("0.144.0"));
    assert!(extended_levels("V0.144.0-rc1"));
    assert!(!extended_levels("0.143.99"));
    assert!(!extended_levels("0.143"));
    assert!(extended_levels("0.144"));
    // Go cuts at the first `-` or `+` before parsing, so only a bad part fails.
    assert_eq!(compare_versions("1.-2", "1"), Some(0));
    assert_eq!(compare_versions("1.x", "1"), None);
}

#[test]
fn video_models_stay_hidden_from_codex() {
    for id in [
        "grok-imagine-video",
        "grok-imagine-video-1.5",
        "grok-imagine-video-1.5-lite",
        "xai/grok-imagine-video-1.5-lite",
    ] {
        assert!(image_or_video(id), "{id}");
    }
}

#[test]
fn oversized_templates_are_refused() {
    assert_eq!(check_template_sizes(CLIENT_MODELS_JSON.as_bytes()), Ok(()));
    let catalog = |key: &str, len: usize| format!(r#"{{"models":[{{"slug":"a","{key}":"{}"}}]}}"#, "x".repeat(len));
    // Instructions are not copied into synthesized entries, so they may be longer.
    assert_eq!(
        check_template_sizes(catalog("base_instructions", MAX_COPIED_FIELDS * 4).as_bytes()),
        Ok(())
    );
    assert!(check_template_sizes(catalog("base_instructions", MAX_TEMPLATE).as_bytes()).is_err());
    assert!(check_template_sizes(catalog("extra", MAX_COPIED_FIELDS).as_bytes()).is_err());
}
