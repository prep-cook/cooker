//! `disabled: true` switches a key group of any family off.

use super::*;

#[test]
fn a_switched_off_group_of_any_family_has_no_credentials() {
    for family in [
        "gemini",
        "interactions",
        "vertex",
        "claude",
        "codex",
        "xai",
        "meta",
        "openai-compatibility",
    ] {
        let group = |name: &str, key: &str, disabled: bool| {
            format!(
                "    - {{name: {name}, disabled: {disabled}, base-url: 'http://127.0.0.1:9/v1', \
                 keys: [{{api-key: {key}}}]}}\n"
            )
        };
        let text = format!(
            "api-keys:\n  {family}:\n{}{}",
            group("off", "fake-off", true),
            group("on", "fake-on", false)
        );
        let cfg = Config::parse(&text).unwrap();
        let credentials = from_config(&cfg);
        let keys: Vec<_> = credentials.iter().map(|c| c.attributes["api_key"].as_str()).collect();
        assert_eq!(keys, ["fake-on"], "{family}");
        // The place in the document counts the switched-off group.
        if let Some(at) = config_key_location(&cfg, &credentials[0].id) {
            assert_eq!((at.group, at.key), (1, 0), "{family}");
        }
    }
}
