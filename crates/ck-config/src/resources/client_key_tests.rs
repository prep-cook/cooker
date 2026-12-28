//! How a client key's spec compiles, splits back and keeps its id.

use super::*;
use serde_json::json;

fn key(id: &str, ord: i64, spec: Json) -> Resource {
    Resource::new(Kind::ClientKey, id, ord, spec)
}

/// The ids and specs of the client keys among `resources`.
fn specs(resources: &[Resource]) -> Vec<(&str, &Json)> {
    (resources.iter().filter(|r| r.kind == Kind::ClientKey))
        .map(|r| (r.id.as_str(), &r.spec))
        .collect()
}

#[test]
fn a_key_compiles_to_text_or_a_mapping_and_splits_back() {
    let limited = json!({
        "key": "two", "disabled": false, "expires-at": "2027-01-31T00:00:00Z",
        "limit": {"tokens": 5, "reset": "day"},
        "models": ["claude-sonnet-*"], "max-concurrent-requests": 2, "requests-per-minute": 30,
    });
    // Stored out of order: the runtime's ids follow the list, not the input.
    let resources = [key("a", 2, json!({"key": "one"})), key("b", 1, limited.clone())];
    let (cfg, _) = config(&resources).unwrap();
    let ids: Vec<_> = (cfg.client_keys.iter())
        .map(|k| (k.id.as_str(), k.key.as_str()))
        .collect();
    assert_eq!(ids, [("b", "two"), ("a", "one")]);
    assert_eq!(
        document(&resources, false)["access"]["api-keys"],
        json!([limited, "one"])
    );
    let split = split(&document(&resources, true), &resources).unwrap();
    assert_eq!(specs(&split), [("b", &limited), ("a", &json!({"key": "one"}))]);
}

#[test]
fn a_bad_spec_is_refused_at_its_field() {
    for (spec, pointer) in [
        (json!({"key": "k", "quota": 1}), "/quota"),
        (json!({"key": "k", "disabled": "maybe"}), "/disabled"),
        (json!({"key": "k", "expires-at": "tomorrow"}), "/expires-at"),
        (
            json!({"key": "k", "limit": {"tokens": 1, "reset": "day", "x": 1}}),
            "/limit/x",
        ),
        (
            json!({"key": "k", "limit": {"tokens": 0, "reset": "day"}}),
            "/limit/tokens",
        ),
        (json!({"key": "k", "limit": {"tokens": 1}}), "/limit/reset"),
        (json!({"key": "k", "models": []}), "/models"),
        (json!({"key": "k", "models": [""]}), "/models/0"),
        (
            json!({"key": "k", "max-concurrent-requests": 0}),
            "/max-concurrent-requests",
        ),
        (json!({"key": "k", "requests-per-minute": 0}), "/requests-per-minute"),
    ] {
        let fault = config(&[key("bad", 0, spec.clone())]).unwrap_err();
        let named = (fault.resource.as_deref(), fault.pointer.as_deref());
        assert_eq!(named, (Some("client-key/bad"), Some(pointer)), "{spec}: {fault}");
    }
    for spec in [json!({}), json!({"key": " "}), json!({"key": 1}), json!("k")] {
        assert!(check(&key("bad", 0, spec.clone())).is_err(), "{spec}");
    }
}

/// The count of a key is filed by its id, so an import may not hand it to another key.
#[test]
fn an_imported_key_keeps_the_id_of_its_value_and_takes_no_other() {
    let held = [
        key("alice", 0, json!({"key": "one"})),
        key("key-1", 1, json!({"key": "two"})),
    ];
    let text = "access: {api-keys: [new, {key: two, disabled: true}, one]}\n";
    let next = import_yaml(text, &held).unwrap();
    let disabled = json!({"key": "two", "disabled": true});
    let expected = [
        ("key-2", &json!({"key": "new"})),
        ("key-1", &disabled),
        ("alice", &json!({"key": "one"})),
    ];
    assert_eq!(specs(&next), expected);
}

#[test]
fn new_keys_are_numbered_past_every_id_in_use() {
    let held = [key("key-2", 0, json!({"key": "gone"}))];
    let next = import_yaml("access: {api-keys: [a, b, c]}\n", &held).unwrap();
    let ids: Vec<&str> = specs(&next).iter().map(|(id, _)| *id).collect();
    assert_eq!(ids, ["key-1", "key-3", "key-4"]);
}

#[test]
fn a_read_hides_the_key_and_shows_what_limits_it() {
    let limit = json!({"tokens": 5, "reset": "day"});
    let r = key(
        "a",
        0,
        json!({"key": "secret-value", "expires-at": "2027-01-31T00:00:00Z", "limit": limit}),
    );
    let shown = json!({"key": SECRET, "expires-at": "2027-01-31T00:00:00Z", "limit": limit});
    assert_eq!(redacted(&r).spec, shown);
    let mut annotated = shown;
    annotated["@id"] = "a".into();
    assert_eq!(document_for_read(&[r])["access"]["api-keys"], json!([annotated]));
}

#[test]
fn reimport_matches_trimmed_key() {
    let old = [key("held", 0, json!({"key": "demo-client "}))];
    let next = import_yaml("access: {api-keys: [' demo-client']}", &old).unwrap();
    assert_eq!(specs(&next)[0].0, "held");
    let other = import_file("access: {api-keys: [other-client]}", &next).unwrap();
    assert_ne!(specs(&other)[0].0, "held");
}
