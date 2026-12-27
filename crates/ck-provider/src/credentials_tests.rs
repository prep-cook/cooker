//! The expected IDs are Go's `StableIDGenerator` formula
//! (`kind:sha256(kind, \0part...)[:12]`) computed with Python's hashlib, not by this code.

use super::*;

fn creds(text: &str) -> Vec<Credential> {
    from_config(&Config::parse(text).unwrap())
}

const GO_ORDER_CONFIG: &str = "api-keys:
  openai-compatibility:
    - name: no-url
      keys: []
      models: [{name: x}]
    - name: ' Up-A '
      base-url: http://a/v1
      prefix: /team-a/
      priority: 3
      disable-cooling: false
      request-retry: 2
      request-scoped-errors: [{status: 429, match: [quota], action: next}]
      keys:
        - {api-key: ka, weight: 5}
        - {api-key: kb, weight: -3}
        - {api-key: ka}
      models:
        - {name: m1, alias: fast, max-context-length: 8}
        - {name: m2}
    - name: gone
      base-url: http://g/v1
      disabled: true
      keys: []
    - base-url: http://c/v1
      keys: []
";

#[test]
fn every_key_is_a_credential_in_go_order() {
    let got = creds(GO_ORDER_CONFIG);
    let ids: Vec<&str> = got.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "openai-compatibility:up-a:cc66c6c95cc0",
            "openai-compatibility:up-a:b8cd8cd0d39e",
            "openai-compatibility:up-a:cc66c6c95cc0-1",
            "openai-compatibility:openai-compatibility:2510ebbdfdb3",
        ]
    );
    let a = &got[0];
    assert_eq!(
        (a.provider.as_str(), a.label.as_str()),
        ("openai-compatible-up-a", "Up-A")
    );
    assert_eq!(
        a.source,
        Source::Config {
            section: "openai-compatibility".into(),
            index: 0,
        }
    );
    let attrs = |c: &Credential| -> Vec<(String, String)> { c.attributes.clone().into_iter().collect() };
    assert_eq!(
        attrs(a),
        [
            ("api_key", "ka"),
            ("base_url", "http://a/v1"),
            ("compat_name", "Up-A"),
            ("config_index", "0"),
            ("prefix", "team-a"),
            ("priority", "3"),
            ("provider_key", "openai-compatible-up-a"),
            ("source", "config:up-a[cc66c6c95cc0]"),
            ("weight", "5"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
    );
    assert_eq!(got[1].attributes["weight"], "0", "negative weights clamp to 0");
    assert!(!got[2].attributes.contains_key("weight"));
    assert_eq!(
        serde_json::Value::Object(a.metadata.clone()),
        serde_json::json!({
            "disable_cooling": false,
            "request_retry": 2,
            "request_scoped_errors": [{"status": 429, "match": ["quota"], "action": "next"}],
            "model_aliases": [{"name": "m1", "alias": "fast"}],
            "models": [{"name": "m1", "alias": "fast", "max-context-length": 8}, {"name": "m2"}],
        })
    );
    // The disabled entry keeps index 1, so the nameless one is 2.
    let c = &got[3];
    assert_eq!(c.attributes["config_index"], "2");
    assert_eq!((c.provider.as_str(), c.label.as_str()), ("openai-compatibility", ""));
    assert!(!c.attributes.contains_key("api_key") && !c.attributes.contains_key("prefix"));
    assert!(c.metadata.is_empty());
}

/// The provider name lowercases with Go's Unicode tables (`go_lower`), not with
/// Rust's lowercase (owner 2026-11-19).
#[test]
fn provider_names_lowercase_like_go() {
    let got =
        creds("api-keys:\n  openai-compatibility:\n    - {name: ΣA, base-url: http://d/v1, keys: [{api-key: k}]}\n");
    assert_eq!(got[0].id, "openai-compatibility:σa:f6e37c8b49ba");
    assert_eq!(got[0].provider, "openai-compatible-σa");
    for (name, provider) in [
        (" My-Up ", "openai-compatible-my-up"),
        ("OpenAI-Compatible-X", "openai-compatible-x"),
        ("openai-compatibility", "openai-compatibility"),
        ("", "openai-compatibility"),
        // Go's CaseRanges map U+0130 to `i`; a single-character Rust rule would keep `İ`
        // (Rust's own lowercase is two characters).
        ("İ", "openai-compatible-i"),
        // The Kelvin sign lowers to `k`.
        ("İX", "openai-compatible-ix"),
        ("\u{212A}", "openai-compatible-k"),
    ] {
        assert_eq!(openai_compat_provider(name), provider, "{name:?}");
    }
    for (prefix, want) in [(" /a/ ", "a"), ("a/b", ""), ("", "")] {
        assert_eq!(normalize_prefix(prefix), want, "{prefix:?}");
    }
}

/// The single-upstream example config is one credential with the attributes the relay
/// reads and no client key; an entry without a key value is one credential without
/// `api_key`.
#[test]
fn the_example_upstream_is_one_credential() {
    let got = creds(include_str!("../../ck-config/tests/fixtures/slice-1.yaml"));
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].provider, "openai-compatible-mock");
    let attributes = &got[0].attributes;
    for (name, value) in [
        ("api_key", "sk-mock-upstream"),
        ("base_url", "http://127.0.0.1:18081/v1"),
        ("compat_name", "mock"),
        ("provider_key", "openai-compatible-mock"),
    ] {
        assert_eq!(attributes[name], value, "{name}");
    }
    for client in ["legacy-key", "demo-key"] {
        assert!(attributes.values().all(|v| v != client));
    }
    const UPSTREAM: &str = "api-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";
    for (from, to) in [
        // A missing or null `keys` is refused at load.
        ("[{api-key: sk-up}]", "[]"),
        ("{api-key: sk-up}", "{api-key: ''}"),
        ("{api-key: sk-up}", "{api-key: '  '}"),
        ("{api-key: sk-up}", "{}"),
    ] {
        let text = UPSTREAM.replace(from, to);
        assert_ne!(text, UPSTREAM, "{from} -> {to}");
        let got = creds(&text);
        assert_eq!(got.len(), 1, "{to}");
        assert!(
            !got[0].attributes.contains_key("api_key"),
            "{to}: {:?}",
            got[0].attributes
        );
        assert_eq!(got[0].attributes["base_url"], "http://127.0.0.1:9/v1");
    }
    assert_eq!(creds(UPSTREAM)[0].attributes["api_key"], "sk-up");
}

/// Go `buildCodexConfigModels`: name-only entries register under their name, an
/// alias with its display name.
#[test]
fn config_models_reach_the_registry_like_go() {
    let cfg = Config::parse(
        "api-keys:\n  codex:\n    - base-url: https://c.example.invalid\n      models: [{name: gpt-name-only}, {name: gpt-real, alias: friendly, display-name: Friendly}]\n      keys: [{api-key: k}]\n",
    )
    .unwrap();
    let creds = from_config(&cfg);
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    let ids = |provider: &str| -> Vec<(String, String)> {
        let c = creds.iter().find(|c| c.provider == provider).unwrap();
        crate::registry::dynamic::models_for(&cfg, &aliases, c, 0)
            .into_iter()
            .map(|m| (m.id, m.display_name))
            .collect()
    };
    assert_eq!(
        ids("codex"),
        [
            ("gpt-name-only".to_owned(), "gpt-name-only".to_owned()),
            ("friendly".to_owned(), "Friendly".to_owned())
        ]
    );
}

/// The models `c` lists, with the members the Go fixture records.
fn listed_models(
    cfg: &Config,
    aliases: &std::collections::HashMap<String, Vec<crate::registry::dynamic::OAuthAlias>>,
    c: &Credential,
) -> Vec<Json> {
    crate::registry::dynamic::models_for(cfg, aliases, c, 0)
        .into_iter()
        .map(|m| {
            let mut out = serde_json::json!({"id": m.id, "metadata_model_id": m.metadata_model_id,
                "display_name": m.display_name, "owned_by": m.owned_by, "type": m.kind,
                "user_defined": m.user_defined, "thinking": m.thinking.is_some()});
            if let Some(t) = &m.thinking {
                for (k, v) in [
                    ("levels", Json::from(t.levels.clone())),
                    ("min", Json::from(t.min)),
                    ("max", Json::from(t.max)),
                    ("zero", Json::from(t.zero_allowed)),
                    ("dynamic", Json::from(t.dynamic_allowed)),
                ] {
                    if !(v == 0 || v == false || v.as_array().is_some_and(Vec::is_empty)) {
                        out[k] = v;
                    }
                }
            }
            out
        })
        .collect()
}

/// Go d9451cb6 (tests/reference/vertex_openapi_models): an auth file's
/// `model_aliases` attribute (now also from `models`, a list Go drops whole when an
/// entry does not decode) and `openapi_models` attribute, the models it registers
/// (a Vertex file adds the partner models it names and the OAuth alias targets),
/// the upstream model of each request, and AuthKind / AccountInfo for service
/// accounts and Sign in with ChatGPT sections.
#[test]
fn vertex_openapi_models_follow_go() {
    use crate::registry::dynamic;
    let go: Json = serde_json::from_str(include_str!("../tests/fixtures/vertex_openapi_models_go.json")).unwrap();
    let cfg = Config::parse(go["yaml"].as_str().unwrap()).unwrap();
    let aliases = dynamic::global_aliases(&cfg);
    let dir = Path::new("/auths");
    for f in go["files"].as_array().unwrap() {
        let name = f["name"].as_str().unwrap();
        let path = dir.join(format!("{name}.json"));
        let c = from_file(&cfg, dir, &path, f["body"].as_str().unwrap().as_bytes())
            .unwrap()
            .unwrap();
        let attrs: BTreeMap<&str, &str> = ["model_aliases", "openapi_models", "auth_kind", "excluded_models"]
            .into_iter()
            .filter_map(|k| Some((k, c.attributes.get(k)?.as_str())))
            .collect();
        assert_eq!(
            serde_json::to_value(&attrs).unwrap(),
            f["attributes"],
            "{name}: attributes"
        );
        let mut models = listed_models(&cfg, &aliases, &c);
        // The Go snapshot predates these catalog entries; they come with the ones it has.
        let has = |models: &[Json], id: &str| models.iter().filter(|m| m["id"] == id).count();
        for (later, known) in [
            ("claude-opus-5-6", "claude-opus-5-5"),
            ("claude-sonnet-5-6", "claude-sonnet-5-5"),
            ("claude-fable-5-2", "claude-sonnet-5-5"),
            ("gemini-nano-banana-3", "gemini-2.5-flash"),
            ("gemini-omni-1.2-flash", "gemini-2.5-flash"),
            ("gemini-4-carbon", "gemini-2.5-flash"),
            ("gemini-4-hydrogen", "gemini-2.5-flash"),
            ("gemini-4-neon", "gemini-2.5-flash"),
        ] {
            assert_eq!(has(&models, later), has(&models, known), "{name}: {later}");
            models.retain(|m| m["id"] != later);
        }
        models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        assert_eq!(Json::Array(models.clone()), f["models"], "{name}: models");
        for e in f["exec"].as_array().unwrap() {
            let request = e["request"].as_str().unwrap();
            let (upstream, _) = dynamic::execution_models(&aliases, &c, request);
            let upstream = upstream.first().map_or(request, String::as_str);
            assert_eq!(upstream, e["upstream"], "{name}: {request}");
            let supports = models
                .iter()
                .any(|m| m["id"].as_str().unwrap().go_eq_fold(request.trim()));
            assert_eq!(supports, e["supports"], "{name}: supports {request}");
        }
    }
    for a in go["accounts"].as_array().unwrap() {
        let meta: Map<String, Json> = serde_json::from_str(a["metadata"].as_str().unwrap()).unwrap();
        let c = Credential {
            id: "x".into(),
            provider: "vertex".into(),
            source: Source::File(dir.join("x.json")),
            disabled: false,
            label: String::new(),
            attributes: BTreeMap::new(),
            metadata: meta,
            revision: 0,
        };
        let (kind, value) = dynamic::account_info(&c);
        assert_eq!(
            dynamic::auth_kind(&c).unwrap_or_default(),
            a["kind"],
            "{}",
            a["metadata"]
        );
        assert_eq!(
            (kind, value.as_str()),
            (a["type"].as_str().unwrap(), a["value"].as_str().unwrap()),
            "{}",
            a["metadata"]
        );
    }
}

/// Go v8.0.35 `buildVertexCompatConfigModels` after the config load's sanitizer
/// (tests/reference/vertex_models): a model without an alias registers under its
/// trimmed name, one without a name is dropped, and the first ID wins case-blind.
/// The entry is not OpenAI-compatible although it carries a `provider_key`.
#[test]
fn vertex_config_models_follow_go() {
    let go: Json = serde_json::from_str(include_str!("../tests/fixtures/vertex_models_go.json")).unwrap();
    let cfg = Config::parse(go["yaml"].as_str().unwrap()).unwrap();
    let creds = from_config(&cfg);
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    let vertex = creds.iter().find(|c| c.provider == "vertex").unwrap();
    let got: Vec<Json> = crate::registry::dynamic::models_for(&cfg, &aliases, vertex, 0)
        .into_iter()
        .map(|m| {
            serde_json::json!({"id": m.id, "metadata_model_id": m.metadata_model_id,
                "display_name": m.display_name, "owned_by": m.owned_by, "type": m.kind})
        })
        .collect();
    assert_eq!(Json::Array(got), go["models"]);

    // Go `executionModelCandidatesWithAlias`: the upstream model each request
    // executes as. `v-only` runs as `v3` (whose alias it is) although it registers
    // as the alias-less `v-only`.
    let exec = &go["execution"];
    let cfg = Config::parse(exec["yaml"].as_str().unwrap()).unwrap();
    let creds = from_config(&cfg);
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    for case in exec["cases"].as_array().unwrap() {
        let key = case["api_key"].as_str().unwrap();
        let c = creds
            .iter()
            .find(|c| c.attributes.get("api_key").map(String::as_str) == Some(key))
            .unwrap();
        let request = case["request"].as_str().unwrap();
        let (got, _) = crate::registry::dynamic::execution_models(&aliases, c, request);
        assert_eq!(Json::from(got), case["upstream"], "{key} {request:?}");
    }
}

/// yaml.v3 reads a plain scalar into a string field as its text, so a model name or
/// alias written as a number or boolean (`0x1F`, `1.50`, `007`, `true`, aliased or
/// merged in too) registers and executes as written, and so do exclusions and OAuth
/// model aliases (tests/reference/scalar_model_names).
#[test]
fn scalar_model_names_keep_their_yaml_text() {
    let go: Json = serde_json::from_str(include_str!("../tests/fixtures/scalar_model_names_go.json")).unwrap();
    for section in ["yaml", "lists"] {
        let cfg = Config::parse(go[section]["yaml"].as_str().unwrap()).unwrap();
        let aliases = crate::registry::dynamic::global_aliases(&cfg);
        // Exclusions and OAuth model aliases, where Go has them.
        if let Some(want) = go[section].get("oauth-excluded-models") {
            assert_eq!(serde_json::to_value(oauth_excluded(&cfg)).unwrap(), *want, "{section}");
        }
        if let Some(want) = go[section].get("oauth-model-alias") {
            let got: HashMap<&String, Vec<[&String; 2]>> = aliases
                .iter()
                .map(|(channel, entries)| (channel, entries.iter().map(|e| [&e.name, &e.alias]).collect()))
                .collect();
            assert_eq!(serde_json::to_value(got).unwrap(), *want, "{section}");
        }
        let mut got = serde_json::Map::new();
        for c in from_config(&cfg) {
            let models: Vec<Json> = crate::registry::dynamic::models_for(&cfg, &aliases, &c, 0)
                .into_iter()
                .map(|m| {
                    let upstream = crate::registry::dynamic::execution_models(&aliases, &c, &m.id)
                        .0
                        .remove(0);
                    serde_json::json!([m.id, upstream])
                })
                .collect();
            got.insert(c.attributes["api_key"].clone(), models.into());
        }
        assert_eq!(Json::Object(got), go[section]["models"], "{section}");
    }
    // A payload rule's model name is a Go string too, but its params are untyped:
    // a `models` list nested in them keeps its YAML types.
    let doc = ck_config::config_value(
        "requests:\n  payload:\n    override:\n      - models: [{name: 7}]\n        params: {metadata: {models: [{name: 123, alias: false}]}}\n",
    )
    .unwrap();
    let rule = &doc["requests"]["payload"]["override"][0];
    assert_eq!(rule["models"][0]["name"], Value::from("7"));
    let nested = &rule["params"]["metadata"]["models"][0];
    assert_eq!(
        (&nested["name"], &nested["alias"]),
        (&Value::from(123), &Value::from(false))
    );
}

/// Go `resolveAPIKeyConfig`: `config_index` binds exactly even when an earlier
/// entry has the same key and base URL (differing only by headers), and a stale
/// index falls back to matching.
#[test]
fn resolve_api_key_entry_prefers_the_matching_config_index() {
    let cfg = Config::parse(
        "api-keys:\n  gemini:\n    - base-url: https://g.example.invalid\n      headers: {X-A: one}\n      models: [{name: first}]\n      keys: [{api-key: same}]\n    - base-url: https://g.example.invalid\n      headers: {X-A: two}\n      models: [{name: second}]\n      keys: [{api-key: same}]\n",
    )
    .unwrap();
    let entries = api_key_entries(&cfg, "gemini");
    assert_eq!(entries.iter().map(|e| e.index).collect::<Vec<_>>(), [0, 1]);
    let creds = from_config(&cfg);
    assert_eq!(creds.len(), 2);
    let second = &creds[1];
    assert_eq!(second.attributes["config_index"], "1");
    let bound = resolve_api_key_entry(&cfg, "gemini", second).unwrap();
    assert_eq!((bound.index, bound.models[0]["name"].as_str()), (1, Some("second")));
    let mut stale = second.clone();
    stale.attributes.insert("config_index".into(), "9".into());
    assert_eq!(resolve_api_key_entry(&cfg, "gemini", &stale).unwrap().index, 0);
    assert!(api_key_entries(&cfg, "openai-compatibility").is_empty());
}

/// Go `proxyURLFromAPIKeyConfig`: the first matching entry wins, so a repeated key
/// takes the earlier entry's `direct`, and compat keys match by name then key.
#[test]
fn api_key_config_proxy_takes_the_first_matching_entry() {
    let cfg = Config::parse(
        "api-keys:\n  claude:\n    - base-url: https://c.example.invalid\n      proxy-url: direct\n      keys: [{api-key: dup}]\n    - base-url: https://c.example.invalid\n      keys: [{api-key: dup, prefix: second}]\n  openai-compatibility:\n    - name: Off\n      disabled: true\n      base-url: https://o.example.invalid\n      keys: [{api-key: k, proxy-url: socks5://off.example.invalid:1}]\n    - name: One\n      base-url: https://o.example.invalid\n      keys: [{api-key: k, proxy-url: http://one.example.invalid:1}]\n",
    )
    .unwrap();
    let creds = from_config(&cfg);
    let second = creds
        .iter()
        .find(|c| c.attributes.get("prefix").map(String::as_str) == Some("second"))
        .unwrap();
    assert_eq!(second.attributes.get("proxy_url"), None);
    assert_eq!(api_key_config_proxy(&cfg, second), "direct");
    let compat = creds.iter().find(|c| c.attributes.contains_key("compat_name")).unwrap();
    assert_eq!(api_key_config_proxy(&cfg, compat), "http://one.example.invalid:1");
}

/// Go `TestExtractExcludedModelsFromMetadata`.
#[test]
fn excluded_models_read_from_credential_metadata() {
    let read = |json: &str| {
        let meta: Map<String, Json> = serde_json::from_str(json).unwrap();
        excluded_models_from_metadata(&meta)
    };
    let ok = |json: &str, want: &[&str]| {
        assert_eq!(
            read(json),
            (want.iter().map(|s| s.to_string()).collect(), None),
            "{json}"
        )
    };
    ok("{}", &[]);
    ok(r#"{"excluded_models":null}"#, &[]);
    ok(r#"{"excluded_models":[" a ","","b"]}"#, &["a", "b"]);
    ok(
        r#"{"excluded_models":" gemini-pro-agent , ,gemini-3-flash"}"#,
        &["gemini-pro-agent", "gemini-3-flash"],
    );
    ok(r#"{"excluded_models":"  "}"#, &[]);
    ok(r#"{"excluded-models":"a,b"}"#, &["a", "b"]);
    ok(r#"{"excluded_models":[],"excluded-models":["legacy"]}"#, &[]);
    for (json, want, error) in [
        (
            r#"{"excluded_models":123}"#,
            &[][..],
            "metadata excluded_models must be a string array, got float64",
        ),
        (
            r#"{"excluded-models":true}"#,
            &[],
            "metadata excluded-models must be a string array, got bool",
        ),
        (
            r#"{"excluded_models":{}}"#,
            &[],
            "metadata excluded_models must be a string array, got map[string]interface {}",
        ),
        (
            r#"{"excluded_models":["a",123," b ",false]}"#,
            &["a", "b"],
            "metadata excluded_models[1] must be a string, got float64",
        ),
        (
            r#"{"excluded_models":[null]}"#,
            &[],
            "metadata excluded_models[0] must be a string, got <nil>",
        ),
    ] {
        let want: Vec<String> = want.iter().map(|s: &&str| s.to_string()).collect();
        assert_eq!(read(json), (want, Some(error.to_owned())), "{json}");
    }
}

/// Go's synthesizer lowercases with `strings.ToLower`, which maps U+0130 (İ) to a
/// plain `i`; Rust's `to_lowercase` would give `i` plus a combining dot. Expected
/// values are Go's: `strings.ToLower("HİGH") == "high"`.
#[test]
fn file_type_and_exclusions_lowercase_like_go() {
    let cfg = Config::default();
    let raw = r#"{"type":"HİGH","excluded_models":["MİNİ"]}"#;
    let c = from_file(&cfg, Path::new("/auth"), Path::new("/auth/a.json"), raw.as_bytes())
        .unwrap()
        .unwrap();
    assert_eq!(c.provider, "high");
    assert_eq!(c.attributes.get("excluded_models").map(String::as_str), Some("mini"));
}

/// Go `TestSynthesizeAuthFileKeepsCredentialWithInvalidExcludedModels` and
/// `TestSynthesizeAuthFileDoesNotPersistGlobalOAuthExclusions`: a file credential
/// stores only its own rules, normalized, and invalid rules never drop it.
#[test]
fn file_credentials_store_only_their_own_excluded_models() {
    let cfg = Config::parse("oauth:\n  excluded-models:\n    claude: [global-model]\n").unwrap();
    let rules = |raw: &str| {
        let c = from_file(&cfg, Path::new("/auth"), Path::new("/auth/a.json"), raw.as_bytes())
            .unwrap()
            .expect("the credential still loads");
        c.attributes.get("excluded_models").cloned()
    };
    for raw in [
        r#"{"type":"claude"}"#,
        r#"{"type":"claude","excluded_models":[]}"#,
        r#"{"type":"claude","excluded_models":[" ","\t"]}"#,
        r#"{"type":"claude","excluded_models":123}"#,
        r#"{"type":"claude","excluded_models":{"x":1}}"#,
        r#"{"type":"claude","excluded_models":[null]}"#,
    ] {
        assert_eq!(rules(raw), None, "{raw}: global rules apply at registration");
    }
    let own = |raw: &str, want: &str| assert_eq!(rules(raw).as_deref(), Some(want), "{raw}");
    own(r#"{"type":"claude","excluded_models":["Own-Model"]}"#, "own-model");
    own(r#"{"type":"claude","excluded_models":["Model-A",null,1]}"#, "model-a");
    own(
        r#"{"type":"claude","excluded_models":"Model-B,model-a, MODEL-B"}"#,
        "model-a,model-b",
    );
    own(r#"{"type":"claude","excluded-models":["Alias-*"]}"#, "alias-*");
}

/// An account file of another tool may name the Kimi site in another word; reading it
/// settles the site.
#[test]
fn a_kimi_account_file_is_read_to_a_documented_site() {
    let cfg = Config::default();
    for (word, domain) in [("ai", "kimi.ai"), ("kimi-ai", "kimi.ai"), ("com", "kimi.com")] {
        let raw = format!(r#"{{"type":"kimi","domain":"{word}"}}"#);
        let c = from_file(&cfg, Path::new("/auth"), Path::new("/auth/a.json"), raw.as_bytes())
            .unwrap()
            .unwrap();
        assert_eq!(c.attributes["domain"], domain, "{word}");
        assert_eq!(
            c.attributes["base_url"],
            format!("https://api.{domain}/coding"),
            "{word}"
        );
    }
}

// The registry half of `scalar_settings_keep_their_yaml_text`; the settings half stays with
// that test in ck-config, which depends on no workspace crate. The fixture is ck-config's copy.
/// A model with a display name written as a number registers under its prefix, both as Go
/// reads them.
#[test]
fn scalar_settings_keep_their_yaml_text_in_the_registry() {
    let go: Json =
        serde_json::from_str(include_str!("../../ck-config/tests/fixtures/scalar_settings_go.json")).unwrap();
    let cfg = Config::parse(go["cases"][0]["yaml"].as_str().unwrap()).unwrap();
    let aliases = crate::registry::dynamic::global_aliases(&cfg);
    let models: Vec<(String, String)> = from_config(&cfg)
        .iter()
        .flat_map(|c| crate::registry::dynamic::models_for(&cfg, &aliases, c, 0))
        .map(|m| (m.id, m.display_name))
        .collect();
    assert!(models.contains(&("0x1F/a".into(), "1.50".into())), "{models:?}");
}

// The `auth_index` of an API-key credential seeds on
// its base URL and its key (Go `stableAuthIndex`'s `<family>:<base>+<key>`), so two keys of
// one entry never share an index, and the index is the same on every synthesis.
#[test]
fn api_key_auth_indexes_are_per_key_and_stable() {
    let text = "api-keys:\n  claude:\n    - {name: c, base-url: 'https://up.example', keys: [{api-key: sk-one}, {api-key: sk-two}]}\n  openai-compatibility:\n    - {name: o, base-url: 'http://127.0.0.1:9/v1', keys: [{api-key: sk-a}, {api-key: sk-b}], models: [{name: m}]}\n";
    let first: Vec<String> = creds(text).iter().map(auth_index).collect();
    assert_eq!(first.len(), 4);
    assert!(first.iter().all(|i| !i.is_empty()));
    let distinct: std::collections::HashSet<&String> = first.iter().collect();
    assert_eq!(distinct.len(), 4, "every key has its own index: {first:?}");
    let again: Vec<String> = creds(text).iter().map(auth_index).collect();
    assert_eq!(first, again, "the index is stable across syntheses");
}
