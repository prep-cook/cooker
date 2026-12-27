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

#[test]
fn each_credential_marks_the_one_entry_it_comes_from() {
    let cfg = Config::parse(
        "api-keys:\n  gemini:\n    - {keys: [{api-key: fake-one}, {api-key: fake-one}, {api-key: fake-two}]}\n  \
         openai-compatibility:\n    - {name: up, base-url: 'http://127.0.0.1:1/v1', keys: [{api-key: fake-up}]}\n",
    )
    .unwrap();
    let mut root = serde_json::to_value(ck_config::AsJson(&cfg.document)).unwrap();
    inject(&mut root, &cfg, &HashMap::new());
    let made = credentials::from_config(&cfg);
    let index = |i: usize| json!(credentials::auth_index(&made[i]));
    let keys = &root["api-keys"]["gemini"][0]["keys"];
    assert_eq!(keys[0]["auth_index"], index(0), "{root}");
    assert_eq!(keys[1].get("auth_index"), None, "{root}");
    assert_eq!(keys[2]["auth_index"], index(1), "{root}");
    let compatible = &root["api-keys"]["openai-compatibility"][0]["keys"][0];
    assert_eq!(compatible["auth_index"], index(2), "{root}");
}
