use super::*;
use std::time::Duration;

#[test]
fn present_values_win_even_when_null_or_empty() {
    let cfg = Config::parse(
        "server: {port: 9100, host: null}\naccess: {api-keys: []}\n\
             management: {allow-remote: false, disable-control-panel: true}\n",
    )
    .unwrap();
    assert_eq!((cfg.port, cfg.host.as_str()), (9100, ""));
    assert!(cfg.client_keys.is_empty());
    assert!(!cfg.management.allow_remote && cfg.management.disable_control_panel);
}

/// Pre-v8 keys and historical v8 spellings are unknown settings to the strict check
/// every import and write runs, and a client key list at the root is not the
/// `api-keys` provider map.
#[test]
fn pre_v8_keys_are_rejected() {
    for (yaml, want) in [
        ("port: 9000\n", "unknown setting config.port"),
        ("host: 127.0.0.1\n", "unknown setting config.host"),
        ("auth-dir: /x\n", "unknown setting config.auth-dir"),
        ("oauth: {auth-dir: /x}\n", "unknown setting config.oauth.auth-dir"),
        (
            "remote-management: {allow-remote: true}\n",
            "unknown setting config.remote-management",
        ),
        ("request-retry: 4\n", "unknown setting config.request-retry"),
        (
            "claude-api-key: [{api-key: k}]\n",
            "unknown setting config.claude-api-key",
        ),
        (
            "codex: {disable-codex-cloaking: true}\n",
            "unknown setting config.codex",
        ),
        (
            "oauth: {providers: {codex: {disable-codex-cloaking: true}}}\n",
            "unknown setting config.oauth.providers.codex.disable-codex-cloaking",
        ),
        (
            "oauth: {providers: {xai: {inject-x-search: true}}}\n",
            "unknown setting config.oauth.providers.xai",
        ),
        // Plugins were removed: their section is an ordinary unknown setting.
        (
            "plugins: {configs: {p: {enabled: true}}}\n",
            "unknown setting config.plugins",
        ),
        ("plugins: {}\n", "unknown setting config.plugins"),
        // Relay registration always needs a listed relay key; the switch is gone.
        (
            "oauth: {providers: {aistudio: {ws-auth: false}}}\n",
            "unknown setting config.oauth.providers.aistudio.ws-auth",
        ),
    ] {
        let doc = ConfigDocument::parse(yaml).unwrap();
        let err = schema::validate(doc.value(), true).unwrap_err();
        assert_eq!(err.to_string(), want, "{yaml:?}");
    }
    assert_eq!(
        Config::parse("api-keys: [legacy]\n").unwrap_err().to_string(),
        "api-keys must be a mapping"
    );
}

/// `worker-threads` is cooker only: a whole-file upload through the Management
/// API keeps it (Go's v8 upload refuses unknown sections), and its type is checked.
#[test]
fn worker_threads_is_a_known_int() {
    let doc = |text: &str| serde_yaml_ng::from_str::<serde_yaml_ng::Value>(text).unwrap();
    validate_config_fields(&doc("config-version: 8\nworker-threads: 3\n"), true).unwrap();
    assert!(validate_config_fields(&doc("worker-threads: many\n"), true).is_err());
    assert!(validate_config_fields(&doc("worker-thread: 3\n"), true).is_err());
}

#[test]
fn auto_quota_is_a_known_bool() {
    let yaml = |value| format!("oauth: {{auto-quota: {value}}}\n");
    for (value, enabled) in [("true", true), ("false", false)] {
        let text = yaml(value);
        validate_config_fields(ConfigDocument::parse(&text).unwrap().value(), true).unwrap();
        assert_eq!(Config::parse(&text).unwrap().auto_quota(), enabled);
    }
    assert_eq!(
        Config::parse(&yaml("'false'")).unwrap_err().to_string(),
        "config.oauth.auto-quota has an invalid type"
    );
}

#[test]
fn client_keys_are_trimmed_and_empty_ones_dropped() {
    let cfg = Config::parse("server: {host: 127.0.0.1, port: 9000}\naccess: {api-keys: [' a ', '', b]}\n").unwrap();
    assert_eq!((cfg.host.as_str(), cfg.port), ("127.0.0.1", 9000));
    assert_eq!(cfg.client_keys.iter().map(|k| &k.key).collect::<Vec<_>>(), ["a", "b"]);
}

#[test]
fn null_or_scalar_parents_are_rejected() {
    for (yaml, want) in [
        ("access: null\n", "access must be a mapping"),
        ("access: [a]\n", "access must be a mapping"),
        ("server: 5\n", "server must be a mapping"),
        ("oauth:\n  providers: null\n", "oauth.providers must be a mapping"),
        ("config-version: 7\n", "unsupported config-version (expected 8)"),
        ("- a\n", "config must be a mapping"),
    ] {
        assert_eq!(Config::parse(yaml).unwrap_err().to_string(), want, "{yaml:?}");
    }
    assert!(
        Config::parse("routing: null\nconfig-version: 8\n").is_ok(),
        "routing: null means defaults"
    );
}

#[test]
fn image_generation_mode_is_a_switch_or_one_of_two_words() {
    let mode = |yaml: &str| Config::parse(&format!("multimedia:\n  disable-image-generation: {yaml}\n"));
    for good in ["true", "false", "~", "chat", "passthrough"] {
        assert!(mode(good).is_ok(), "{good}");
    }
    for bad in ["off", "'true'", "Chat", "1", "[chat]"] {
        assert_eq!(
            mode(bad).unwrap_err().to_string(),
            "config.multimedia.disable-image-generation must be true, false, chat or passthrough",
            "{bad}"
        );
    }
}

#[test]
fn v8_upstream_key_map_is_not_client_keys() {
    let cfg = Config::parse("api-keys:\n  claude:\n    - keys: [{api-key: fake-key}]\n").unwrap();
    assert!(cfg.client_keys.is_empty());
    for yaml in [
        "api-keys: {claude: [{api-key: fake-key}]}",
        "api-keys: {claude: null}",
        "api-keys: {claude: [{keys: null}]}",
        "api-keys: {claude: [{weight: 2, keys: []}]}",
        "api-keys: {claude: [{keys: [{base-url: https://example.invalid}]}]}",
        "api-keys: {claude: [{keys: [{weight: 1000001}]}]}",
    ] {
        assert!(Config::parse(yaml).is_err(), "{yaml}");
    }
    assert!(Config::parse("api-keys: {claude: [{keys: [{weight: 0}]}]}").is_ok());
}

#[test]
fn routing_settings_decode_into_one_typed_view() {
    let cfg = Config::parse(
            "routing:\n  strategy: fill-first\n  force-model-prefix: true\n  session-affinity: true\n\
             \x20 session-affinity-ttl: 37m\n  session-affinity-subagents: false\n\
             \x20 retry: {request-retry: 0, max-retry-credentials: -2, max-retry-interval: 41}\n\
             \x20 cooldown: {disable-cooling: false, save-cooldown-status: true, transient-error-cooldown-seconds: -3}\n",
        )
        .unwrap();
    let routing = &cfg.routing;
    assert_eq!(routing.strategy, routing::Strategy::FillFirst);
    assert!(routing.force_model_prefix && routing.session_affinity);
    assert_eq!(routing.session_affinity_ttl, Duration::from_secs(37 * 60));
    assert!(!routing.session_affinity_subagents);
    assert_eq!((routing.request_retry, routing.max_retry_credentials), (0, 0));
    assert_eq!(routing.max_retry_interval, Duration::from_secs(41));
    assert!(!routing.disable_cooling && routing.save_cooldown_status);
    assert_eq!(routing.transient_error_cooldown_seconds, -3);
    // A duration or a number of seconds.
    for (yaml, seconds) in [("0", 0), ("120", 120), ("90m", 5400)] {
        let text = format!("routing:\n  cooldown:\n    max-trusted-cooldown: {yaml}\n");
        let cfg = Config::parse(&text).unwrap();
        assert_eq!(cfg.routing.max_trusted_cooldown, Duration::from_secs(seconds), "{yaml}");
    }
    for bad in ["[1]", "1.5", "true"] {
        let text = format!("routing: {{cooldown: {{max-trusted-cooldown: {bad}}}}}\n");
        assert!(Config::parse(&text).is_err(), "{bad}");
    }
    assert_eq!(Config::default().routing, routing::Routing::default());
    let null = Config::parse("routing: {retry: {request-retry: null}}\n").unwrap();
    assert_eq!(null.routing, routing::Routing::default());
}

/// Go `shared_upstream_test.go` (52d5507d): the shared `upstream` settings load the
/// same for OAuth and API-key views, and the Codex header defaults stay OAuth-only.
#[test]
fn shared_upstream_settings_reach_both_views() {
    let keys = "api-keys: {codex: [{base-url: https://example.invalid, keys: [{api-key: test-key, disable-codex-cloaking: false}]}]}\n";
    let codex = "{disable-codex-cloaking: true, stream-bootstrap-buffering: true, stream-bootstrap-timeout: 10s, orphan-delegation-compatibility: true, model-level-cooling: true";
    let headers = "{user-agent: client-agent, package-version: 1.2.3, runtime-version: v22.1.0, os: Linux, arch: arm64, timeout: '123', timezone: Asia/Shanghai, stabilize-device-profile: true}";
    let oauth = "oauth: {auth-auto-refresh-workers: 3, providers: {codex: {header-defaults: {user-agent: oauth-agent, beta-features: oauth-beta}}}}\n";
    let raw = format!(
        "upstream:\n  codex: {codex}}}\n  claude:\n    model-level-cooling: true\n    disable-cloaking-model-list: true\n    disable-claude-cloak-mode: true\n    header-defaults: {headers}\n  xai: {{inject-x-search: true}}\n{oauth}{keys}"
    );
    let doc = ConfigDocument::parse(&raw).unwrap();
    schema::validate(doc.value(), true).unwrap();
    let expected = Config::parse(&raw).unwrap().document;
    assert_eq!(
        expected["upstream"]["claude"]["header-defaults"]["timezone"],
        "Asia/Shanghai"
    );
    for text in [raw.clone(), serde_yaml_ng::to_string(doc.value()).unwrap()] {
        let cfg = Config::parse(&text).unwrap();
        for view in [&cfg, cfg.for_api_key()] {
            assert_eq!(view.document["upstream"], expected["upstream"], "{text}");
            assert_eq!(view.document["oauth"]["auth-auto-refresh-workers"], 3);
            let key = &view.document["api-keys"]["codex"][0]["keys"][0];
            assert_eq!(key["disable-codex-cloaking"], Value::Bool(false));
        }
        let user_agent =
            |c: &Config| c.document["oauth"]["providers"]["codex"]["header-defaults"]["user-agent"].clone();
        assert_eq!(user_agent(&cfg), "oauth-agent");
        assert_eq!(user_agent(cfg.for_api_key()), "");
    }
}

#[test]
fn defaults_match_go_loader() {
    let cfg = Config::parse("").unwrap();
    // Go reads an omitted port as 0; here it is the documented default, and a written 0 stays.
    assert_eq!((cfg.port, cfg.host.as_str()), (DEFAULT_PORT, ""));
    for (text, port) in [("server: {port: null}", DEFAULT_PORT), ("server: {port: 0}", 0)] {
        assert_eq!(Config::parse(text).unwrap().port, port, "{text}");
    }
    assert_eq!(cfg.auth_dir, PathBuf::new());
}

#[test]
fn the_api_key_view_is_built_once_per_snapshot() {
    let plain = Config::parse("routing: {strategy: fill-first}\n").unwrap();
    assert!(std::ptr::eq(plain.for_api_key(), &plain));

    let agent = |c: &Config| c.document["oauth"]["providers"]["codex"]["header-defaults"]["user-agent"].clone();
    let cfg = Config::parse("oauth: {providers: {codex: {header-defaults: {user-agent: first}}}}\n").unwrap();
    let view = cfg.for_api_key();
    assert!(std::ptr::eq(view, cfg.for_api_key()));
    assert!(std::ptr::eq(view, view.for_api_key()));
    // Each keeps the values derived from its own settings.
    assert_eq!((*cfg.derived(agent)).clone(), "first");
    assert_eq!((*cfg.for_api_key().derived(agent)).clone(), "");

    // An edited copy builds its own view.
    let mut edited = cfg.clone();
    edited.document["server"] = Value::from("edited");
    assert_eq!(edited.for_api_key().document["server"], "edited");
}

#[test]
fn shared_settings_have_one_reading() {
    let logs = |text: &str| Config::parse(text).unwrap().logs();
    let unset = Logs {
        debug: false,
        logging_to_file: false,
        max_total_size_mb: 0,
        request_log: false,
        error_files_max: DEFAULT_ERROR_LOG_FILES,
    };
    assert_eq!(logs(""), unset);
    assert_eq!(
        logs("observability: {logs: {error-logs-max-files: -1, debug: null}}\n"),
        unset
    );
    assert_eq!(
        logs(
            "observability: {logs: {debug: true, logging-to-file: true, logs-max-total-size-mb: 7, request-log: true, error-logs-max-files: 0}}\n"
        ),
        Logs {
            debug: true,
            logging_to_file: true,
            max_total_size_mb: 7,
            request_log: true,
            error_files_max: 0,
        }
    );
    let cfg = Config::parse("server: {commercial-mode: true}\nrequests: {proxy-url: ' direct '}\n").unwrap();
    assert!(cfg.commercial_mode());
    assert_eq!(cfg.proxy_url(), "direct");
    assert_eq!(
        (Config::default().commercial_mode(), Config::default().proxy_url()),
        (false, "")
    );
}

#[test]
fn stream_bootstrap_timeout_has_one_off_word() {
    for off in ["", "0", "off", " OFF "] {
        assert_eq!(stream_bootstrap_timeout(off), Some(None), "{off:?}");
    }
    for unreadable in ["none", "unlimited", "disabled", "never"] {
        assert_eq!(stream_bootstrap_timeout(unreadable), None, "{unreadable}");
    }
    let read = |raw| stream_bootstrap_timeout(raw).flatten();
    for (raw, millis) in [
        ("1m30s", 90_000),
        ("1.5s", 1_500),
        ("45", 45_000),
        ("+2s", 2_000),
        ("+15", 15_000),
    ] {
        assert_eq!(read(raw), Some(Duration::from_millis(millis)), "{raw}");
    }
    assert_eq!(read("3\u{3bc}s"), Some(Duration::from_micros(3)));
    for unreadable in ["soon", "-1s"] {
        assert_eq!(stream_bootstrap_timeout(unreadable), None, "{unreadable}");
    }
}

#[test]
fn a_setting_nothing_reads_is_refused_by_name() {
    let key = |family: &str, field: &str| {
        format!("api-keys: {{{family}: [{{base-url: 'https://x.invalid', keys: [{{api-key: k, {field}: true}}]}}]}}\n")
    };
    let header = |field: &str| format!("upstream: {{claude: {{header-defaults: {{{field}: on}}}}}}\n");
    let mut cases = vec![
        (
            "quota-exceeded: {switch-project: true}\n".to_owned(),
            "quota-exceeded".to_owned(),
        ),
        (
            "quota-exceeded: {switch-preview-model: true}\n".to_owned(),
            "quota-exceeded".to_owned(),
        ),
    ];
    for (yaml, path) in [
        (
            "routing: {session-affinity-rebind-on: x}\n",
            "routing.session-affinity-rebind-on",
        ),
        (
            "client: {codex: {web-search-result-cache: {}}}\n",
            "client.codex.web-search-result-cache",
        ),
        ("server: {github-token: t}\n", "server.github-token"),
        (
            "management: {disable-auto-update-panel: true}\n",
            "management.disable-auto-update-panel",
        ),
        (
            "management: {panel-github-repository: x}\n",
            "management.panel-github-repository",
        ),
        (
            "multimedia: {video-result-auth-cache-ttl: 1h}\n",
            "multimedia.video-result-auth-cache-ttl",
        ),
        ("oauth: {settings: {}}\n", "oauth.settings"),
        (
            "upstream: {codex: {response-steering: true}}\n",
            "upstream.codex.response-steering",
        ),
        (
            "upstream: {claude: {session-date-pin-days: 1}}\n",
            "upstream.claude.session-date-pin-days",
        ),
    ] {
        cases.push((yaml.to_owned(), path.to_owned()));
    }
    for field in [
        "anthropic-beta-strip",
        "anthropic-beta-append",
        "inject-diagnostics",
        "client-request-id",
    ] {
        cases.push((header(field), format!("upstream.claude.header-defaults.{field}")));
    }
    for (family, field) in [
        ("claude", "experimental-cch-signing"),
        ("meta", "alpha-search"),
        ("meta", "disable-codex-cloaking"),
        ("xai", "alpha-search"),
        ("xai", "disable-codex-cloaking"),
    ] {
        cases.push((key(family, field), format!("api-keys.{family}[0].keys[0].{field}")));
    }
    for (yaml, path) in cases {
        let error = resources::import_yaml(&yaml, &[]).unwrap_err();
        assert_eq!(error.to_string(), format!("unknown setting config.{path}"), "{yaml}");
    }
}

#[test]
fn the_shared_test_configurations_import() {
    for text in [
        include_str!("../tests/fixtures/slice-1.yaml"),
        include_str!("../tests/fixtures/slice-2.yaml"),
    ] {
        resources::import_yaml(text, &[]).unwrap();
    }
}

#[test]
fn claude_timezone_rejects_unknown_names_without_echoing_them() {
    let cfg = |name: &str| {
        Config::parse(&format!(
            "upstream: {{claude: {{header-defaults: {{timezone: '{name}'}}}}}}"
        ))
    };
    for name in ["", "UTC", "Etc/UTC", "Asia/Tokyo"] {
        cfg(name).unwrap();
    }
    let error = cfg("Invalid/Place").unwrap_err().to_string();
    assert!(error.contains("timezone") && !error.contains("Invalid/Place"));
}
