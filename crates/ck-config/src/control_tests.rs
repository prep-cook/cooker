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
    let text = include_str!("../../../docs/examples/slice-1.yaml");
    let cfg = parse(text).unwrap();
    assert_eq!(
        (cfg.host.as_str(), cfg.port, cfg.max_request_body_bytes()),
        ("127.0.0.1", 9100, Some(67_108_864))
    );
    assert_eq!(cfg.api_keys, ["legacy-key"]);
    let control = &cfg.control_keys;
    assert_eq!(control.len(), 1);
    assert_eq!(
        (control[0].reference.as_str(), control[0].key.as_str()),
        ("demo", "demo-key")
    );
    assert_eq!(cfg.quota_directory, Some(PathBuf::from("/var/tmp/cooker-slice1/data")));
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
        (
            "access: {control-keys: [{ref: r, key: k}]}\nquota: {directory: /var/tmp/q}\n",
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
        "access: {control-keys: [{ref: a, key: k, quota: 3}]}\nquota: {directory: /q}\n",
        "quota: {directory: /q, file: x}\n",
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

#[test]
fn control_keys_need_a_ref() {
    let quota = "quota: {directory: /q}\n";
    assert_eq!(
        error(with_upstream(&format!(
            "access: {{control-keys: [{{ref: ' ', key: k}}]}}\n{quota}"
        ))),
        "access.control-keys[0].ref must not be empty"
    );
    assert_eq!(
        error(with_upstream(&format!(
            "access: {{control-keys: [{{key: k}}]}}\n{quota}"
        ))),
        "access.control-keys[0].ref must not be empty"
    );
}

#[test]
fn control_keys_need_a_key() {
    assert_eq!(
        error(with_upstream(
            "access: {control-keys: [{ref: a, key: k}, {ref: b, key: ''}]}\nquota: {directory: /q}\n"
        )),
        "access.control-keys[1].key must not be empty"
    );
    assert_eq!(
        error(with_upstream("access: {control-keys: [a]}\nquota: {directory: /q}\n")),
        "config.access.control-keys[0] must be a mapping"
    );
}

#[test]
fn control_key_refs_are_unique() {
    assert_eq!(
        error(with_upstream(
            "access: {control-keys: [{ref: a, key: k1}, {ref: ' a', key: k2}]}\nquota: {directory: /q}\n"
        )),
        "access.control-keys[1].ref repeats access.control-keys[0].ref (a)"
    );
}

#[test]
fn a_key_value_appears_once_within_the_control_keys() {
    let err = error(with_upstream(
        "access: {control-keys: [{ref: a, key: secret-1}, {ref: b, key: 'secret-1 '}]}\nquota: {directory: /q}\n",
    ));
    assert_eq!(
        err,
        "access.control-keys[1].key repeats the key value of access.control-keys[0]"
    );
    assert!(!err.contains("secret-1"));
}

#[test]
fn a_key_value_appears_once_across_both_lists() {
    let err = error(with_upstream(
        "access: {api-keys: [' secret-2'], control-keys: [{ref: a, key: secret-2}]}\nquota: {directory: /q}\n",
    ));
    assert_eq!(err, "access.control-keys[0].key repeats a key value of access.api-keys");
    assert!(!err.contains("secret-2"));
}

#[test]
fn control_keys_need_a_quota_directory() {
    for quota in ["", "quota: {}\n", "quota: {directory: null}\n"] {
        assert_eq!(
            error(with_upstream(&format!(
                "access: {{control-keys: [{{ref: a, key: k}}]}}\n{quota}"
            ))),
            "quota.directory is required when access.control-keys is set; there is no default",
            "{quota:?}"
        );
    }
    assert_eq!(
        error(with_upstream(
            "access: {control-keys: [{ref: a, key: k}]}\nquota: {directory: ' '}\n"
        )),
        "quota.directory must not be empty; there is no default"
    );
    // Without control keys nothing needs a directory.
    assert!(with_upstream("access: {api-keys: [k]}\n").is_ok());
}

/// `quota.directory` stays as written; the assembly layer resolves a relative one against
/// the config file's directory (cooker `load_config`).
#[test]
fn the_quota_directory_is_kept_as_written() {
    let keys = "access: {control-keys: [{ref: a, key: k}]}\n";
    let cfg = with_upstream(&format!("{keys}quota: {{directory: ' data '}}\n")).unwrap();
    assert_eq!(cfg.quota_directory, Some(PathBuf::from("data")));
    let cfg = with_upstream(&format!("{keys}quota: {{directory: /var/q}}\n")).unwrap();
    assert_eq!(cfg.quota_directory, Some(PathBuf::from("/var/q")));
}

#[test]
fn debug_output_has_no_key_values() {
    let cfg = parse(include_str!("../../../docs/examples/slice-1.yaml")).unwrap();
    let debug = format!("{cfg:?}");
    assert!(debug.contains("demo"), "{debug}");
    for secret in ["legacy-key", "demo-key", "sk-mock-upstream"] {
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
    // yaml.v3 (and the config reader that follows it) reads an unquoted `no` or `off` as
    // text, not as a boolean: these are patterns.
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
    // The entry flag: a boolean (YAML 1.1 spellings as the schema reads them), refused otherwise.
    for (value, want) in [
        ("false", false),
        ("'off'", false),
        ("NO", false),
        ("true", true),
        ("yes", true),
    ] {
        assert_eq!(native_flag(value).unwrap(), want, "{value}");
    }
    assert!(entry_native_continuation(&Mapping::new()));
    assert_eq!(
        native_flag("maybe").unwrap_err().to_string(),
        "config.api-keys.openai-compatibility[0].native-continuation has an invalid type"
    );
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

/// `responses.ignore-client-store-false` is outside the Go-generated schema: only a YAML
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

/// `routing.cooldown.save-cooldown-status` reaches the policy.
#[test]
fn save_cooldown_status_reaches_the_policy() {
    assert!(!with_upstream("").unwrap().policy.save_cooldown_status);
    let cfg = with_upstream("routing: {cooldown: {save-cooldown-status: 'on'}}\n").unwrap();
    assert!(cfg.policy.save_cooldown_status);
}
