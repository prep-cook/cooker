use serde_json::json;

use super::*;

#[test]
fn a_switched_off_group_gets_no_index_and_does_not_shift_the_next() {
    let text = "api-keys:\n  claude:\n    - {disabled: true, keys: [{api-key: fake-off}]}\n    \
                - {keys: [{api-key: fake-on}]}\n";
    let cfg = Config::parse(text).unwrap();
    let mut root = serde_json::to_value(ck_config::AsJson(&cfg.document)).unwrap();
    inject(&mut root, &cfg, &HashMap::new());
    let groups = &root["api-keys"]["claude"];
    let on = credentials::auth_index(&credentials::from_config(&cfg)[0]);
    assert_eq!(groups[0]["keys"][0].get("auth_index"), None, "{root}");
    assert_eq!(groups[1]["keys"][0]["auth_index"], json!(on), "{root}");
}

#[test]
fn a_group_switched_off_by_a_yaml_1_1_spelling_gets_no_index() {
    let cfg = Config::parse(
        "api-keys:\n  claude:\n    - {disabled: true, keys: [{api-key: fake-off}]}\n    \
         - {keys: [{api-key: fake-on}]}\n",
    )
    .unwrap();
    let mut root = serde_json::to_value(ck_config::AsJson(&cfg.document)).unwrap();
    // As a resource patched with this spelling is stored.
    root["api-keys"]["claude"][0]["disabled"] = json!("yes");
    inject(&mut root, &cfg, &HashMap::new());
    let groups = &root["api-keys"]["claude"];
    let on = credentials::auth_index(&credentials::from_config(&cfg)[0]);
    assert_eq!(groups[0]["keys"][0].get("auth_index"), None, "{root}");
    assert_eq!(groups[1]["keys"][0]["auth_index"], json!(on), "{root}");
}
