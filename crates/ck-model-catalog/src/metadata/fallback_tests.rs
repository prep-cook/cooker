use ck_provider::registry::dynamic::Spec;
use ck_provider::registry::{ThinkingSupport, pinned};
use serde_json::{Value, json};

use super::*;
use crate::listing::openai_list;

fn config(yaml: &str) -> Config {
    Config::parse(yaml).unwrap()
}

/// A registered model with the given fields; `id` is the public one.
fn model(kind: &str, id: &str, fields: Value) -> Spec {
    let mut fields = fields;
    fields["id"] = id.into();
    fields["type"] = kind.into();
    serde_json::from_value(fields).unwrap()
}

/// The rows of the OpenAI list, without the identity every one carries.
fn rows(cfg: &Config, models: &[&Spec]) -> Vec<Value> {
    let list = openai_list(models.iter().copied(), Some(cfg));
    let mut rows = list["data"].as_array().unwrap().clone();
    for row in &mut rows {
        for key in ["id", "object", "owned_by", "created"] {
            row.as_object_mut().unwrap().shift_remove(key);
        }
    }
    rows
}

fn row(cfg: &Config, model: &Spec) -> Value {
    rows(cfg, &[model]).remove(0)
}

/// Every static registry model.
fn registry() -> Vec<Spec> {
    let channels: serde_json::Map<String, Value> =
        serde_json::from_str(include_str!("../../../ck-provider/src/registry/models.json")).unwrap();
    channels
        .keys()
        .flat_map(|name| pinned().channel(name))
        .map(|info| {
            let mut raw = info.raw.clone();
            raw.insert("type".into(), info.kind.clone().into());
            serde_json::from_value(Value::Object(raw)).unwrap()
        })
        .collect()
}

#[test]
fn an_empty_root_chain_lists_the_registry_facts_alone() {
    let models = registry();
    assert!(models.len() >= 90);
    let listed = openai_list(models.iter(), Some(&config("metadata: {chain: []}\n")));
    assert_eq!(listed, openai_list(models.iter(), None));
    let known = model(
        "openai",
        "m",
        json!({"context_length": 128_000, "supportedInputModalities": ["text"]}),
    );
    assert_eq!(
        row(&config("metadata: {chain: []}\n"), &known),
        json!({"context_length": 128_000, "supportedInputModalities": ["text"]})
    );
}

#[test]
fn the_default_chain_only_adds_fields_the_registry_lacks() {
    let models = registry();
    let models: Vec<&Spec> = models.iter().collect();
    let filled = rows(&config(""), &models);
    let registered = rows(&config("metadata: {chain: []}\n"), &models);
    // No model is added or dropped, and every registry fact keeps its value.
    assert_eq!(filled.len(), models.len());
    let mut added = 0;
    for ((model, row), registered) in models.iter().zip(&filled).zip(&registered) {
        for (key, value) in row.as_object().unwrap() {
            match registered.get(key) {
                Some(known) => assert_eq!(value, known, "{} {key}", model.id),
                None => added += 1,
            }
        }
        for key in registered.as_object().unwrap().keys() {
            assert!(row.get(key).is_some(), "{} {key}", model.id);
        }
    }
    assert!(added > 0, "the bundled data fills at least one registry gap");
    // A model the sources know, with nothing registered beyond its id.
    let bare = model("claude", "claude-haiku-4-5-20251001", json!({}));
    assert_eq!(
        row(&config(""), &bare).to_string(),
        r#"{"context_length":200000,"max_completion_tokens":64000,"supportedInputModalities":["text","image","pdf"],"supportedOutputModalities":["text"]}"#
    );
    // A registered context length is shown, not replaced.
    let known = model(
        "claude",
        "claude-haiku-4-5-20251001",
        json!({"context_length": 128_000}),
    );
    assert_eq!(row(&config(""), &known)["context_length"], json!(128_000));
}

#[test]
fn declared_zero_and_empty_are_neither_shown_nor_filled() {
    let mut declared = model("claude", "claude-haiku-4-5-20251001", json!({"thinking": {}}));
    // Every numeric and modality field was declared, as 0 or [].
    declared.listing_presence = 0b11_1111;
    assert_eq!(row(&config(""), &declared), json!({}));
    // An unknown model gains nothing.
    let unknown = model("claude", "unknown-model-xyz", json!({}));
    assert_eq!(row(&config(""), &unknown), json!({}));
}

#[test]
fn gemini_rows_take_gemini_names_and_prefer_the_input_limit() {
    let filled = row(&config(""), &model("gemini", "gemini-2.5-pro", json!({})));
    assert_eq!(filled["inputTokenLimit"], json!(1048576));
    assert_eq!(filled["outputTokenLimit"], json!(65536));
    assert!(filled.get("context_length").is_none());
    // `context_length` on a Gemini row already makes the context known.
    let known = model("gemini", "gemini-2.5-pro", json!({"context_length": 5}));
    let shown = row(&config(""), &known);
    assert!(shown.get("inputTokenLimit").is_none());
    // An override reaches both names of one field.
    let cfg = config("metadata: {models: [{match: '*', overrides: {context_window: 9}}]}\n");
    let overridden = row(&cfg, &known);
    assert_eq!(
        (&overridden["context_length"], &overridden["inputTokenLimit"]),
        (&json!(9), &json!(9))
    );
}

/// Reasoning levels from a fixture-free path: a user chain naming a literal source record
/// with effort levels lists `thinking.levels` only when the model has no thinking.
#[test]
fn thinking_levels_fill_only_a_model_without_thinking() {
    let index = bundled::index();
    // Any bundled modelparams record with reasoning levels.
    let mut picked = None;
    for record in index.modelparams.iter() {
        let fields = index.record(record[2]).fields();
        if fields
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|l| !l.is_empty())
        {
            picked = Some((index.str(record[0]).to_owned(), index.str(record[1]).to_owned(), fields));
            break;
        }
    }
    let (key, model_id, fields) = picked.expect("a modelparams record with effort levels");
    let (provider, auth) = key.split_once('|').unwrap();
    let levels: Vec<Value> = fields["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l.get("effort").cloned().unwrap_or_else(|| l.clone()))
        .collect();
    let cfg = config(&format!(
        "metadata: {{chain: [\"modelparams.dev/{provider}/{auth}/{model_id}\"]}}\n"
    ));
    let without = model("openai", "m", json!({}));
    assert_eq!(row(&cfg, &without)["thinking"], json!({ "levels": levels }));
    let mut with = without;
    with.thinking = Some(ThinkingSupport {
        min: 1,
        ..ThinkingSupport::default()
    });
    assert!(row(&cfg, &with).get("thinking").is_none());
}

#[test]
fn user_config_ranks_highest() {
    // A user chain is honoured as written: an external source ahead of @self replaces the
    // registry value.
    let cfg = config("metadata: {chain: [\"models.dev/anthropic/api_key\", \"@self\"]}\n");
    let registered = model(
        "claude",
        "claude-haiku-4-5-20251001",
        json!({"context_length": 7, "thinking": {"min": 1}}),
    );
    let shown = row(&cfg, &registered);
    assert_eq!(shown["context_length"], json!(200000));
    assert!(
        shown.get("thinking").is_none(),
        "external data never replaces a thinking key"
    );
    // Overrides beat everything, in rule order; null clears; levels may be set to [].
    let cfg = config(
        "metadata:\n  models:\n    - match: \"team/**\"\n      overrides: {context_window: 9, output_modalities: [image], supported_reasoning_levels: []}\n    - match: \"team/claude-*\"\n      overrides: {context_window: 10, max_output_tokens: null}\n",
    );
    let fields = json!({"context_length": 7, "max_completion_tokens": 8, "thinking": {"min": 1, "levels": ["low"]}});
    let shown = row(&cfg, &model("claude", "team/claude-haiku-4-5-20251001", fields));
    assert_eq!(shown["context_length"], json!(10));
    assert!(shown.get("max_completion_tokens").is_none());
    assert_eq!(shown["supportedOutputModalities"], json!(["image"]));
    assert_eq!(shown["thinking"], json!({ "levels": [] }));
    // The default chain still fills what the overrides leave alone.
    assert_eq!(shown["supportedInputModalities"], json!(["text", "image", "pdf"]));
    // A rule that does not match changes nothing.
    let other = model("claude", "solo/claude-x", json!({"context_length": 7}));
    assert_eq!(row(&cfg, &other)["context_length"], json!(7));
}

#[test]
fn plans_are_cached_per_config_snapshot() {
    let cfg = config("");
    let a = fallback(&cfg);
    let b = fallback(&cfg);
    assert!(Arc::ptr_eq(&a, &b));
    let spec = model("claude", "claude-haiku-4-5-20251001", json!({}));
    let first = row(&cfg, &spec);
    assert_eq!(a.plans.lock().unwrap().len(), 1);
    assert_eq!(row(&cfg, &spec), first);
    assert_eq!(a.plans.lock().unwrap().len(), 1);
}

#[test]
fn a_large_listing_compiles_each_id_once_in_order() {
    let fb = fallback(&config(
        "metadata: {chain: [], models: [{match: '*', overrides: {context_window: 7}}]}\n",
    ));
    let info = model("openai", "m", json!({})).listing_info();
    let ids: Vec<String> = (0..200_000).map(|i| format!("m{}", i % 100_000)).collect();
    let models: Vec<(&str, &ModelInfo)> = ids.iter().map(|id| (id.as_str(), &info)).collect();
    let edits = fb.listing_edits(&models);
    assert_eq!(edits.len(), 200_000);
    assert!(edits.iter().all(|e| e[0].value == Some(json!(7))));
    assert_eq!(fb.plans.lock().unwrap().len(), 100_000);
}

#[test]
fn ids_a_refresh_replaced_leave_the_plan_cache_at_its_limit() {
    let fb = fallback(&config(""));
    let info = model("openai", "m", json!({})).listing_info();
    let long = |tag: &str| tag.repeat(MAX_CACHED_ID_BYTES / 2);
    let (old, kept, new) = (long("o"), "kept".to_owned(), long("n"));
    fb.listing_edits(&[(&old, &info), (&kept, &info)]);
    fb.listing_edits(&[(&new, &info), (&kept, &info)]);
    let plans = fb.plans.lock().unwrap();
    assert_eq!(plans.len(), 2);
    assert!(plans.contains_key(&new) && plans.contains_key(&kept));
}
