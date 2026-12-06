// Source: xz-dev/openai-api-pi-extension efd65ed tests/model-metadata.test.ts
// (parseChainEntry, parseMetadataConfig) for the cases that apply to this block.

use serde_json::json;

use super::*;

fn error(yaml: &str) -> String {
    format!("{:#}", Config::parse(yaml).unwrap_err())
}

#[test]
fn absent_block_reads_the_default_chain_and_no_rules() {
    let cfg = Config::parse("").unwrap();
    let m = metadata(&cfg);
    assert_eq!(m.chain, DEFAULT_CHAIN);
    assert!(m.rules.is_empty());
    let cfg = Config::parse("metadata: {models: []}\n").unwrap();
    assert_eq!(metadata(&cfg).chain, DEFAULT_CHAIN);
}

#[test]
fn explicit_empty_chain_is_kept_and_rules_match_in_order() {
    let cfg = Config::parse(
        "metadata:\n  chain: []\n  models:\n    - match: \"nim/**\"\n      chain: [\"models.dev/nvidia/api_key\", \"@default\"]\n    - match: \"nim/*\"\n      overrides: {context_window: 5, output_modalities: [image], max_output_tokens: null}\n    - match: \"x\"\n",
    )
    .unwrap();
    let m = metadata(&cfg);
    assert!(m.chain.is_empty());
    assert_eq!(m.matching("nim/a"), [0, 1]);
    assert_eq!(m.matching("nim/a/b"), [0]);
    assert!(m.matching("x/nim/a").is_empty());
    assert_eq!(
        m.rules[0].chain.as_deref().unwrap(),
        ["models.dev/nvidia/api_key", "@default"]
    );
    assert_eq!(
        serde_json::Value::Object(m.rules[1].overrides.clone().unwrap()),
        json!({"context_window": 5, "output_modalities": ["image"], "max_output_tokens": null})
    );
}

#[test]
fn invalid_blocks_fail_with_the_field_path() {
    let rows = [
        // The schema walk refuses wrong section shapes first, with its own wording.
        ("metadata: [x]", "metadata must be a mapping"),
        (
            "metadata: {chain: [\"@default\"]}",
            "metadata.chain item \"@default\": @default expands the root chain and is only allowed inside model rules",
        ),
        (
            "metadata: {chain: [\"models.dev/*/api_key\"]}",
            "metadata.chain item \"models.dev/*/api_key\": invalid provider \"*\" in \"models.dev/*/api_key\"",
        ),
        (
            "metadata: {chain: [\"@upstream\"]}",
            "metadata.chain item \"@upstream\": unknown record source \"@upstream\"; available: @self",
        ),
        // String fields decode scalar spellings as strings, as Go does.
        (
            "metadata: {chain: [5]}",
            "metadata.chain item \"5\": invalid site \"5\" in \"5\"",
        ),
        ("metadata: {chain: [[a]]}", "metadata.chain[0] has an invalid type"),
        ("metadata: {models: {a: 1}}", "config.metadata.models must be a list"),
        (
            "metadata: {models: [{chain: []}]}",
            "metadata.models[0].match: expected a non-empty glob string",
        ),
        (
            "metadata: {models: [{match: m, chain: [\"models.dev/a/oauth\"]}]}",
            "metadata.models[0].chain item \"models.dev/a/oauth\": invalid access \"oauth\" in \"models.dev/a/oauth\"",
        ),
        (
            "metadata: {models: [{match: m, overrides: [1]}]}",
            "metadata.models[0].overrides: expected a mapping",
        ),
        (
            "metadata: {models: [{match: m, overrides: {id: x}}]}",
            "metadata.models[0].overrides.id: overrides may not set id; supported fields: context_window, max_input_tokens, max_output_tokens, input_modalities, output_modalities, supported_reasoning_levels",
        ),
        (
            "metadata: {models: [{match: m, overrides: {context_window: 0}}]}",
            "metadata.models[0].overrides.context_window: expected a positive integer or null",
        ),
        (
            "metadata: {models: [{match: m, overrides: {input_modalities: text}}]}",
            "metadata.models[0].overrides.input_modalities: expected a list of non-empty strings or null",
        ),
    ];
    for (yaml, want) in rows {
        let got = error(yaml);
        assert!(got.contains(want), "{yaml}\n got: {got}\nwant: {want}");
    }
}

#[test]
fn accepted_shapes() {
    for yaml in [
        "metadata: {chain: [\"@self\"]}",
        "metadata: {chain: [\"modelparams.dev/x/subscription/a/b\"]}",
        "metadata: {models: [{match: m, chain: []}]}",
        "metadata: {models: [{match: m, chain: [\"@default\", \"@self\"]}]}",
        "metadata: {models: [{match: m, overrides: {supported_reasoning_levels: [], context_window: null}}]}",
    ] {
        Config::parse(yaml).unwrap_or_else(|e| panic!("{yaml}: {e:#}"));
    }
    // The schema refuses a null block, as for every other mapping section.
    assert!(error("metadata:").contains("metadata must be a mapping"));
}

#[test]
fn the_strict_schema_knows_the_block() {
    let rows = [
        (
            "metadata: {chain: [\"@self\"], models: [{match: m, chain: [\"@self\"], overrides: {context_window: 1}}]}",
            true,
        ),
        ("metadata: {include_models: [\"**\"]}", false),
        ("metadata: {sync_max_context_window: [\"**\"]}", false),
        ("metadata: {models: [{match: m, overide: {}}]}", false),
    ];
    for (yaml, accepted) in rows {
        let doc = serde_yaml_ng::from_str::<Value>(&format!("config-version: 8\n{yaml}\n")).unwrap();
        assert_eq!(crate::validate_config_fields(&doc, true).is_ok(), accepted, "{yaml}");
    }
}
