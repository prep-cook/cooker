// Source: xz-dev/openai-api-pi-extension efd65ed tests/model-metadata.test.ts (vectors
// recorded from its compileCatalog calls) and the extension's compiler over AI-gateway's
// pinned source tables (tools/metadata-golden.mjs).

use std::io::Read;

use serde_json::{Map, Value, json};

use super::index::skeleton;
use super::index_build::IndexData;
use super::*;

fn gunzip_json(gz: &[u8]) -> Value {
    let mut text = String::new();
    flate2::read::GzDecoder::new(gz).read_to_string(&mut text).unwrap();
    serde_json::from_str(&text).unwrap()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_owned())
        .collect()
}

const SELF_ROW: &str = r#"{"context_window":1,"name":"self-name","supported_reasoning_levels":[]}"#;

/// The model as the recorder writes it.
fn view(m: &CompiledModel, self_row: &Map<String, Value>) -> Value {
    let plan: Vec<Value> = m
        .plan
        .iter()
        .map(|n| match n {
            PlanNode::Record { keyword } => json!({ "record": keyword }),
            PlanNode::External(e) => json!({ "entry": e.entry, "fields": e.fields, "canonical": e.canonical }),
        })
        .collect();
    let resolved = resolve_chain_fields(m, |k, _| (k == "@self").then(|| self_row.clone()));
    json!({
        "publicId": m.public_id,
        "matchedRules": m.matched_rules,
        "plan": plan,
        "unresolved": m.unresolved,
        "canonical": m.canonical,
        "skipped": m.skipped_entries.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
        "overridePatches": m.override_patches,
        "resolved": resolved,
    })
}

fn rules_of(config: &Value) -> Vec<Rule> {
    config
        .get("models")
        .and_then(Value::as_array)
        .map(|rules| {
            rules
                .iter()
                .map(|r| Rule {
                    chain: r.get("chain").map(strings),
                    overrides: r.get("overrides").and_then(Value::as_object).cloned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// pi's `DEFAULT_CHAIN`, which the recorded vectors use when they set no chain.
const PI_DEFAULT_CHAIN: [&str; 3] = [
    "models.dev/@creator/api_key",
    "modelparams.dev/@creator/api_key",
    "@self",
];

fn pi_default_chain() -> Vec<String> {
    PI_DEFAULT_CHAIN.iter().map(|s| (*s).to_owned()).collect()
}

/// Every model's view, with `canonical` taken from `want` where the chain has no external
/// entry: this host skips the internal query for such chains (a diagnostic-only field).
/// With `names: false`, `name` fields are dropped from both sides: the bundled statics do
/// not store them, since the fallback never fills a name.
fn compare(
    models: &[CompiledModel],
    want: &[Value],
    self_row: &Map<String, Value>,
    keys: &[&str],
    context: &str,
    names: bool,
) {
    fn strip(v: &mut Value) {
        match v {
            Value::Object(m) => {
                m.shift_remove("name");
                m.values_mut().for_each(strip);
            }
            Value::Array(a) => a.iter_mut().for_each(strip),
            _ => {}
        }
    }
    assert_eq!(models.len(), want.len(), "{context}");
    for (m, w) in models.iter().zip(want) {
        let mut g = view(m, self_row);
        let mut w = w.clone();
        if !m.external_chain {
            g["canonical"] = w["canonical"].clone();
        }
        if !names {
            for key in ["plan", "resolved"] {
                strip(&mut g[key]);
                strip(&mut w[key]);
            }
        }
        for key in keys {
            assert_eq!(
                g[key].to_string(),
                w[key].to_string(),
                "{context} {} {key}",
                m.public_id
            );
        }
    }
}

/// Every compileCatalog call the extension's own test suite makes, replayed: same plan,
/// unresolved entries, canonical identity, skips, patches and resolved fields, or the
/// same per-model error.
#[test]
fn extension_test_vectors_compile_identically() {
    let vectors = gunzip_json(include_bytes!("../../tests/data/metadata-extension-vectors.json.gz"));
    let self_row: Map<String, Value> = serde_json::from_str(SELF_ROW).unwrap();
    let vectors = vectors.as_array().unwrap();
    assert!(vectors.len() >= 80, "recorded vectors: {}", vectors.len());
    for (n, v) in vectors.iter().enumerate() {
        let config = &v["config"];
        let root = config.get("chain").map(strings).unwrap_or_else(pi_default_chain);
        let rules = rules_of(config);
        let ids = strings(&v["publicIds"]);
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let matches: Vec<Vec<usize>> = v
            .get("ruleMatches")
            .and_then(Value::as_array)
            .map(|m| {
                m.iter()
                    .map(|l| {
                        l.as_array()
                            .unwrap()
                            .iter()
                            .map(|i| i.as_u64().unwrap() as usize)
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();
        let tables = tables::SourceTables::from_value(v["tables"].clone());
        let degraded: Vec<Site> = v["tables"]["degraded"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|d| d.get("scope").is_none())
            .map(|d| {
                if d["site"] == "models.dev" {
                    Site::ModelsDev
                } else {
                    Site::Modelparams
                }
            })
            .collect();
        let index = IndexData::build(&tables, true);
        let compiled = compile(&root, &rules, &ids, &matches, index.view(), &degraded);
        if let Some(error) = v.get("error").and_then(Value::as_str) {
            let compiled = compiled.unwrap();
            assert_eq!(compiled.errors.len(), 1, "vector {n}: {error}");
            assert_eq!(compiled.errors[0].error.to_string(), error, "vector {n}");
            continue;
        }
        let compiled = compiled.unwrap_or_else(|e| panic!("vector {n}: {e}"));
        assert!(compiled.errors.is_empty(), "vector {n}: {:?}", compiled.errors);
        let keys = [
            "publicId",
            "matchedRules",
            "plan",
            "unresolved",
            "canonical",
            "skipped",
            "overridePatches",
            "resolved",
        ];
        compare(
            &compiled.models,
            v["models"].as_array().unwrap(),
            &self_row,
            &keys,
            &format!("vector {n}"),
            true,
        );
    }
}

/// The extension's compiler over the full pinned tables versus this port over the bundled
/// statics: every static registry id and the synthetic query shapes, under the default
/// chain, an explicit-provider chain and a literal-model chain.
#[test]
fn bundled_statics_compile_like_the_extension_over_full_tables() {
    let golden = gunzip_json(include_bytes!("../../tests/data/metadata-golden.json.gz"));
    assert_eq!(DATA_VERSIONS, ("0.0.117", "2026-10-27T05:33:37.740Z", "0.0.72"));
    let self_row: Map<String, Value> = serde_json::from_str(r#"{"context_window":1,"name":"self-name"}"#).unwrap();
    let mut compared = 0;
    for (name, run) in golden.as_object().unwrap() {
        let chain = strings(&run["chain"]);
        let want = run["models"].as_array().unwrap();
        let ids: Vec<String> = want
            .iter()
            .map(|m| m["publicId"].as_str().unwrap().to_owned())
            .collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let compiled = compile(&chain, &[], &ids, &[], bundled::index(), &[]).unwrap();
        assert!(compiled.errors.is_empty(), "{name}: {:?}", compiled.errors);
        compare(
            &compiled.models,
            want,
            &self_row,
            &["plan", "unresolved", "canonical", "skipped", "resolved"],
            name,
            false,
        );
        compared += want.len();
    }
    assert!(compared >= 300, "compared {compared}");
}

/// `data/source-index.rs` is exactly the flat index of the bundled tables.
#[test]
fn bundled_index_is_generated_from_the_bundled_tables() {
    let tables = tables::SourceTables::bundled();
    assert!(tables.degraded.is_empty(), "{:?}", tables.degraded);
    let generated = IndexData::build(&tables, false).to_rust(&tables);
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/data/source-index.rs");
    if std::env::var_os("CK_REGENERATE_SOURCE_INDEX").is_some() {
        std::fs::write(path, &generated).unwrap();
    }
    assert!(
        generated == include_str!("../../data/source-index.rs"),
        "data/source-index.rs is stale; rerun with CK_REGENERATE_SOURCE_INDEX=1"
    );
}

#[test]
fn degraded_sites_resolve_no_external_entry() {
    let compiled = compile(
        &pi_default_chain(),
        &[],
        &["gpt-5"],
        &[],
        bundled::index(),
        &[Site::ModelsDev, Site::Modelparams],
    )
    .unwrap();
    let m = &compiled.models[0];
    assert_eq!(
        m.plan,
        [PlanNode::Record {
            keyword: "@self".into()
        }]
    );
    assert_eq!(
        m.unresolved,
        [
            "models.dev/@creator/api_key/@id",
            "modelparams.dev/@creator/api_key/@id"
        ]
    );
    let tables = tables::SourceTables::decode(b"not gzip");
    let sites: Vec<Site> = tables.degraded.iter().map(|d| d.site).collect();
    assert_eq!(sites, [Site::ModelsDev, Site::Modelparams]);
}

#[test]
fn chain_entry_forms_and_errors() {
    let parse = |t: &str| parse_chain_entry(t, "p");
    assert_eq!(
        parse("models.dev/anthropic/api_key").unwrap(),
        ChainEntry::External {
            site: Site::ModelsDev,
            provider: "anthropic".into(),
            access: Access::ApiKey,
            model: "@id".into()
        }
    );
    assert_eq!(
        parse("modelparams.dev/x/subscription/a/b/c").unwrap(),
        ChainEntry::External {
            site: Site::Modelparams,
            provider: "x".into(),
            access: Access::Subscription,
            model: "a/b/c".into()
        }
    );
    assert_eq!(
        parse("@self").unwrap(),
        ChainEntry::Record {
            keyword: "@self".into()
        }
    );
    for (token, message) in [
        (
            "models.dev/*/api_key",
            r#"invalid provider "*" in "models.dev/*/api_key""#,
        ),
        (
            "models.dev/a/api_key/x*",
            r#"invalid model id "x*" in "models.dev/a/api_key/x*""#,
        ),
        (
            "example.com/a/api_key",
            r#"invalid site "example.com" in "example.com/a/api_key""#,
        ),
        (
            "models.dev/a/oauth",
            r#"invalid access "oauth" in "models.dev/a/oauth""#,
        ),
        ("@upstream", r#"unknown record source "@upstream"; available: @self"#),
        (" @self", "chain entries must be non-empty strings"),
        (
            "@default",
            "@default is expanded before entry parsing and must not reach parseChainEntry",
        ),
    ] {
        assert_eq!(parse(token).unwrap_err().message, message, "{token}");
    }
    let root = pi_default_chain();
    let expanded = expand_chain(&["@self".into(), "@default".into()], &root, "p").unwrap();
    assert_eq!(expanded.len(), 4);
    assert_eq!(
        expand_chain(&["bad".into()], &root, "x").unwrap_err().path,
        r#"x item "bad""#
    );
}

#[test]
fn query_expansion_shapes() {
    assert_eq!(query_segment("team/sub/claude-x"), "claude-x");
    assert_eq!(query_segment("plain"), "plain");
    // Case canonicalization follows the non-unicode JavaScript `i` flag: a non-ASCII letter
    // never folds onto ASCII (U+017F long s stays apart from `s`).
    assert_eq!(skeleton("Gpt-4.1_mini"), "GPT41MINI");
    assert!(!QueryPattern::new("\u{17f}").unwrap().matches("s"));
    assert!(is_separator('\u{feff}') && !is_separator('\u{85}'));
    assert_eq!(strip_date("m-2025-06-17"), Some("m"));
    assert_eq!(strip_date("m-20250617"), Some("m"));
    assert_eq!(strip_date("m-2025061"), None);
    let p = QueryPattern::new("a--b").unwrap();
    assert!(p.matches("ab") && p.matches("A_b") && p.matches("a_.b"));
    assert!(!p.matches("a---b"));
    let p = QueryPattern::new("a+b(c)").unwrap();
    assert!(p.matches("A+B(C)") && !p.matches("axbxc"));
    assert!(QueryPattern::new("-._ ").is_none());
}

#[test]
fn field_layer_and_merge_patch() {
    assert!(!field_is_valid("context_window", Some(&json!(0))));
    assert!(field_is_missing("context_window", Some(&json!(0))));
    assert!(!field_is_missing("supported_reasoning_levels", Some(&json!([]))));
    assert!(field_is_missing("name", Some(&json!("  "))));
    let row =
        json!({"context_length": 5, "max_tokens": 3, "display_name": "N", "capabilities": {"effort_tiers": ["low"]}});
    let fields = normalize_fields(row.as_object().unwrap());
    assert_eq!(
        Value::Object(fields).to_string(),
        r#"{"context_window":5,"max_output_tokens":3,"supported_reasoning_levels":["low"],"name":"N"}"#
    );
    let mut target = json!({"a": {"b": 1, "c": 2}, "d": [1], "e": 1})
        .as_object()
        .unwrap()
        .clone();
    let patch = json!({"a": {"b": null, "x": 3}, "d": [2], "e": {"f": 1}, "__proto__": {"polluted": true}});
    merge_patch(&mut target, patch.as_object().unwrap());
    assert_eq!(
        Value::Object(target).to_string(),
        r#"{"a":{"c":2,"x":3},"d":[2],"e":{"f":1}}"#
    );
}
