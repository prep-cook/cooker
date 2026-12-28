use super::*;

const UPSTREAM: &str = "api-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: http://127.0.0.1:9/v1\n      keys: [{api-key: sk-up}]\n      models: [{name: up-model, alias: fast}]\n";

fn parse(text: &str) -> anyhow::Result<Config> {
    Config::parse(text)
}

/// `text` with the one upstream every accepted config needs.
fn with_upstream(text: &str) -> anyhow::Result<Config> {
    parse(&format!("{text}{UPSTREAM}"))
}

fn error(result: anyhow::Result<Config>) -> String {
    result.map(|_| ()).unwrap_err().to_string()
}

#[test]
fn the_example_config_parses_into_the_runtime_view() {
    let text = include_str!("../tests/fixtures/slice-1.yaml");
    let cfg = parse(text).unwrap();
    assert_eq!(
        (cfg.host.as_str(), cfg.port, cfg.max_request_body_bytes()),
        ("127.0.0.1", 9100, Some(67_108_864))
    );
    let limit = KeyLimit {
        amount: LimitAmount::Tokens(1_000_000),
        reset: Reset::Month,
    };
    let keys: Vec<_> = (cfg.client_keys.iter())
        .map(|key| (key.id.as_str(), key.key.as_str(), key.limit))
        .collect();
    assert_eq!(keys, [("key-1", "plain-key", None), ("key-2", "demo-key", Some(limit))]);
    let up = &cfg.document["api-keys"]["openai-compatibility"][0];
    assert_eq!(
        (
            up["name"].as_str().unwrap(),
            up["base-url"].as_str().unwrap(),
            up["keys"][0]["api-key"].as_str().unwrap(),
            up["models"][0]["name"].as_str().unwrap(),
            up["models"][0]["alias"].as_str().unwrap()
        ),
        (
            "mock",
            "http://127.0.0.1:18081/v1",
            "sk-mock-upstream",
            "up-model",
            "fast"
        )
    );
    assert!(!cfg.open_access());
}

#[test]
fn only_a_config_without_key_and_host_listens_on_loopback() {
    let accesses = [
        ("", false),
        ("access: {api-keys: []}\n", false),
        ("access: {api-keys: [k]}\n", true),
        ("access: {api-keys: [{key: k, disabled: true}]}\n", true),
        (
            "access: {api-keys: [{key: k, expires-at: 2001-01-01T00:00:00Z}]}\n",
            true,
        ),
    ];
    let hosts = [
        ("", None),
        (", host: null", None),
        (", host: ''", Some("")),
        (", host: 0.0.0.0", Some("0.0.0.0")),
        (", host: 192.0.2.7", Some("192.0.2.7")),
    ];
    for (access, keyed) in accesses {
        for (host, written) in hosts {
            let text = format!("server: {{port: 8317{host}}}\n{access}");
            let cfg = parse(&text).unwrap();
            let unwritten = if keyed { "" } else { "127.0.0.1" };
            assert_eq!(cfg.listen_host(false), written.unwrap_or(unwritten), "{text}");
            assert_eq!(cfg.listen_host(true), written.unwrap_or(""), "every interface: {text}");
        }
    }
}

/// `Config::parse` runs the schema check without `reject_unknown`: a setting the schema does
/// not know is kept in the document and ignored, including ones an earlier version refused;
/// only a native API-key group refuses an unknown field.
#[test]
fn unknown_settings_are_ignored_at_load() {
    for yaml in [
        "routing: {cooldown: {save-cooldown-status: true}}\n",
        "access: {api-keys: [{key: k, quota: 3}]}\n",
        "base: 1\n",
    ] {
        let cfg = with_upstream(yaml).unwrap();
        assert!(cfg.document.as_mapping().unwrap().len() > 1, "{yaml:?}");
    }
    let headers = UPSTREAM.replace("    - name: mock\n", "    - name: mock\n      headers: {X-A: b}\n");
    assert!(parse(&headers).is_ok());
    let claude = format!("{UPSTREAM}  claude: [{{name: c, keys: [{{api-key: k}}], surprise: 1}}]\n");
    assert_eq!(
        error(parse(&claude)),
        "api-keys.claude: unsupported group field surprise"
    );
}

fn keys(entries: &str) -> anyhow::Result<Vec<ClientKey>> {
    with_upstream(&format!("access: {{api-keys: {entries}}}\n")).map(|cfg| cfg.client_keys)
}

#[test]
fn whether_a_key_sees_the_account_quota_is_a_boolean_beside_the_keys() {
    let read = |value: &str| with_upstream(&format!("access: {{api-keys: [k], show-account-quota: {value}}}\n"));
    let shown = |value| read(value).unwrap().document["access"]["show-account-quota"].as_bool();
    assert_eq!((shown("true"), shown("false")), (Some(true), Some(false)));
    let refused = error(read("1"));
    assert_eq!(refused, "config.access.show-account-quota has an invalid type");
}

#[test]
fn a_key_is_plain_text_or_a_mapping_with_what_limits_it() {
    let read = keys(
        "[' plain ', {key: bare}, {key: off, disabled: true}, \
         {key: until, expires-at: 2027-01-31T08:30:00+08:00}, \
         {key: capped, limit: {tokens: 5, reset: week}}, {key: on, disabled: false, expires-at: null}, \
         {key: held, models: [' Claude-Sonnet-* ', gpt-6-luna], max-concurrent-requests: 2, requests-per-minute: 30}]",
    )
    .unwrap();
    let plain = |id: &str, key: &str| ClientKey {
        id: id.into(),
        key: key.into(),
        disabled: false,
        expires_at: None,
        limit: None,
        models: None,
        max_concurrent_requests: None,
        requests_per_minute: None,
    };
    let expected = [
        plain("key-1", "plain"),
        plain("key-2", "bare"),
        ClientKey {
            disabled: true,
            ..plain("key-3", "off")
        },
        ClientKey {
            expires_at: Some("2027-01-31T00:30:00Z".parse().unwrap()),
            ..plain("key-4", "until")
        },
        ClientKey {
            limit: Some(KeyLimit {
                amount: LimitAmount::Tokens(5),
                reset: Reset::Week,
            }),
            ..plain("key-5", "capped")
        },
        plain("key-6", "on"),
        ClientKey {
            models: Some(vec!["claude-sonnet-*".into(), "gpt-6-luna".into()]),
            max_concurrent_requests: Some(2),
            requests_per_minute: Some(30),
            ..plain("key-7", "held")
        },
    ];
    assert_eq!(read, expected);
}

#[test]
fn a_setting_of_a_key_with_a_bad_value_is_refused_at_its_field() {
    for (entry, message, pointer) in [
        ("{disabled: true}", "access.api-keys[1].key must not be empty", "/key"),
        ("{key: ' '}", "access.api-keys[1].key must not be empty", "/key"),
        (
            "{key: 'your-api-key-2 ', disabled: true}",
            "access.api-keys[1].key is a placeholder; set a random key of your own",
            "/key",
        ),
        (
            "your-api-key-1",
            "access.api-keys[1] is a placeholder; set a random key of your own",
            "",
        ),
        (
            "{key: 'first '}",
            "access.api-keys[1].key repeats access.api-keys[0]; list each key once",
            "/key",
        ),
        (
            "{key: k, disabled: 1}",
            "config.access.api-keys[1].disabled has an invalid type",
            "/disabled",
        ),
        (
            "{key: k, expires-at: 2027-01-31}",
            "access.api-keys[1].expires-at must be an RFC 3339 time with its offset, such as 2027-01-31T00:00:00Z",
            "/expires-at",
        ),
        (
            "{key: k, expires-at: '2027-01-31T00:00:00'}",
            "access.api-keys[1].expires-at must be an RFC 3339 time with its offset, such as 2027-01-31T00:00:00Z",
            "/expires-at",
        ),
        (
            "{key: k, limit: {tokens: 0, reset: day}}",
            "access.api-keys[1].limit.tokens must be a positive integer",
            "/limit/tokens",
        ),
        (
            "{key: k, limit: {tokens: -1, reset: day}}",
            "access.api-keys[1].limit.tokens must be a positive integer",
            "/limit/tokens",
        ),
        (
            "{key: k, limit: {reset: day}}",
            "access.api-keys[1].limit.tokens must be a positive integer",
            "/limit/tokens",
        ),
        (
            "{key: k, limit: {tokens: 5}}",
            "access.api-keys[1].limit.reset must be never, day, week or month",
            "/limit/reset",
        ),
        (
            "{key: k, limit: {tokens: 5, reset: year}}",
            "access.api-keys[1].limit.reset must be never, day, week or month",
            "/limit/reset",
        ),
        (
            "{key: k, limit: null}",
            "config.access.api-keys[1].limit must be a mapping",
            "/limit",
        ),
        ("[k]", "config.access.api-keys[1] has an invalid type", ""),
    ] {
        assert_refused(entry, message, pointer);
    }
}

#[test]
fn a_limit_of_requests_or_models_with_a_bad_value_is_refused_at_its_field() {
    for (entry, message, pointer) in [
        (
            "{key: k, models: []}",
            "access.api-keys[1].models must list at least one model",
            "/models",
        ),
        (
            "{key: k, models: fast}",
            "config.access.api-keys[1].models must be a list",
            "/models",
        ),
        (
            "{key: k, models: [fast, ' ']}",
            "access.api-keys[1].models.1 must be a model name or pattern",
            "/models/1",
        ),
        (
            "{key: k, max-concurrent-requests: 0}",
            "access.api-keys[1].max-concurrent-requests must be a positive integer",
            "/max-concurrent-requests",
        ),
        (
            "{key: k, requests-per-minute: 0}",
            "access.api-keys[1].requests-per-minute must be a positive integer",
            "/requests-per-minute",
        ),
    ] {
        assert_refused(entry, message, pointer);
    }
}

fn assert_refused(entry: &str, message: &str, pointer: &str) {
    let refused = keys(&format!("[first, {entry}]")).unwrap_err();
    assert_eq!(refused.to_string(), message, "{entry}");
    let at = refused.downcast_ref::<ValidationPath>().unwrap();
    assert_eq!(at.pointer, format!("/access/api-keys/1{pointer}"), "{entry}");
}

#[test]
fn usd_limits_keep_six_places_and_exclude_tokens() {
    for (value, nanos) in [
        ("0.000001", 1000),
        ("123.456789", 123_456_789_000),
        ("1000000", 1_000_000_000_000_000),
    ] {
        let read = keys(&format!("[{{key: k, limit: {{usd: {value}, reset: month}}}}]")).unwrap();
        assert_eq!(read[0].limit.unwrap().amount, LimitAmount::NanoUsd(nanos));
    }
    for value in ["0", "-1", "0.0000001", "1.2345678", "1000000.000001"] {
        assert_refused(
            &format!("{{key: k, limit: {{usd: {value}, reset: day}}}}"),
            "access.api-keys[1].limit.usd must be above 0 and at most 1000000, with at most 6 decimal places",
            "/limit/usd",
        );
    }
    assert_refused(
        "{key: k, limit: {tokens: 1, usd: 1, reset: day}}",
        "access.api-keys[1].limit.usd cannot be set with tokens",
        "/limit/usd",
    );
}

#[test]
fn debug_output_has_no_key_values() {
    let cfg = parse(include_str!("../tests/fixtures/slice-1.yaml")).unwrap();
    let debug = format!("{cfg:?}");
    assert!(debug.contains("key-2"), "{debug}");
    for secret in ["plain-key", "demo-key", "sk-mock-upstream"] {
        assert!(!debug.contains(secret), "{debug}");
    }
}

/// A leading BOM is skipped and `<<` merge keys are read.
#[test]
fn a_bom_and_merge_keys_read_as_yaml_v3_reads_them() {
    let cfg = with_upstream("\u{feff}base: &base {port: 9100}\nserver: {<<: *base, host: h}\n").unwrap();
    assert_eq!((cfg.host.as_str(), cfg.port), ("h", 9100));
}

/// The `native-continuation` flag of the mock entry written as `value`.
fn native_flag(value: &str) -> Result<bool, impl std::fmt::Display + std::fmt::Debug> {
    let text = UPSTREAM.replace(
        "    - name: mock\n",
        &format!("    - name: mock\n      native-continuation: {value}\n"),
    );
    parse(&text).map(|cfg| {
        let entry = cfg.document["api-keys"]["openai-compatibility"][0]
            .as_mapping()
            .unwrap()
            .clone();
        entry_native_continuation(&entry)
    })
}

/// The native continuation switches (2026-11-20):
/// `responses.native-continuation-exclude` (absent, null or `[]` excludes nothing, `["*"]`
/// everything, otherwise provider keys, real models or `provider/model`, lowercased, by Go
/// `matchWildcard`) and an entry's `native-continuation: false`.
#[test]
fn native_continuation_is_on_unless_excluded() {
    let exclude = |list: &str| with_upstream(&format!("responses: {{native-continuation-exclude: {list}}}\n")).unwrap();
    for cfg in [
        with_upstream("").unwrap(),
        exclude("null"),
        exclude("[]"),
        with_upstream("responses: {}\n").unwrap(),
    ] {
        assert!(cfg.native_continuation_exclude.is_empty());
        assert!(cfg.native_allowed("xai", "grok-4", true));
    }
    let all = exclude("['*']");
    assert!(!all.native_allowed("xai", "grok-4", true));
    assert!(!all.native_allowed("up-a", "Model/With/Slash", true));
    let some = exclude("[' XAI ', 'up-b/*', '*/model-a', gpt-*]");
    assert_eq!(
        some.native_continuation_exclude,
        ["xai", "up-b/*", "*/model-a", "gpt-*"]
    );
    for (provider, model, want) in [
        ("xai", "grok-4", false),
        ("XAI", "grok-4", false),
        ("up-b", "anything", false),
        ("up-a", "model-a", false),
        ("up-a", "MODEL-A", false),
        ("up-a", "gpt-5", false),
        ("up-a", "model-b", true),
        ("up-c", "grok-4", true),
    ] {
        assert_eq!(some.native_allowed(provider, model, true), want, "{provider}/{model}");
    }
    // An unquoted `no` or `off` is text, not a boolean: these are patterns.
    assert_eq!(exclude("[no, Off]").native_continuation_exclude, ["no", "off"]);
    // An entry that turns it off wins over an empty list.
    assert!(!with_upstream("").unwrap().native_allowed("up-a", "m", false));
    for (list, want) in [
        ("x", "config.responses.native-continuation-exclude must be a list"),
        (
            "[xai, true]",
            "responses.native-continuation-exclude[1]: must be a string",
        ),
        ("[false]", "responses.native-continuation-exclude[0]: must be a string"),
        ("[1]", "responses.native-continuation-exclude[0]: must be a string"),
        ("[[a]]", "responses.native-continuation-exclude[0]: must be a string"),
    ] {
        let got = error(with_upstream(&format!(
            "responses: {{native-continuation-exclude: {list}}}\n"
        )));
        assert_eq!(got, want, "{list}");
    }
    assert!(!native_flag("false").unwrap());
    assert!(native_flag("true").unwrap());
    assert!(entry_native_continuation(&Mapping::new()));
    for value in ["maybe", "'off'", "NO", "yes"] {
        assert_eq!(
            native_flag(value).unwrap_err().to_string(),
            "config.api-keys.openai-compatibility[0].native-continuation has an invalid type",
            "{value}"
        );
    }
    let xai = "api-keys:\n  xai:\n    - native-continuation: false\n      keys: [{api-key: k}]\n";
    let cfg = parse(xai).unwrap();
    assert!(!entry_native_continuation(
        cfg.document["api-keys"]["xai"][0].as_mapping().unwrap()
    ));
    let claude = "api-keys:\n  claude:\n    - native-continuation: false\n      keys: [{api-key: k}]\n";
    assert_eq!(
        error(parse(claude)),
        "api-keys.claude: unsupported group field native-continuation"
    );
}

/// `responses.ignore-client-store-false` has no type in the schema: only a YAML
/// boolean counts, anything else reads as false, and the load does not refuse it. The strict
/// check (import and management writes) accepts it too.
#[test]
fn ignore_client_store_false_keeps_its_old_reading() {
    for (value, want) in [
        ("true", Some(true)),
        ("false", Some(false)),
        ("yes", None),
        ("3", None),
        ("[a]", None),
    ] {
        let cfg = with_upstream(&format!("responses: {{ignore-client-store-false: {value}}}\n")).unwrap();
        let read = cfg.document["responses"]["ignore-client-store-false"].as_bool();
        assert_eq!(read, want, "{value}");
    }
    let doc = serde_yaml_ng::from_str("responses: {ignore-client-store-false: true}\n").unwrap();
    validate_config_fields(&doc, true).unwrap();
}

/// `routing.cooldown.save-cooldown-status` reaches the routing view.
#[test]
fn save_cooldown_status_reaches_the_routing_view() {
    assert!(!with_upstream("").unwrap().routing.save_cooldown_status);
    let cfg = with_upstream("routing: {cooldown: {save-cooldown-status: true}}\n").unwrap();
    assert!(cfg.routing.save_cooldown_status);
}
