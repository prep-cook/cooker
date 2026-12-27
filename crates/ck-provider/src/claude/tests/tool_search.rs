use super::*;

/// Go `TestClaudeExecutor_SupportsNativeToolSearch`: which credentials take Codex
/// tool_search natively, while the switch is on (and none while it is off).
#[test]
fn native_tool_search_support_matches_go() {
    const GATEWAY: &str = "https://gateway.example.test";
    let on = "upstream:\n  claude:\n    tool-search: true\n";
    let forced = format!(
        "{on}api-keys:\n  claude:\n    - name: claude-1\n      base-url: {GATEWAY}\n      keys:\n        - api-key: k\n          native-tool-search: true\n"
    );
    type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)], &'a str, bool);
    let cases: &[Case] = &[
        ("default origin", on, &[("api_key", "k")], "claude-sonnet-4-5", true),
        (
            "explicit anthropic",
            on,
            &[("api_key", "k"), ("base_url", "https://api.anthropic.com")],
            "claude-sonnet-4-5",
            true,
        ),
        (
            "anthropic with port",
            on,
            &[("api_key", "k"), ("base_url", "https://api.anthropic.com:443/")],
            "claude-sonnet-4-5",
            true,
        ),
        (
            "plain http anthropic",
            on,
            &[("api_key", "k"), ("base_url", "http://api.anthropic.com")],
            "claude-sonnet-4-5",
            false,
        ),
        (
            "gateway",
            on,
            &[("api_key", "k"), ("base_url", GATEWAY)],
            "claude-sonnet-4-5",
            false,
        ),
        (
            "gateway forced by attribute",
            on,
            &[("api_key", "k"), ("base_url", GATEWAY), ("native_tool_search", "TRUE")],
            "claude-sonnet-4-5",
            true,
        ),
        (
            "gateway forced by config",
            &forced,
            &[("api_key", "k"), ("base_url", GATEWAY)],
            "claude-sonnet-4-5",
            true,
        ),
        (
            "legacy model on anthropic",
            on,
            &[("api_key", "k")],
            "claude-opus-4-1-20250805",
            false,
        ),
        (
            "legacy model on forced gateway",
            on,
            &[("api_key", "k"), ("base_url", GATEWAY), ("native_tool_search", "true")],
            "claude-3-7-sonnet-20250219",
            false,
        ),
        ("switch off", "", &[("api_key", "k")], "claude-sonnet-4-5", false),
    ];
    for (name, cfg, attrs, model, want) in cases {
        let mut credential = harness_credential();
        credential.attributes = attrs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        let supports = native_tool_search(&Config::parse(cfg).unwrap());
        assert_eq!(supports(&credential, model), *want, "{name}");
    }
}
