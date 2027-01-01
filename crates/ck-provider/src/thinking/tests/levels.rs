use super::*;

fn same_format_request<'a>(
    model: &'a str,
    format: &'a str,
    resolved: Option<Option<&'a ModelCaps>>,
) -> RequestThinking<'a> {
    RequestThinking {
        payload: None,
        original: None,
        model,
        from: format,
        to: format,
        provider: format,
        resolved,
        has_request_transformer: false,
        updates_changed: false,
    }
}

#[test]
fn reasoning_levels_snap_to_model_support() {
    for (levels, requested, expected) in [
        (&["high", "xhigh"][..], "minimal", "high"),
        (&["high", "xhigh"][..], "low", "high"),
        (&["high", "xhigh"][..], "max", "xhigh"),
        (&["high", "xhigh"][..], "high", "high"),
        (&["minimal", "high", "xhigh", "max"][..], "medium", "high"),
        (&["minimal", "high", "xhigh", "max"][..], "low", "minimal"),
        (&["high", "low"][..], "medium", "low"),
    ] {
        let info = ModelCaps {
            kind: "openai".into(),
            thinking: Some(ThinkingSupport {
                levels: levels.iter().map(|level| (*level).into()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for from in ["openai", "claude"] {
            for from_suffix in [false, true] {
                assert_eq!(
                    validate_config(Config::level(requested), Some(&info), from, "openai", from_suffix),
                    Ok(Config::level(expected)),
                    "{levels:?}: {requested}, {from}, suffix={from_suffix}"
                );
            }
        }
    }
    for (levels, input, expected) in [
        (
            &["high", "xhigh"][..],
            Config::level("ultra"),
            Ok(Config::level("xhigh")),
        ),
        (&["high", "xhigh"][..], Config::level(""), Ok(Config::default())),
        (&[][..], Config::level("minimal"), Ok(Config::level("minimal"))),
        (&["high", "xhigh"][..], Config::none(), Ok(Config::none())),
        (&["high", "xhigh"][..], Config::auto(), Ok(Config::auto())),
    ] {
        let info = ModelCaps {
            kind: "openai".into(),
            thinking: Some(ThinkingSupport {
                zero_allowed: true,
                dynamic_allowed: true,
                levels: levels.iter().map(|level| (*level).into()).collect(),
                ..Default::default()
            }),
            ..Default::default()
        };
        for from in ["openai", "claude"] {
            assert_eq!(
                validate_config(input.clone(), Some(&info), from, "openai", false).map_err(|e| e.code.unwrap()),
                expected,
                "{levels:?}: {input:?}, {from}"
            );
        }
    }
}

#[test]
fn gemini_thinking_level_case_follows_the_target_provider() {
    let gemini_body =
        |level: &str| format!(r#"{{"generationConfig":{{"thinkingConfig":{{"thinkingLevel":"{level}"}}}}}}"#);
    let levels = |kind: &str, levels: &[&str]| ModelCaps {
        id: "m".into(),
        kind: kind.into(),
        thinking: Some(ThinkingSupport {
            levels: levels.iter().map(|level| (*level).into()).collect(),
            ..Default::default()
        }),
        ..Default::default()
    };
    // (source level, target, target body, model levels, output path, expected spelling)
    for (level, to, target_body, supported, path, expected) in [
        (
            "HIGH",
            "openai",
            r#"{"model":"m"}"#,
            &["low", "medium", "high"][..],
            "/reasoning_effort",
            "high",
        ),
        (
            "High",
            "openai",
            r#"{"model":"m"}"#,
            &["low", "medium", "high"][..],
            "/reasoning_effort",
            "high",
        ),
        (
            "HIGH",
            "claude",
            r#"{"model":"m"}"#,
            &["low", "medium", "high"][..],
            "/output_config/effort",
            "high",
        ),
        (
            "HIGH",
            "kimi",
            r#"{"model":"m"}"#,
            &["low", "medium", "high"][..],
            "/thinking/effort",
            "high",
        ),
        (
            "MINIMAL",
            "openai",
            r#"{"model":"m"}"#,
            &["low", "high"][..],
            "/reasoning_effort",
            "low",
        ),
        (
            "HIGH",
            "gemini",
            r#"{"generationConfig":{"thinkingConfig":{"thinkingLevel":"HIGH"}}}"#,
            &["low", "high"][..],
            "/generationConfig/thinkingConfig/thinkingLevel",
            "HIGH",
        ),
        (
            "high",
            "gemini",
            r#"{"generationConfig":{"thinkingConfig":{"thinkingLevel":"high"}}}"#,
            &["low", "high"][..],
            "/generationConfig/thinkingConfig/thinkingLevel",
            "high",
        ),
    ] {
        let info = levels(to, supported);
        let source = gemini_body(level);
        let request = RequestThinking {
            payload: Some(source.as_bytes()),
            original: Some(source.as_bytes()),
            model: "m",
            from: "gemini",
            to,
            provider: to,
            resolved: Some(Some(&info)),
            has_request_transformer: true,
            updates_changed: false,
        };
        let out = apply_request_thinking(&request, target_body.as_bytes().to_vec()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            out.pointer(path).and_then(Value::as_str),
            Some(expected),
            "{level} -> {to}: {out}"
        );
    }
    for (level, expected) in [("ULTRA", Some("high")), ("persistent", Some("high")), ("bogus", None)] {
        let info = levels("openai", &["low", "high"]);
        let source = gemini_body(level);
        let request = RequestThinking {
            payload: Some(source.as_bytes()),
            original: Some(source.as_bytes()),
            model: "m",
            from: "gemini",
            to: "openai",
            provider: "openai",
            resolved: Some(Some(&info)),
            has_request_transformer: true,
            updates_changed: false,
        };
        let out = apply_request_thinking(&request, br#"{"model":"m"}"#.to_vec()).unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["reasoning_effort"].as_str(), expected, "{level}");
    }
}

#[test]
fn suffix_and_conversion_edges() {
    assert_eq!(parse_suffix("a(b)(c)").model_name, "a(b)");
    assert!(!parse_suffix("a(b").has_suffix);
    assert_eq!(parse_numeric_suffix("08192"), Some(8192));
    assert_eq!(parse_numeric_suffix("+5"), Some(5), "strconv.Atoi accepts a plus sign");
    assert_eq!(parse_numeric_suffix("-1"), None);
    assert_eq!(parse_numeric_suffix("9223372036854775808"), None);
    assert_eq!(convert_budget_to_level(-2), None);
    assert_eq!(convert_budget_to_level(512), Some(LEVEL_MINIMAL));
    assert_eq!(convert_budget_to_level(513), Some(LEVEL_LOW));
    assert_eq!(convert_budget_to_level(24577), Some(LEVEL_XHIGH));
    assert_eq!(convert_level_to_budget("MAX"), Some(128000));
    assert_eq!(convert_level_to_budget(" high"), None);
}

/// Thinking off on Claude models that refuse `disabled` (Go ad9e456d,
/// internal/thinking/claude_issue_6698_test.go): Sonnet 5.5 takes its catalog's
/// `between_tools` with no other thinking fields, adaptive-only models fall back to
/// effort `low` with the summary omitted, other models keep `disabled`. Mythos, which
/// the catalog lacks, keeps the effort `low` fallback.
#[test]
fn thinking_off_on_claude_models_that_refuse_disabled() {
    let apply = |model: &str, body: &str| -> Value {
        let out = run(
            body.as_bytes().to_vec(),
            Some(b""),
            &same_format_request(model, "claude", None),
            SummaryConfig::default(),
        )
        .unwrap();
        serde_json::from_slice(&out).unwrap()
    };
    let msgs = r#""messages":[{"role":"user","content":"hi"}]"#;
    let extras =
        r#""budget_tokens":8000,"display":"summarized","block_binding":{"prefix_mismatch_behavior":"drop_block"}"#;
    for (model, body) in [
        (
            "claude-sonnet-5-5",
            format!(r#"{{"model":"claude-sonnet-5-5",{msgs},"thinking":{{"type":"disabled"}}}}"#),
        ),
        (
            "claude-sonnet-5-5",
            format!(
                r#"{{"model":"claude-sonnet-5-5",{msgs},"thinking":{{"type":"disabled",{extras}}},"output_config":{{"effort":"xhigh"}}}}"#
            ),
        ),
        (
            "claude-sonnet-5-5(none)",
            format!(
                r#"{{"model":"claude-sonnet-5-5",{msgs},"thinking":{{"type":"adaptive"}},"output_config":{{"effort":"max"}}}}"#
            ),
        ),
        (
            "claude-sonnet-5-5(0)",
            format!(r#"{{"model":"claude-sonnet-5-5",{msgs},"thinking":{{"type":"adaptive"}}}}"#),
        ),
        (
            "claude-sonnet-5-5",
            format!(r#"{{"model":"claude-sonnet-5-5",{msgs},"thinking":{{"type":"enabled","budget_tokens":0}}}}"#),
        ),
        (
            "claude-sonnet-5-5[1m]",
            format!(r#"{{"model":"claude-sonnet-5-5[1m]",{msgs},"thinking":{{"type":"disabled"}}}}"#),
        ),
        (
            "claude-sonnet-5-5-20261001",
            format!(r#"{{"model":"claude-sonnet-5-5-20261001",{msgs},"thinking":{{"type":"disabled"}}}}"#),
        ),
    ] {
        let out = apply(model, &body);
        assert_eq!(
            out["thinking"],
            serde_json::json!({"type": "between_tools"}),
            "{model}: {out}"
        );
        assert!(out.get("output_config").is_none(), "{model}: {out}");
        let raw = serde_json::to_vec(&out).unwrap();
        assert_eq!(extract_translated_reasoning_effort(&raw, "claude"), "none", "{model}");
    }
    for (model, fallback) in [
        ("claude-opus-5-5", "low"),
        ("claude-opus-5-5[1m]", "low"),
        ("claude-opus-5-5-20261001", "low"),
        ("claude-fable-5", "low"),
        ("claude-fable-5-1[1m]", "low"),
        ("claude-opus-5", ""),
        ("claude-sonnet-5", ""),
        ("claude-opus-4-8", ""),
        ("claude-haiku-4-5-20251001", ""),
    ] {
        let out = apply(
            model,
            &format!(r#"{{"model":"{model}",{msgs},"thinking":{{"type":"disabled",{extras}}}}}"#),
        );
        if fallback.is_empty() {
            assert_eq!(
                out["thinking"],
                serde_json::json!({"type": "disabled"}),
                "{model}: {out}"
            );
            assert!(out.get("output_config").is_none(), "{model}: {out}");
        } else {
            assert_eq!(
                out["thinking"],
                serde_json::json!({"type": "adaptive", "display": "omitted"}),
                "{model}: {out}"
            );
            assert_eq!(
                out["output_config"],
                serde_json::json!({"effort": fallback}),
                "{model}: {out}"
            );
        }
    }
}

#[test]
fn thinking_off_falls_back_to_low_regardless_of_catalog_order() {
    let msgs = r#""messages":[{"role":"user","content":"hi"}]"#;
    // Configured levels in any order, or with `auto`, still fall back to `low`.
    for levels in [["high", "medium", "low"], ["auto", "high", "low"]] {
        let info = ModelCaps {
            id: "claude-opus-5-5".into(),
            kind: "claude".into(),
            thinking: Some(ThinkingSupport {
                dynamic_allowed: true,
                levels: levels.map(String::from).to_vec(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let body = format!(r#"{{"model":"claude-opus-5-5",{msgs},"thinking":{{"type":"disabled"}}}}"#);
        let out = run(
            body.as_bytes().to_vec(),
            Some(b""),
            &same_format_request("claude-opus-5-5", "claude", Some(Some(&info))),
            extract_summary_config(body.as_bytes(), "claude"),
        )
        .unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(
            out["output_config"],
            serde_json::json!({"effort": "low"}),
            "{levels:?}: {out}"
        );
    }
}

#[test]
fn adaptive_only_claude_models_map_budgets_to_effort() {
    let apply = |model: &str, body: &str| -> Value {
        let out = run(
            body.as_bytes().to_vec(),
            Some(b""),
            &same_format_request(model, "claude", None),
            extract_summary_config(body.as_bytes(), "claude"),
        )
        .unwrap();
        serde_json::from_slice(&out).unwrap()
    };
    let msgs = r#""messages":[{"role":"user","content":"hi"}]"#;
    // Adaptive-only models map budgets to the nearest effort and keep auto plain
    // adaptive; Opus 4.6 still takes a budget.
    for model in [
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-fable-5",
        "claude-fable-5-1",
    ] {
        let base = format!(r#"{{"model":"{model}","max_tokens":32000,{msgs}}}"#);
        let budget = format!(
            r#"{{"model":"{model}","max_tokens":32000,{msgs},"thinking":{{"type":"enabled","budget_tokens":16384}}}}"#
        );
        for (suffixed, body, effort) in [
            (model.to_owned(), &budget, serde_json::json!("high")),
            (format!("{model}(64000)"), &base, serde_json::json!("xhigh")),
            (format!("{model}(auto)"), &base, Value::Null),
        ] {
            let out = apply(&suffixed, body);
            assert_eq!(
                out["thinking"],
                serde_json::json!({"type": "adaptive"}),
                "{suffixed}: {out}"
            );
            assert_eq!(out["output_config"]["effort"], effort, "{suffixed}: {out}");
        }
    }
    let out = apply(
        "claude-opus-4-6",
        &format!(
            r#"{{"model":"claude-opus-4-6","max_tokens":32000,{msgs},"thinking":{{"type":"enabled","budget_tokens":16384}}}}"#
        ),
    );
    assert_eq!(
        out["thinking"],
        serde_json::json!({"type": "enabled", "budget_tokens": 16384}),
        "{out}"
    );
    // Not in the catalog: the fixed list keeps effort `low` where Go sends `disabled`.
    let out = apply(
        "claude-mythos-5",
        &format!(r#"{{"model":"claude-mythos-5",{msgs},"thinking":{{"type":"disabled"}}}}"#),
    );
    assert_eq!(out["thinking"], serde_json::json!({"type": "adaptive"}), "{out}");
    assert_eq!(out["output_config"], serde_json::json!({"effort": "low"}), "{out}");
}

/// The GPT-6.2 and Claude 5.6 entries: a level they lack snaps to the nearest one, and
/// Claude 5.6, which cannot turn thinking off, takes effort `low`.
#[test]
fn later_models_snap_levels_they_lack() {
    for (model, to, path) in [
        ("gpt-6.2-astra", "codex", "/reasoning/effort"),
        ("gpt-6.2-sol", "codex", "/reasoning/effort"),
        ("claude-opus-5-6", "claude", "/output_config/effort"),
        ("claude-sonnet-5-6", "claude", "/output_config/effort"),
    ] {
        for (requested, expected) in [("minimal", "low"), ("none", "low"), ("xhigh", "xhigh"), ("max", "max")] {
            let suffixed = format!("{model}({requested})");
            let body = format!(r#"{{"model":"{model}"}}"#);
            let out = run(
                body.as_bytes().to_vec(),
                Some(b""),
                &same_format_request(&suffixed, to, None),
                extract_summary_config(body.as_bytes(), to),
            )
            .unwrap();
            let out: Value = serde_json::from_slice(&out).unwrap();
            assert_eq!(
                out.pointer(path).and_then(Value::as_str),
                Some(expected),
                "{suffixed}: {out}"
            );
        }
    }
}

#[test]
fn responses_use_model_default_for_an_unknown_effort() {
    let caps = ModelCaps {
        thinking: Some(ThinkingSupport {
            levels: vec!["low".into(), "high".into()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let body = br#"{"reasoning":{"effort":"unknown"},"input":[]}"#;
    let apply = |provider| {
        apply_request_thinking(
            &RequestThinking {
                payload: None,
                original: None,
                model: "fixture",
                from: "openai-response",
                to: "openai-response",
                provider,
                resolved: Some(Some(&caps)),
                has_request_transformer: false,
                updates_changed: false,
            },
            body.to_vec(),
        )
    };
    for provider in ["copilot", "codex"] {
        let out: Value = serde_json::from_slice(&apply(provider).unwrap()).unwrap();
        assert!(out.pointer("/reasoning/effort").is_none());
        assert_eq!(out["input"], serde_json::json!([]));
    }
}

#[test]
fn codex_native_effort_is_normalized() {
    for (model, requested, expected) in [
        ("gpt-6-luna", "none", Some("none")),
        ("gpt-6.2-sol", "none", Some("low")),
        ("gpt-6.2-sol", "minimal", Some("low")),
        ("gpt-6.2-sol", "ultra", Some("max")),
        ("gpt-6.3-astra", "persistent", Some("max")),
        ("gpt-6.3-astra", "bogus", None),
    ] {
        let body = format!(r#"{{"reasoning":{{"effort":"{requested}","summary":"auto"}},"input":[]}}"#);
        let out = run(
            body.into_bytes(),
            None,
            &same_format_request(model, "codex", None),
            SummaryConfig::default(),
        )
        .unwrap();
        let out: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(out["reasoning"]["effort"].as_str(), expected, "{model}: {requested}");
        assert_eq!(out["reasoning"]["summary"], "auto");
    }
}
