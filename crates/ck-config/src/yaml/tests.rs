use super::*;

fn refusal(text: &str) -> String {
    Config::parse(text).expect_err(text).to_string()
}

/// A number or boolean in a text setting is refused, not turned into text: `0x1F` would become
/// `31` and `1.50` become `1.5`, another credential or model name than the one written.
#[test]
fn an_unquoted_number_or_boolean_is_no_text() {
    for value in ["12345", "0x1F", "1.50", "true"] {
        for (text, path) in [
            (
                format!("management: {{secret-key: {value}}}\n"),
                "config.management.secret-key",
            ),
            (
                format!("access: {{api-keys: [a, {value}]}}\n"),
                "config.access.api-keys[1]",
            ),
            (
                format!("server: {{discovery: {{interfaces: {{exclude: [{value}]}}}}}}\n"),
                "config.server.discovery.interfaces.exclude[0]",
            ),
            (
                format!("a: &a {value}\noauth: {{excluded-models: {{claude: [*a]}}}}\n"),
                "config.oauth.excluded-models.claude[0]",
            ),
        ] {
            assert_eq!(
                refusal(&text),
                format!("{path} is text: put its value in quotes"),
                "{text}"
            );
        }
        let quoted = Config::parse(&format!("access: {{api-keys: ['{value}', !!str {value}x]}}\n")).unwrap();
        assert_eq!(quoted.client_keys[0].key, value);
    }
}

/// The refusal of a credential of digits does not show it.
#[test]
fn an_integer_past_64_bits_is_refused_without_its_digits() {
    for value in ["123456789012345678901234567890", "-18446744073709551616"] {
        let text = format!("management: {{secret-key: {value}}}\n");
        let error = Config::parse(&text).unwrap_err();
        assert_eq!(format!("{error:#}"), WIDE_INTEGER, "{value}");
    }
}

/// What the parser itself reads as text stays as written.
#[test]
fn text_that_only_looks_like_a_number_is_kept() {
    for value in ["007", "1_000", "2001-12-14", "no", "1h"] {
        let cfg = Config::parse(&format!("access: {{api-keys: [{value}]}}\n")).unwrap();
        assert_eq!(cfg.client_keys[0].key, value);
    }
}

#[test]
fn payload_rule_values_keep_yaml_strings() {
    let doc = read_yaml(
        "requests: {payload: {override: [{params: {underscored: 1_000, leading: 0100, date: 2001-1-2, count: 1000}}]}}\n",
    )
    .unwrap();
    let params = &doc["requests"]["payload"]["override"][0]["params"];
    assert_eq!(params["underscored"].as_str(), Some("1_000"));
    assert_eq!(params["leading"].as_str(), Some("0100"));
    assert_eq!(params["date"].as_str(), Some("2001-1-2"));
    assert_eq!(params["count"].as_u64(), Some(1000));
}

#[test]
fn switches_and_counts_take_their_own_type_only() {
    for value in ["yes", "on", "'true'", "1"] {
        assert_eq!(
            refusal(&format!("routing: {{session-affinity: {value}}}\n")),
            "config.routing.session-affinity has an invalid type",
        );
    }
    for value in ["1.0", "1_0", "'1'", "true"] {
        assert_eq!(
            refusal(&format!("routing: {{retry: {{request-retry: {value}}}}}\n")),
            "config.routing.retry.request-retry has an invalid type",
        );
    }
}

#[test]
fn binary_tag_spellings_are_refused_with_a_line_number() {
    let cases = [
        ("management: {secret-key: !!binary YQ==}\n", 1),
        ("management: {secret-key: !<tag:yaml.org,2002:binary> YQ==}\n", 1),
        (
            "%TAG !cfg! tag:yaml.org,2002:\n---\nmanagement: {secret-key: !cfg!binary YQ==}\n",
            3,
        ),
        ("extra: !!binary [YQ==]\n", 1),
        ("extra: !!binary {value: YQ==}\n", 1),
    ];
    let errors = cases.map(|(text, _)| Config::parse(text).err().map(|e| e.to_string()));
    assert_eq!(errors, cases.map(|(_, line)| Some(format!("{TAG} at line {line}"))));
}

#[test]
fn repeated_anchors_are_refused_with_the_redefinition_line() {
    let cases = [
        "a: &k key-a\nb: &k key-b\nc: &m key-c\napi-keys:\n  gemini:\n    - keys: [{api-key: *k}]\n",
        "a: &x unused\nb: &x {secret-key: !!binary c2VjcmV0}\nmanagement: *x\nc: &y {secret-key: other}\n",
        "a: &x 1\nb: &x 2\nserver:\n  port: *x\n",
        "a: &x [first]\nb: &x [second]\n",
    ];
    let errors = cases.map(|text| Config::parse(text).err().map(|e| e.to_string()));
    assert_eq!(
        errors,
        cases.map(|_| Some("a YAML anchor name is defined more than once in the config file at line 2".into())),
    );
}

#[test]
fn binary_tag_spelling_in_a_text_value_round_trips() {
    use crate::resources::{self, Kind, Resource};

    let key = "example !!binary";
    let resource = Resource::new(Kind::ClientKey, "example", 0, serde_json::json!({"key": key}));
    let (cfg, yaml) = resources::config(&[resource]).unwrap();
    assert_eq!(cfg.client_keys[0].key, key);
    let reread = Config::parse(&yaml).unwrap();
    assert_eq!(reread.client_keys[0].key, key);
}

#[test]
fn binary_tag_spelling_in_a_comment_is_ignored() {
    let cfg = Config::parse("# !!binary is not supported\nserver: {port: 9100}\n").unwrap();
    assert_eq!(cfg.port, 9100);
}

/// A tag is refused wherever it stands, so that no value is read as something else.
#[test]
fn tags_are_refused() {
    for text in [
        "management: {secret-key: !keep secret}\n",
        "requests: {payload: {override: [{params: {a: [!x {b: 1}]}}]}}\n",
        "extra: {!x key: 1}\n",
        "!x server: {port: 1}\n",
    ] {
        assert_eq!(refusal(text), TAG, "{text}");
    }
}

#[test]
fn merge_keys_expand_nested_ones_first() {
    let doc = read_yaml(
        "base: &base {a: 1, b: 1}\nnext: &next {<<: *base, b: 2, c: 2}\n\
         one: {<<: *next, c: 3}\nlist: {<<: [{a: 5}, *next], c: 4}\n",
    )
    .unwrap();
    let yaml = |text: &str| serde_yaml_ng::from_str::<Value>(text).unwrap();
    assert_eq!(doc["one"], yaml("{a: 1, b: 2, c: 3}"));
    assert_eq!(doc["list"], yaml("{a: 5, b: 2, c: 4}"));
    for text in ["a: {<<: 1}\n", "a: {<<: [{b: 1}, 2]}\n"] {
        assert_eq!(read_yaml(text).unwrap_err().to_string(), MERGE_NOT_MAPS, "{text}");
    }
}

#[test]
fn a_leading_bom_is_skipped() {
    let cfg = Config::parse("\u{feff}server: {port: 9100}\nrouting: {retry: {request-retry: 3}}\n").unwrap();
    assert_eq!((cfg.port, cfg.routing.request_retry), (9100, 3));
}
