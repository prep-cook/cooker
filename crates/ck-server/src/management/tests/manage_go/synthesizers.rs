//! Credentials synthesized from config and auth files.

use super::*;

/// Go's shape: prefix/proxy_url are Auth fields, hashes are not ported, and the
/// scheduler-only metadata copies are Rust additions on config-backed credentials.
fn go_shape(c: &Credential, root: &Path) -> Value {
    let mut attrs = c.attributes.clone();
    let prefix = attrs.remove("prefix").unwrap_or_default();
    let proxy = attrs.remove("proxy_url").unwrap_or_default();
    let mut meta = c.metadata.clone();
    let mut c = c.clone();
    if let Source::File(path) = &c.source {
        let rel = path.strip_prefix(root).unwrap();
        let placeholder = Path::new("/fixture-root").join(rel);
        for key in ["path", "source"] {
            attrs.insert(key.into(), placeholder.display().to_string());
        }
        c.source = Source::File(placeholder);
    } else {
        meta.remove("excluded_models");
        meta.remove("model_aliases");
        // Go's registry reads `models` from config by index; Rust carries them along.
        meta.remove("models");
    }
    c.attributes = attrs.clone();
    json!({
        "id": c.id, "provider": c.provider, "label": c.label, "prefix": prefix, "proxy_url": proxy,
        "disabled": c.disabled, "auth_index": credentials::auth_index(&c),
        "attributes": attrs, "metadata": meta,
    })
}

fn go_expected(v: &Value) -> Value {
    let mut attrs: BTreeMap<String, Value> = serde_json::from_value(v["attributes"].clone()).unwrap();
    attrs.remove("models_hash");
    attrs.remove("excluded_models_hash");
    attrs.remove("file_name");
    json!({
        "id": v["id"], "provider": v["provider"], "label": v["label"], "prefix": v["prefix"],
        "proxy_url": v["proxy_url"], "disabled": v["disabled"], "auth_index": v["auth_index"],
        "attributes": attrs, "metadata": v["metadata"],
    })
}

#[test]
fn config_and_file_credentials_match_go_synthesizers() {
    let mut compared = 0;
    for case in fixture()["synth"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let dir = std::env::temp_dir().join(format!("cooker-synth-{name}-{}", std::process::id()));
        let root = dir.join("fixture-root");
        std::fs::create_dir_all(root.join("auth")).unwrap();
        for (file, body) in case["files"].as_object().into_iter().flatten() {
            std::fs::write(root.join("auth").join(file), body.as_str().unwrap()).unwrap();
        }
        let loaded = Config::parse(case["yaml"].as_str().unwrap());
        if case["error"].is_string() {
            assert!(loaded.is_err(), "{name}: Go rejected this config");
            continue;
        }
        let mut cfg = loaded.unwrap();
        cfg.auth_dir = root.join("auth");
        let got: Vec<Value> = credentials::from_config(&cfg)
            .iter()
            .map(|c| go_shape(c, &root))
            .collect();
        let want: Vec<Value> = case["config"].as_array().unwrap().iter().map(go_expected).collect();
        assert_eq!(got, want, "{name}: config credentials");
        compared += got.len();
        let got: Vec<Value> = credentials::from_auth_dir(&cfg)
            .iter()
            .map(|c| go_shape(c, &root))
            .collect();
        let want: Vec<Value> = case["file"].as_array().unwrap().iter().map(go_expected).collect();
        assert_eq!(got, want, "{name}: file credentials");
        compared += got.len();
        let _ = std::fs::remove_dir_all(&dir);
    }
    assert_eq!(compared, 32, "every recorded Go credential was compared");
}
