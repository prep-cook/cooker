use serde_yaml_ng::Mapping;
use std::fmt::Debug;
use std::time::Duration;

use super::*;

fn config(yaml: &str) -> Config {
    Config {
        document: serde_yaml_ng::from_str(yaml).unwrap(),
        ..Config::default()
    }
}

fn cases<T: Debug + PartialEq>(
    template: &str,
    valid: &str,
    wrong: &str,
    default: T,
    expected: T,
    read: impl Fn(&Config) -> T,
) {
    assert_eq!(read(&config("{}")), default, "absent: {template}");
    for (value, want) in [("null", &default), (valid, &expected), (wrong, &default)] {
        let yaml = template.replace("VALUE", value);
        assert_eq!(&read(&config(&yaml)), want, "{yaml}");
    }
}

#[test]
fn server_setting_readers() {
    cases(
        "worker-threads: VALUE",
        "4",
        "'4'",
        None,
        Some(4),
        Config::worker_threads,
    );
    assert!(config("{}").worker_threads_changed(&config("worker-threads: null")));
    cases(
        "management: {base-url: VALUE}",
        "' http://localhost:9000/ '",
        "9000",
        "http://127.0.0.1:8317".to_owned(),
        "http://localhost:9000/".to_owned(),
        Config::management_base_url,
    );
    cases(
        "server: {tls: VALUE}",
        "{enable: true, cert: ' cert ', key: ' key '}",
        "[]",
        (false, String::new(), String::new()),
        (true, "cert".into(), "key".into()),
        |cfg| {
            let tls = cfg.tls();
            (tls.enabled, tls.cert.to_owned(), tls.key.to_owned())
        },
    );
    cases(
        "access: {show-account-quota: VALUE}",
        "true",
        "'true'",
        false,
        true,
        Config::show_account_quota,
    );
    cases(
        "requests: {passthrough-headers: VALUE}",
        "true",
        "1",
        false,
        true,
        Config::passthrough_headers,
    );
}

#[test]
fn observability_setting_readers() {
    cases(
        "observability: {pprof: {enable: VALUE}}",
        "true",
        "'true'",
        (false, Ok(None)),
        (true, Ok(Some(DEFAULT_PROFILER_ADDR))),
        |cfg| (cfg.profiler_enabled(), cfg.profiler_addr()),
    );
    for (fields, addr) in [
        ("", DEFAULT_PROFILER_ADDR),
        (", addr: null", DEFAULT_PROFILER_ADDR),
        (", addr: 9010", DEFAULT_PROFILER_ADDR),
        (", addr: ' [::1]:9010 '", "[::1]:9010".parse().unwrap()),
    ] {
        let cfg = config(&format!("observability: {{pprof: {{enable: true{fields}}}}}"));
        assert_eq!(cfg.profiler_addr(), Ok(Some(addr)));
    }
    assert!(
        config("observability: {pprof: {enable: true, addr: '0.0.0.0:9010'}}")
            .profiler_addr()
            .is_err()
    );
    cases(
        "observability: {usage: VALUE}",
        "{usage-statistics-enabled: true, claude-cache-telemetry: true, redis-usage-queue-retention-seconds: 7200}",
        "[]",
        (false, false, DEFAULT_USAGE_RETENTION_SECONDS),
        (true, true, 3600),
        |cfg| {
            let usage = cfg.usage();
            (usage.statistics, usage.claude_cache_telemetry, usage.retention_seconds)
        },
    );
    cases(
        "artificial-analysis: VALUE",
        "{api-key: ' fake ', url: ' https://example.test/ ', cache-file: ' cache '}",
        "false",
        (String::new(), DEFAULT_BENCHMARK_URL.to_owned(), None),
        ("fake".into(), "https://example.test/".into(), Some("cache".into())),
        |cfg| {
            let aa = cfg.benchmarks();
            (
                aa.api_key.to_owned(),
                aa.url.to_owned(),
                aa.cache_file.map(Path::to_path_buf),
            )
        },
    );
    assert!(
        config("models: {catalog: relative}")
            .validate_catalog_sources()
            .is_err()
    );
}

#[test]
fn discovery_setting_reader() {
    let default = DiscoveryConfig {
        service_type: DEFAULT_SERVICE_TYPE.into(),
        subtypes: DEFAULT_SUBTYPES.map(str::to_owned).into(),
        ..DiscoveryConfig::default()
    };
    cases(
        "server: {discovery: VALUE}",
        "{enabled: true, service-name: ' relay ', service-type: _other._tcp, subtypes: [_chat, null], interfaces: {include: [lan], exclude: [other]}, auth-required: false, advertise-management: true}",
        "[true]",
        default,
        DiscoveryConfig {
            enabled: true,
            service_name: " relay ".into(),
            service_type: "_other._tcp".into(),
            subtypes: vec!["_chat".into(), String::new()],
            include: vec!["lan".into()],
            exclude: vec!["other".into()],
            auth_required: Some(false),
            advertise_management: true,
        },
        Config::discovery,
    );
}

#[test]
fn codex_setting_readers() {
    cases(
        "upstream: {codex: VALUE}",
        "{disable-codex-cloaking: true, stream-bootstrap-buffering: true, stream-bootstrap-timeout: 2, model-level-cooling: true, orphan-delegation-compatibility: true}",
        "[]",
        (false, false, None, false, false),
        (true, true, Some(Duration::from_secs(2)), true, true),
        |cfg| {
            (
                cfg.codex_disable_cloaking(),
                cfg.codex_bootstrap_buffering(),
                cfg.codex_bootstrap_timeout(),
                cfg.codex_model_level_cooling(),
                cfg.codex_orphan_delegation(),
            )
        },
    );
    cases(
        "oauth: {providers: {codex: VALUE}}",
        "{chatgpt-keep-alive: true, signin-with-chatgpt-identifier: ' device ', header-defaults: {user-agent: ' ua ', beta-features: ' beta '}}",
        "false",
        (false, "CLIProxyAPI".to_owned(), String::new(), String::new()),
        (true, "device".into(), "ua".into(), "beta".into()),
        |cfg| {
            let (agent, beta) = cfg.codex_header_defaults();
            (
                cfg.codex_keep_alive(),
                cfg.codex_siwc_identifier().to_owned(),
                agent.to_owned(),
                beta.to_owned(),
            )
        },
    );
    cases(
        "client: {codex: VALUE}",
        "{optimize-multi-agent-v2: true, enable-apply-patch: true}",
        "true",
        (false, false),
        (true, true),
        |cfg| (cfg.codex_optimize_multi_agent(), cfg.codex_enable_apply_patch()),
    );
    cases(
        "multimedia: {gpt-image-2-base-model: VALUE}",
        "' image-model '",
        "true",
        String::new(),
        "image-model".into(),
        |cfg| cfg.image_base_model().to_owned(),
    );
    cases(
        "requests: {tls-handshake-timeout-seconds: VALUE}",
        "2",
        "'2'",
        None,
        Some(Duration::from_secs(2)),
        Config::tls_handshake_timeout,
    );
}

#[test]
fn relay_setting_readers() {
    cases(
        "oauth: {providers: {codex: {live-media-relay: VALUE}}}",
        "{enabled: true, max-sessions: 2, disable-private-remote-ips: true, public-ip: 123, udp-port-min: 5000, udp-port-max: 6000, ice-servers: [{urls: ['turn:example.test', false], username: 9, credential: test}]} ",
        "[]",
        RelayConfig::default(),
        RelayConfig {
            enabled: true,
            max_sessions: 2,
            disable_private_remote_ips: true,
            public_ip: "123".into(),
            udp_port_min: 5000,
            udp_port_max: 6000,
            ice_servers: vec![IceServer {
                urls: vec!["turn:example.test".into(), "false".into()],
                username: "9".into(),
                credential: "test".into(),
            }],
        },
        Config::codex_live_media_relay,
    );
    for (yaml, count) in [
        ("{}", 0),
        ("{relay-keys: null}", 0),
        ("{relay-keys: [fake, 1]}", 1),
        ("{relay-keys: fake}", 0),
    ] {
        let yaml = format!("access: {{api-keys: [client]}}\noauth: {{providers: {{aistudio: {yaml}}}}}");
        let mut cfg = config(&yaml);
        cfg.client_keys = Config::parse("access: {api-keys: [client]}").unwrap().client_keys;
        assert_eq!(cfg.aistudio_relay_keys().len(), count, "{yaml}");
    }
    assert!(
        config("oauth: {providers: {aistudio: {relay-keys: [fake]}}}")
            .aistudio_relay_keys()
            .is_empty()
    );
}

#[test]
fn provider_setting_readers() {
    cases(
        "upstream: {claude: VALUE}",
        "{header-defaults: {user-agent: ' ua ', package-version: ' pkg ', runtime-version: ' rt ', os: ' os ', arch: ' arch ', timeout: ' timeout ', timezone: ' tz ', stabilize-device-profile: true}, disable-claude-cloak-mode: true, model-level-cooling: true, tool-search: true, disable-cloaking-model-list: true}",
        "true",
        (vec![String::new(); 7], [false; 5]),
        (
            [" ua ", " pkg ", " rt ", " os ", " arch ", " timeout ", " tz "]
                .map(str::to_owned)
                .into(),
            [true; 5],
        ),
        |cfg| {
            let hdr = cfg.claude_header_defaults();
            (
                vec![
                    hdr.user_agent,
                    hdr.package_version,
                    hdr.runtime_version,
                    hdr.os,
                    hdr.arch,
                    hdr.timeout,
                    hdr.timezone,
                ],
                [
                    hdr.stabilize_device_profile,
                    cfg.claude_disable_cloak_mode(),
                    cfg.claude_model_level_cooling(),
                    cfg.claude_tool_search(),
                    cfg.claude_disable_cloaking_model_list(),
                ],
            )
        },
    );
    cases(
        "upstream: {xai: {inject-x-search: VALUE}}",
        "true",
        "'true'",
        false,
        true,
        Config::xai_inject_x_search,
    );
}

#[test]
fn oauth_provider_setting_readers() {
    cases(
        "oauth: {providers: {antigravity: VALUE}}",
        "{antigravity-credits: true, signature-cache-enabled: false, signature-bypass-strict: true, sensitive-words: [red, 1], connection-pool: {enabled: true, idle-conn-timeout: 5s, max-idle-conns-per-host: 3}}",
        "false",
        (false, (true, false), vec![], PoolSettings::Short),
        (
            true,
            (false, true),
            vec!["red".into()],
            PoolSettings::Pooled {
                idle_timeout: Duration::from_secs(5),
                max_idle_per_host: 3,
            },
        ),
        |cfg| {
            (
                cfg.antigravity_credits(),
                cfg.antigravity_signature_cache(),
                cfg.antigravity_sensitive_words(),
                cfg.antigravity_pool(),
            )
        },
    );
    cases(
        "oauth: {providers: {devin: {sensitive-words: VALUE}}}",
        "[red, 1]",
        "red",
        vec![],
        vec!["red".into()],
        Config::devin_sensitive_words,
    );
    cases(
        "oauth: {auto-quota: VALUE}",
        "false",
        "'false'",
        true,
        false,
        Config::auto_quota,
    );
    cases(
        "oauth: {auth-auto-refresh-workers: VALUE}",
        "2",
        "'2'",
        16,
        2,
        Config::auth_auto_refresh_workers,
    );
}

#[test]
fn rule_setting_readers() {
    cases(
        "requests: {payload: VALUE}",
        "{default: [{}], default-raw: [{}], override: [{}], override-raw: [{}], filter: [{}]}",
        "[]",
        [0; 5],
        [1; 5],
        |cfg| {
            let p = cfg.payload_rules();
            [
                p.default.len(),
                p.default_raw.len(),
                p.overrides.len(),
                p.override_raw.len(),
                p.filter.len(),
            ]
        },
    );
    for (yaml, mode) in [
        ("{}", Some(ImageGeneration::Off)),
        ("{disable-image-generation: null}", Some(ImageGeneration::Off)),
        ("{disable-image-generation: false}", Some(ImageGeneration::Off)),
        ("{disable-image-generation: true}", Some(ImageGeneration::All)),
        ("{disable-image-generation: chat}", Some(ImageGeneration::Chat)),
        (
            "{disable-image-generation: passthrough}",
            Some(ImageGeneration::Passthrough),
        ),
        ("{disable-image-generation: 1}", None),
    ] {
        assert_eq!(config(&format!("multimedia: {yaml}")).disable_image_generation(), mode);
    }
    cases("api-keys: {claude: VALUE}", "[{keys: []}]", "{}", 0, 1, |cfg| {
        cfg.api_key_groups("claude").len()
    });
    for (field, read) in [
        (
            "model-alias",
            Config::oauth_model_aliases as fn(&Config) -> Option<&Mapping>,
        ),
        ("excluded-models", Config::oauth_excluded_models),
        ("request-scoped-errors", Config::oauth_error_rules),
    ] {
        cases(
            &format!("oauth: {{{field}: VALUE}}"),
            "{codex: []}",
            "[]",
            None,
            Some(1),
            |cfg| read(cfg).map(Mapping::len),
        );
    }
    cases(
        "model-routers: VALUE",
        "[{name: relay}]",
        "{}",
        vec![],
        vec!["relay".to_owned()],
        |cfg| cfg.model_routers().map(|r| r.name()).collect(),
    );
    cases(
        "routing: {providers: VALUE}",
        "{order: [codex]}",
        "[]",
        vec![],
        vec![vec!["codex".into()]],
        |cfg| cfg.routing_provider_selectors().1,
    );
}
