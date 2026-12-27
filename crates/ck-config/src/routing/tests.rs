use super::*;

/// A config that names `word` as its strategy, read as at start.
fn strategy_of(word: &str) -> anyhow::Result<Strategy> {
    let root: Value = serde_yaml_ng::from_str(&format!("routing: {{strategy: '{word}'}}\n")).unwrap();
    read(&root).map(|routing| routing.strategy)
}

#[test]
fn each_strategy_is_read_in_any_case() {
    for (word, expected) in [
        ("random", Strategy::Random),
        (" Random ", Strategy::Random),
        ("round-robin", Strategy::RoundRobin),
        ("fill-first", Strategy::FillFirst),
        (" Fill-First", Strategy::FillFirst),
        ("weighted-round-robin", Strategy::WeightedRoundRobin),
        ("soonest-reset", Strategy::SoonestReset),
        ("SOONEST-RESET ", Strategy::SoonestReset),
        // Unset is random (owner 2026-11-19).
        ("", Strategy::Random),
        (" ", Strategy::Random),
    ] {
        assert_eq!(strategy_of(word).unwrap(), expected, "{word:?}");
    }
}

#[test]
fn another_strategy_word_is_refused_by_the_settings_name() {
    for word in [
        "wrr",
        "weightedroundrobin",
        "ff",
        "fillfirst",
        "reset-first",
        "resetfirst",
        "soonestreset",
        "roundrobin",
        "anything",
    ] {
        let error = strategy_of(word).unwrap_err();
        assert!(
            error.to_string().starts_with("routing.strategy must be "),
            "{word}: {error}"
        );
        assert_eq!(
            error.downcast_ref::<ValidationPath>().map(|path| path.pointer.as_str()),
            Some("/routing/strategy"),
            "{word}"
        );
    }
}

#[test]
fn normalization_matches_go_runtime_not_example_config() {
    for (ttl, seconds) in [
        ("", 3600),
        ("bad", 3600),
        ("-1h", 3600),
        ("0", 3600),
        ("0.5s", 1),
        ("0.0000000001s", 3600),
        ("1h30m", 5400),
        (" 2m ", 120),
    ] {
        assert_eq!(
            normalize(RawRouting {
                session_affinity_ttl: ttl,
                ..Default::default()
            })
            .session_affinity_ttl,
            Duration::from_secs(seconds),
            "{ttl}"
        );
    }
    let policy = normalize(RawRouting {
        request_retry: -1,
        max_retry_credentials: -5,
        max_retry_interval: -3,
        session_affinity_subagents: Some(false),
        ..Default::default()
    });
    assert_eq!(policy.request_retry, 0);
    assert_eq!(policy.max_retry_credentials, 0);
    assert_eq!(policy.max_retry_interval, Duration::ZERO);
    // Unset affinity is on, so an unset-affinity `subagents: false` now applies.
    assert!(!policy.session_affinity_subagents, "unset affinity is on");
    assert!(policy.session_affinity, "unset affinity is on");
    // Review fix (2026-11-19): was "ignored when affinity disabled" (forced true); the
    // configured false is kept for `load-balancers` routes, which stay sticky.
    assert!(
        !normalize(RawRouting {
            session_affinity: Some(false),
            session_affinity_subagents: Some(false),
            ..Default::default()
        })
        .session_affinity_subagents,
        "kept when ordinary affinity is disabled"
    );
    assert!(
        !normalize(RawRouting {
            session_affinity: Some(true),
            session_affinity_subagents: Some(false),
            ..Default::default()
        })
        .session_affinity_subagents
    );
    assert!(
        normalize(RawRouting {
            session_affinity: Some(true),
            ..Default::default()
        })
        .session_affinity_subagents
    );
}

#[test]
fn go_duration_decimal_compound_units_and_overflow() {
    for (raw, expected) in [
        ("1h2m3.4s", 3_723_400_000_000),
        (".5s", 500_000_000),
        ("+1.000000001s", 1_000_000_001),
        ("1.s", 1_000_000_000),
        ("1µs2μs3us", 6000),
        ("0.3333333333333333333h", 1_200_000_000_000),
        ("0.100000000000000000000h", 360_000_000_000),
        ("-9223372036854775808ns", i64::MIN),
        ("9223372036854775807ns", i64::MAX),
        ("0.9ns", 0),
    ] {
        assert_eq!(parse_duration(raw), Some(expected), "{raw}");
    }
    for raw in [
        "1d",
        ".s",
        "1",
        "1h 2m",
        "1s-2s",
        "1e3s",
        "9223372036854775808ns",
        "-9223372036854775809ns",
    ] {
        assert_eq!(parse_duration(raw), None, "{raw}");
    }
}

#[test]
fn max_trusted_cooldown_reads_durations_seconds_and_off() {
    let read = |raw| {
        normalize(RawRouting {
            max_trusted_cooldown: raw,
            ..Default::default()
        })
        .max_trusted_cooldown
    };
    assert_eq!(read(""), Duration::from_secs(3600));
    assert_eq!(read("90m"), Duration::from_secs(5400));
    assert_eq!(read("120"), Duration::from_secs(120));
    assert_eq!(read("0"), Duration::ZERO);
    assert_eq!(read("0s"), Duration::ZERO);
    assert_eq!(read("-5"), Duration::ZERO);
    for unreadable in ["soon", "1d", "false", "1.5"] {
        assert_eq!(read(unreadable), Duration::from_secs(3600), "{unreadable}");
    }
    assert_eq!(read("3"), Duration::from_secs(10), "clamped to Go's floor");
    assert_eq!(read("2s"), Duration::from_secs(10), "clamped to Go's floor");
}

// `load-balancers` validation and the unset defaults.
const ENTRIES: &str = "api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://a/v1\n      models: [{name: model-a, alias: fast}, {name: other}]\n    - name: UP-B\n      prefix: team-b\n      base-url: http://b/v1\n      models: [{name: model-b, alias: fast}]\n    - name: up-c\n      models: [{name: fast}]\n    - base-url: http://d/v1\n      models: [{name: fast}]\n";

fn lbs(lb: &str) -> anyhow::Result<Vec<LoadBalancer>> {
    let text = format!("{ENTRIES}{lb}");
    load_balancers(&serde_yaml_ng::from_str::<Value>(&text).unwrap())
}

fn lb_error(lb: &str) -> String {
    lbs(lb).unwrap_err().to_string()
}

#[test]
fn load_balancers_parse_tiers_left_to_right() {
    let got = lbs("load-balancers:\n  - name: fast\n    targets: [up-a/*, up-b/fast, openai-compatibility/fast]\n  - name: other\n    targets: [up-a/other]\n").unwrap();
    assert_eq!(got.len(), 2);
    let tiers: Vec<(&str, &str)> = got[0]
        .targets
        .iter()
        .map(|t| (t.provider.as_str(), t.model.as_str()))
        .collect();
    // `*` is the route's own name; providers match entry names case-insensitively, and an
    // unnamed entry is `openai-compatibility`.
    assert_eq!(
        tiers,
        [("up-a", "fast"), ("up-b", "fast"), ("openai-compatibility", "fast")]
    );
    assert!(lbs("").unwrap().is_empty());
}

#[test]
fn same_provider_in_two_targets_refuses_to_start() {
    let e = lb_error("load-balancers:\n  - name: fast\n    targets: [up-a/fast, UP-A/other]\n");
    assert!(
        e.contains("load-balancers[0].targets[1]") && e.contains("one tier only"),
        "{e}"
    );
    let e = lbs("load-balancers: [{name: fast, targets: [up-a/fast, up-b/nope]}]\n").unwrap_err();
    let path = e.downcast_ref::<ValidationPath>().map(|path| path.pointer.as_str());
    assert_eq!(path, Some("/load-balancers/0/targets/1"), "{e}");
    let e = lb_error("load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/fast]\n");
    assert!(e.contains("one tier only"), "{e}");
}

#[test]
fn load_balancer_shapes_and_targets_are_checked() {
    for (lb, want) in [
        ("load-balancers: {name: x}\n", "load-balancers must be a list"),
        ("load-balancers: [x]\n", "load-balancers[0] must be a mapping"),
        (
            "load-balancers: [{name: x, targets: [up-a/fast], order: []}]\n",
            "load-balancers[0].order is not",
        ),
        (
            "load-balancers: [{name: '', targets: [up-a/fast]}]\n",
            "load-balancers[0].name",
        ),
        (
            "load-balancers: [{name: a/b, targets: [up-a/fast]}]\n",
            "load-balancers[0].name",
        ),
        (
            "load-balancers: [{name: fast(high), targets: [up-a/fast]}]\n",
            "load-balancers[0].name",
        ),
        (
            "load-balancers: [{name: Fast, targets: [up-a/fast]}, {name: fast, targets: [up-a/fast]}]\n",
            "load-balancers[1].name",
        ),
        (
            "load-balancers: [{name: fast}]\n",
            "load-balancers[0].targets must be a non-empty list",
        ),
        (
            "load-balancers: [{name: fast, targets: []}]\n",
            "load-balancers[0].targets must be a non-empty list",
        ),
        (
            "load-balancers: [{name: fast, targets: [up-a]}]\n",
            "load-balancers[0].targets[0]",
        ),
        (
            "load-balancers: [{name: fast, targets: [{up-a: fast}]}]\n",
            "load-balancers[0].targets[0] must be <provider>/<model>",
        ),
        // Rule 5's own message, not a later rule's (`*` and `fast(high)` would otherwise
        // fail as an unknown entry or model).
        (
            "load-balancers: [{name: fast, targets: ['*/fast']}]\n",
            "load-balancers[0].targets[0] \"*/fast\" must be <provider>/<model> with a named provider",
        ),
        (
            "load-balancers: [{name: fast, targets: ['/fast']}]\n",
            "with a named provider and no thinking suffix",
        ),
        (
            "load-balancers: [{name: fast, targets: ['up-a/']}]\n",
            "with a named provider and no thinking suffix",
        ),
        (
            "load-balancers: [{name: fast, targets: ['up-a/fast(high)']}]\n",
            "with a named provider and no thinking suffix",
        ),
        (
            "load-balancers: [{name: fast, targets: [up-x/fast]}]\n",
            "no openai-compatibility entry",
        ),
        // `up-c` has no base-url: ignored like the old SanitizeOpenAICompatibility.
        (
            "load-balancers: [{name: fast, targets: [up-c/fast]}]\n",
            "no openai-compatibility entry",
        ),
        (
            "load-balancers: [{name: fast, targets: [up-b/model-b]}]\n",
            "has no model \"model-b\"",
        ),
        (
            "load-balancers: [{name: nope, targets: [up-a/*]}]\n",
            "has no model \"nope\"",
        ),
    ] {
        let e = lb_error(lb);
        assert!(e.contains(want), "{lb:?}: {e}");
    }
}

#[test]
fn unset_routing_is_random_and_sticky() {
    let r = Routing::default();
    assert_eq!(r.strategy, Strategy::Random);
    assert!(r.session_affinity && r.session_affinity_subagents);
    let root: Value = serde_yaml_ng::from_str("routing:\n  session-affinity: false\n  providers:\n    exclude: x\n    order: [[a, b], c, A]\n  cooldown:\n    max-trusted-cooldown: soon\n").unwrap();
    let r = read(&root).unwrap();
    assert_eq!(r.strategy, Strategy::Random);
    assert!(!r.session_affinity, "explicit false keeps the old behaviour");
    assert_eq!(r.providers.exclude, ["x"]);
    assert_eq!(
        r.providers.order,
        [vec!["a".to_owned(), "b".to_owned()], vec!["c".to_owned()]]
    );
    // The repeated `A` is reported with the selector problems (ck-provider
    // `candidate::problems`), not here.
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert_eq!(r.max_trusted_cooldown, DEFAULT_TRUSTED_COOLDOWN);
}

// Review fixes (2026-11-19): Go `strings.EqualFold` is Unicode *simple* folding:
// ß is not s, İ is not i, ı is not I; K, k and the Kelvin
// sign K are one orbit, as are Σ, σ and ς.
#[test]
fn eq_fold_is_go_simple_folding() {
    for (a, b) in [("ß", "s"), ("ß", "ss"), ("İ", "i"), ("ı", "I"), ("İ", "I"), ("ı", "i")] {
        assert!(!eq_fold(a, b), "{a} vs {b}");
        assert!(!eq_fold(b, a), "{b} vs {a}");
    }
    for (a, b) in [
        ("K", "k"),
        ("k", "\u{212A}"),
        ("K", "\u{212A}"),
        ("Σ", "ς"),
        ("σ", "ς"),
        ("Up-A", "up-a"),
    ] {
        assert!(eq_fold(a, b), "{a} vs {b}");
        assert!(eq_fold(b, a), "{b} vs {a}");
    }
}

#[test]
fn load_balancer_targets_match_entry_names_by_simple_folding() {
    let entries = "api-keys:\n  openai-compatibility:\n    - name: ß\n      base-url: http://s/v1\n      models: [{name: fast}]\n    - name: İ\n      base-url: http://i/v1\n      models: [{name: fast}]\n    - name: ı\n      base-url: http://j/v1\n      models: [{name: fast}]\n    - name: K\n      base-url: http://k/v1\n      models: [{name: fast}]\n";
    let lbs = |lb: &str| {
        let text = format!("{entries}{lb}");
        load_balancers(&serde_yaml_ng::from_str::<Value>(&text).unwrap())
    };
    for target in ["s", "i", "I"] {
        let e = lbs(&format!("load-balancers: [{{name: fast, targets: [{target}/fast]}}]\n")).unwrap_err();
        assert!(e.to_string().contains("no openai-compatibility entry"), "{target}: {e}");
    }
    // The Kelvin sign names entry `K`, and `k` is then the same provider twice.
    let got = lbs("load-balancers: [{name: fast, targets: [\"\u{212A}/fast\"]}]\n").unwrap();
    assert_eq!(got[0].targets[0].provider, "\u{212A}");
    let e = lbs("load-balancers: [{name: fast, targets: [K/fast, \"\u{212A}/fast\"]}]\n").unwrap_err();
    assert!(e.to_string().contains("one tier only"), "{e}");
    // `ß` and `s`-like names are different providers, so both may be targets.
    assert!(lbs("load-balancers: [{name: fast, targets: [ß/fast, İ/fast, ı/fast]}]\n").is_ok());
}

// Review fixes: routing booleans take yaml.v3's YAML 1.1 spellings (ck-config `go_bool`)
// and refuse anything else.
#[test]
fn routing_booleans_take_the_yaml_1_1_spellings() {
    let read_text = |text: &str| read(&serde_yaml_ng::from_str::<Value>(text).unwrap());
    for (yes, no) in [
        ("yes", "no"),
        ("On", "Off"),
        ("Y", "n"),
        ("YES", "NO"),
        ("true", "false"),
    ] {
        let text = format!(
            "routing:\n  force-model-prefix: {yes}\n  session-affinity: {no}\n  session-affinity-subagents: {no}\n  cooldown:\n    disable-cooling: {yes}\n"
        );
        let r = read_text(&text).unwrap();
        assert!(
            r.force_model_prefix && !r.session_affinity && r.disable_cooling,
            "{yes}/{no}"
        );
        assert!(!r.session_affinity_subagents, "{yes}/{no}");
        let text = format!("routing:\n  session-affinity: {yes}\n  session-affinity-subagents: {yes}\n");
        let r = read_text(&text).unwrap();
        assert!(r.session_affinity && r.session_affinity_subagents, "{yes}");
    }
    for field in [
        "force-model-prefix",
        "session-affinity",
        "session-affinity-subagents",
        "cooldown.disable-cooling",
    ] {
        for bad in ["yEs", "'true'", "1", "[]"] {
            let text = match field.split_once('.') {
                Some((section, key)) => format!("routing:\n  {section}:\n    {key}: {bad}\n"),
                None => format!("routing:\n  {field}: {bad}\n"),
            };
            assert!(read_text(&text).is_err(), "{field}: {bad}");
        }
    }
}

// Review fixes: `session-affinity-subagents` keeps its configured value when ordinary
// affinity is off, because `load-balancers` routes stay sticky and read it.
#[test]
fn subagent_setting_survives_ordinary_affinity_off() {
    let r = normalize(RawRouting {
        session_affinity: Some(false),
        session_affinity_subagents: Some(false),
        ..Default::default()
    });
    assert!(!r.session_affinity && !r.session_affinity_subagents);
    let r = normalize(RawRouting {
        session_affinity: Some(false),
        ..Default::default()
    });
    assert!(r.session_affinity_subagents, "unset stays true");
}
