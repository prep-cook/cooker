//! Request shaping regressions.
use super::schema::rational;
use super::*;
/// Go v8.0.35's `NormalizeCodexToolSchemas` (57d005fe bounds, patterns, re-encoding)
/// and `NormalizeCodexToolIntegerTypes` (d7914afd paths and namespaces), byte for
/// byte.
#[test]
fn tool_schema_passes_match_go() {
    let go: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/codex_tool_schema_go.json")).unwrap();
    let expected = |case: &serde_json::Value| case.get("out").unwrap_or(&case["in"]).as_str().unwrap().to_owned();
    for case in go["schemas"].as_array().unwrap() {
        let input = case["in"].as_str().unwrap().to_owned();
        assert_eq!(normalize_tool_schemas(input), expected(case), "{}", case["name"]);
    }
    for case in go["integers"].as_array().unwrap() {
        let mut headers = HeaderMap::new();
        if let Some(ua) = case["ua"].as_str() {
            headers.insert(http::header::USER_AGENT, ua.parse().unwrap());
        }
        let out = crate::payload::normalize_codex_tool_integer_types(case["in"].as_str().unwrap().as_bytes(), &headers);
        assert_eq!(
            String::from_utf8(out.clone()).unwrap(),
            expected(case),
            "{} {:?}",
            case["name"],
            case["ua"]
        );
        // Go's tests also require a second pass to leave the output alone.
        let again = crate::payload::normalize_codex_tool_integer_types(&out, &headers);
        assert_eq!(again, out, "{} is not idempotent", case["name"]);
    }
}

/// Go v8.0.35's `ensureWebSearchToolForHistory` (e7d4c731), byte for byte.
#[test]
fn web_search_history_matches_go() {
    let go: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/fixtures/codex_web_search_history_go.json")).unwrap();
    for case in go["cases"].as_array().unwrap() {
        let mut headers = HeaderMap::new();
        if let Some(value) = case["lite_header"].as_str() {
            // Raw bytes: a non-ASCII value such as U+00A0 reaches the Lite check as sent.
            headers.insert(LITE_HEADER, HeaderValue::from_bytes(value.as_bytes()).unwrap());
        }
        let input = case["in"].as_str().unwrap();
        let want = case.get("out").unwrap_or(&case["in"]).as_str().unwrap();
        assert_eq!(
            ensure_web_search_for_history(input.to_owned(), &headers),
            want,
            "{}",
            case["name"]
        );
    }
}

/// Config models compare names and aliases with Go's EqualFold: İ does not fold to
/// i, while σ and ς fold together.
#[test]
fn config_models_compare_names_with_go_fold() {
    let headers = HeaderMap::new();
    let is_compat = |name: &str, model: &str| {
        let settings = Settings {
            key_models: [serde_json::json!({"name": name, "is-compat": true})].into(),
            ..Settings::default()
        };
        settings.is_compat(&Inbound {
            model,
            requested_model: model,
            source: Format::Codex,
            client_body: crate::codex_shape::ClientBody::Whole(b""),
            headers: &headers,
            request_path: "",
            resolved: None,
            execution_session: None,
            derived_session: None,
            principal: "",
        })
    };
    assert!(!is_compat("mİ", "mi"), "dotted İ is not i");
    assert!(is_compat("ος", "ΟΣ"), "final sigma folds");
}

#[test]
fn rationals_compare_like_big_rat() {
    assert_eq!(rational("8"), rational("8.0"));
    assert_eq!(rational("8"), rational("0.8e1"));
    assert_eq!(rational("-0.50"), rational("-5e-1"));
    assert_ne!(rational("8"), rational("80"));
    assert_eq!(rational("0.000"), "0");
}

/// `chatgpt-keep-alive` is off unless the config turns it on.
#[test]
fn chatgpt_keep_alive_is_off_unless_configured() {
    let cases = [
        ("", false),
        ("upstream:\n  codex:\n    disable-codex-cloaking: true\n", false),
        (
            "oauth:\n  providers:\n    codex:\n      chatgpt-keep-alive: false\n",
            false,
        ),
        (
            "oauth:\n  providers:\n    codex:\n      chatgpt-keep-alive: true\n",
            true,
        ),
    ];
    for (yaml, want) in cases {
        let cfg = Config::parse(yaml).unwrap();
        assert_eq!(chatgpt_keep_alive(&cfg), want, "{yaml:?}");
    }
}

/// Other items hold the first 20,000 hashed forms of a long id, so it takes the next one:
/// the SHA-256 of the id and the attempt number, as for any other id.
#[test]
fn a_long_id_takes_the_first_free_hash_behind_many_held_ones() {
    let long = format!("msg_{}", "a".repeat(4 << 20));
    let mut state = Sha256::new();
    state.update(long.as_bytes());
    let form = |digest: &[u8]| {
        let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        format!("{}_{hex}", &long[..47])
    };
    let hashed = |attempt: usize| {
        let mut state = state.clone();
        if attempt > 0 {
            state.update(format!("\0{attempt}"));
        }
        form(&state.finalize())
    };
    assert_eq!(hashed(1), form(&Sha256::digest(format!("{long}\x001"))));
    let item = |id: &str| format!(r#"{{"type":"message","id":"{id}"}}"#);
    let held: Vec<String> = (0..20_000).map(|n| item(&hashed(n))).collect();
    let body = |last: &str| format!(r#"{{"input":[{},{}]}}"#, held.join(","), item(last));
    assert!(sanitize_input_ids(body(&long)) == body(&hashed(20_000)));
}

#[test]
fn every_union_property_of_a_wide_schema_collapses() {
    let consts: Vec<String> = (0..8).map(|n| format!(r#"{{"const":{n}}}"#)).collect();
    let body = |property: &str| {
        let properties: Vec<String> = (0..20_000).map(|i| format!(r#""p{i}":{property}"#)).collect();
        format!(
            r#"{{"tools":[{{"type":"function","parameters":{{"properties":{{{}}}}}}}]}}"#,
            properties.join(",")
        )
    };
    let out = normalize_tool_schemas(body(&format!(r#"{{"anyOf":[{}]}}"#, consts.join(","))));
    assert!(out == body(r#"{"enum":[0,1,2,3,4,5,6,7]}"#));
}

/// A name with path syntax in it edits what its path finds: `x*` finds `x` before itself, and
/// `x|y` looks for `y` inside `x`.
#[test]
fn a_property_named_like_a_path_edits_what_the_path_finds() {
    let consts = |from: usize| -> Vec<String> { (from..from + 8).map(|n| format!(r#"{{"const":{n}}}"#)).collect() };
    let union = |from: usize| format!(r#"{{"anyOf":[{}]}}"#, consts(from).join(","));
    let body = |x: &str| {
        format!(
            r#"{{"tools":[{{"type":"function","parameters":{{"properties":{{"x":{x},"x*":{},"x|y":{}}}}}}}]}}"#,
            union(10),
            union(20)
        )
    };
    assert_eq!(
        normalize_tool_schemas(body(&union(0))),
        body(r#"{"enum":[10,11,12,13,14,15,16,17]}"#)
    );
}

#[test]
fn a_union_of_very_many_constants_collapses() {
    let values: Vec<String> = (0..200_000).map(|i| format!(r#""{}{i:06}""#, "v".repeat(32))).collect();
    let consts: Vec<String> = values.iter().map(|v| format!(r#"{{"const":{v}}}"#)).collect();
    let body = |property: String| {
        format!(r#"{{"tools":[{{"type":"function","parameters":{{"properties":{{"p":{property}}}}}}}]}}"#)
    };
    let out = normalize_tool_schemas(body(format!(r#"{{"oneOf":[{}]}}"#, consts.join(","))));
    assert!(out == body(format!(r#"{{"enum":[{}]}}"#, values.join(","))));
}

#[test]
fn integer_types_are_rewritten_in_a_long_type_list_and_many_input_items() {
    let mut headers = HeaderMap::new();
    headers.insert(http::header::USER_AGENT, HeaderValue::from_static("codex"));
    let rewrite = |body: &str| {
        let out = crate::payload::normalize_codex_tool_integer_types(body.as_bytes(), &headers);
        String::from_utf8(out).unwrap()
    };
    let tool = |kind: &str| {
        format!(
            r#"{{"type":"function","name":"sleep","parameters":{{"properties":{{"duration_ms":{{"type":{kind}}}}}}}}}"#
        )
    };

    let names: Vec<String> = (0..200_000).map(|i| format!(r#""t{i}""#)).collect();
    let list = |tail: &str| format!(r#"{{"tools":[{}]}}"#, tool(&format!("[{},{tail}]", names.join(","))));
    assert!(rewrite(&list(r#""number","integer""#)) == list(r#""integer""#));

    // Space around the qualified name is trimmed before the lookup, however much there is.
    let spaced = |kind: &str| {
        let wait =
            r#"{"type":"function","name":"wait_agent","parameters":{"properties":{"timeout_ms":{"type":KIND}}}}"#;
        let space = " ".repeat(300);
        format!(
            r#"{{"tools":[{{"type":"namespace","name":"{space}collaboration","tools":[{}]}}]}}"#,
            wait.replace("KIND", kind)
        )
    };
    assert_eq!(rewrite(&spaced(r#""number""#)), spaced(r#""integer""#));

    let items = |kind: &str| {
        let item = format!(r#"{{"type":"additional_tools","tools":[{}]}}"#, tool(kind));
        format!(
            r#"{{"input":[{{"type":"message","content":"{}"}}, {}]}}"#,
            "x".repeat(4 << 20),
            vec![item; 5_000].join(", ")
        )
    };
    assert!(rewrite(&items(r#""number""#)) == items(r#""integer""#));
}

#[test]
fn codex_settings_share_snapshot_rules_and_resolve_oauth_by_base_url() {
    let yaml = "oauth:
  providers:
    codex:
      header-defaults: {user-agent: custom-agent, beta-features: custom-beta}
upstream:
  codex: {orphan-delegation-compatibility: true}
client:
  codex: {optimize-multi-agent-v2: true}
requests:
  payload:
    default: [{models: [{name: first}], params: {temperature: 0.5}}]
api-keys:
  codex:
    - base-url: https://codex.example.invalid
      models: [{name: first}]
      keys: [{api-key: fixture}]
    - base-url: https://codex.example.invalid
      models: [{name: second}]
      keys: [{api-key: fixture}]
";
    let cfg = Config::parse(yaml).unwrap();
    let mut keys = crate::credentials::from_config(&cfg);
    let key = keys.pop().unwrap();
    let scoped = Settings::scoped(&cfg, &View::new(&key));
    assert_eq!(scoped.key_models[0]["name"], "second");
    assert!(scoped.default_user_agent.is_empty());
    assert!(scoped.default_beta_features.is_empty());
    assert!(scoped.client.orphan_delegation && scoped.client.optimize_multi_agent_v2);
    assert!(scoped.payload.has_defaults());
    assert!(Arc::ptr_eq(&scoped.payload, &crate::payload::Rules::of(&cfg)));

    let path = std::path::Path::new("codex.json");
    let meta = serde_json::from_value(serde_json::json!({"type": "codex", "access_token": "fixture"})).unwrap();
    let mut oauth = crate::credentials::from_document(std::path::Path::new(""), path, meta)
        .unwrap()
        .unwrap();
    oauth
        .attributes
        .insert("base_url".into(), "https://codex.example.invalid".into());
    assert!(!View::new(&oauth).api_key);
    let oauth_settings = Settings::scoped(&cfg, &View::new(&oauth));
    assert_eq!(oauth_settings.key_models[0]["name"], "first");
    assert_eq!(oauth_settings.default_user_agent, "custom-agent");
    assert_eq!(oauth_settings.default_beta_features, "custom-beta");
    assert!(Arc::ptr_eq(&scoped.payload, &oauth_settings.payload));
    assert!(Arc::ptr_eq(
        &oauth_settings.key_models,
        &Settings::scoped(&cfg, &View::new(&oauth)).key_models
    ));

    let next = Config::parse(&yaml.replace("name: second", "name: new")).unwrap();
    let updated = Settings::scoped(&next, &View::new(&key));
    assert_eq!(updated.key_models[0]["name"], "new");
    assert!(!Arc::ptr_eq(&scoped.payload, &updated.payload));
}
