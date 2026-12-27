use ck_provider::registry::{ModelInfo, pinned};
use serde_json::{Map, Value, json};

use super::*;

fn fallback_for(yaml: &str) -> Arc<Fallback> {
    fallback(&Config::parse(yaml).unwrap())
}

fn model(kind: &str, raw: Value) -> ModelInfo {
    let mut raw = raw.as_object().unwrap().clone();
    raw.insert("type".into(), kind.into());
    let info = ModelInfo::from_raw(raw).unwrap();
    assert_eq!(info.kind, kind);
    info
}

fn obj(v: Value) -> Map<String, Value> {
    v.as_object().unwrap().clone()
}

/// Every static registry model with its public id.
fn registry() -> Vec<(String, ModelInfo)> {
    let channels: Map<String, Value> =
        serde_json::from_str(include_str!("../../../ck-provider/src/registry/models.json")).unwrap();
    channels
        .keys()
        .flat_map(|name| pinned().channel(name).iter().map(|m| (m.id.clone(), m.clone())))
        .collect()
}

#[test]
fn an_empty_root_chain_lists_every_registry_row_byte_identically() {
    let fb = fallback_for("metadata: {chain: []}\n");
    let models = registry();
    assert!(models.len() >= 90);
    let pairs: Vec<(&str, &ModelInfo)> = models.iter().map(|(id, m)| (id.as_str(), m)).collect();
    let filled = fb.fill_many(&pairs);
    assert_eq!(filled.len(), models.len());
    for ((id, m), row) in models.iter().zip(&filled) {
        assert_eq!(
            Value::Object(row.clone()).to_string(),
            Value::Object(m.raw.clone()).to_string(),
            "{id}"
        );
    }
}

#[test]
fn the_default_chain_only_adds_fields_the_registry_lacks() {
    let fb = fallback_for("");
    let models = registry();
    let pairs: Vec<(&str, &ModelInfo)> = models.iter().map(|(id, m)| (id.as_str(), m)).collect();
    let filled = fb.fill_many(&pairs);
    // No model is added or dropped, and every registry key keeps its value and position.
    assert_eq!(filled.len(), models.len());
    let mut added = 0;
    for ((id, m), row) in models.iter().zip(&filled) {
        let original: Vec<(&String, &Value)> = m.raw.iter().collect();
        let kept: Vec<(&String, &Value)> = row.iter().take(original.len()).collect();
        assert_eq!(kept, original, "{id}");
        for key in row.keys().skip(original.len()) {
            assert!(
                [
                    "context_length",
                    "inputTokenLimit",
                    "max_completion_tokens",
                    "outputTokenLimit",
                    "supportedInputModalities",
                    "supportedOutputModalities",
                    "thinking"
                ]
                .contains(&key.as_str()),
                "{id} {key}"
            );
            added += 1;
        }
    }
    assert!(added > 0, "the bundled data fills at least one registry gap");
    // A model the sources know, with nothing registered beyond its id.
    let bare = model("claude", json!({"id": "claude-haiku-4-5-20251001"}));
    let row = fb.fill("claude-haiku-4-5-20251001", &bare);
    assert_eq!(
        Value::Object(row).to_string(),
        r#"{"id":"claude-haiku-4-5-20251001","type":"claude","context_length":200000,"max_completion_tokens":64000,"supportedInputModalities":["text","image","pdf"],"supportedOutputModalities":["text"]}"#
    );
}

#[test]
fn present_values_stay_known_even_when_zero_false_or_empty() {
    let fb = fallback_for("");
    let raw = json!({"id": "claude-haiku-4-5-20251001", "context_length": 0, "max_completion_tokens": false, "supportedInputModalities": [], "supportedOutputModalities": null, "thinking": {}});
    let info = model("claude", raw.clone());
    let mut want = obj(raw);
    want.insert("type".into(), "claude".into());
    assert_eq!(fb.fill("claude-haiku-4-5-20251001", &info), want);
    // An unknown model gains nothing.
    let unknown = model("claude", json!({"id": "unknown-model-xyz"}));
    assert_eq!(fb.fill("unknown-model-xyz", &unknown), unknown.raw);
}

#[test]
fn gemini_rows_take_gemini_names_and_prefer_the_input_limit() {
    let fb = fallback_for("");
    let info = model("gemini", json!({"id": "gemini-2.5-pro"}));
    let row = fb.fill("gemini-2.5-pro", &info);
    assert_eq!(row["inputTokenLimit"], json!(1048576));
    assert_eq!(row["outputTokenLimit"], json!(65536));
    assert!(!row.contains_key("context_length"));
    // `context_length` on a Gemini row already makes the context known.
    let info = model("gemini", json!({"id": "gemini-2.5-pro", "context_length": 5}));
    let row = fb.fill("gemini-2.5-pro", &info);
    assert!(!row.contains_key("inputTokenLimit"));
}

/// Reasoning levels from a fixture-free path: a user chain naming a literal source record
/// with effort levels fills `thinking.levels` only when the row has no `thinking` key.
#[test]
fn thinking_levels_fill_only_a_row_without_thinking() {
    let index = bundled::index();
    // Any bundled modelparams record with reasoning levels.
    let mut picked = None;
    for row in index.modelparams.iter() {
        let fields = index.record(row[2]).fields();
        if fields
            .get("supported_reasoning_levels")
            .and_then(Value::as_array)
            .is_some_and(|l| !l.is_empty())
        {
            picked = Some((index.str(row[0]).to_owned(), index.str(row[1]).to_owned(), fields));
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
    let yaml = format!("metadata: {{chain: [\"modelparams.dev/{provider}/{auth}/{model_id}\"]}}\n");
    let fb = fallback_for(&yaml);
    let row = fb.fill("m", &model("openai", json!({"id": "m"})));
    assert_eq!(row["thinking"], json!({ "levels": levels }));
    let with = model("openai", json!({"id": "m", "thinking": {"min": 1}}));
    assert_eq!(fb.fill("m", &with)["thinking"], json!({"min": 1}));
}

#[test]
fn user_config_ranks_highest() {
    // A user chain is honoured as written: an external source ahead of @self replaces the
    // registry value.
    let fb = fallback_for("metadata: {chain: [\"models.dev/anthropic/api_key\", \"@self\"]}\n");
    let info = model(
        "claude",
        json!({"id": "claude-haiku-4-5-20251001", "context_length": 7, "thinking": {"min": 1}}),
    );
    let row = fb.fill("claude-haiku-4-5-20251001", &info);
    assert_eq!(row["context_length"], json!(200000));
    assert_eq!(
        row["thinking"],
        json!({"min": 1}),
        "external data never replaces a thinking key"
    );
    // Overrides beat everything, in rule order; null clears; levels may be set to [].
    let fb = fallback_for(
        "metadata:\n  models:\n    - match: \"team/**\"\n      overrides: {context_window: 9, output_modalities: [image], supported_reasoning_levels: []}\n    - match: \"team/claude-*\"\n      overrides: {context_window: 10, max_output_tokens: null}\n",
    );
    let info = model(
        "claude",
        json!({"id": "x", "context_length": 7, "max_completion_tokens": 8, "thinking": {"min": 1, "levels": ["low"]}}),
    );
    let row = fb.fill("team/claude-haiku-4-5-20251001", &info);
    assert_eq!(row["context_length"], json!(10));
    assert!(!row.contains_key("max_completion_tokens"));
    assert_eq!(row["supportedOutputModalities"], json!(["image"]));
    assert_eq!(row["thinking"], json!({"min": 1, "levels": []}));
    // The default chain still fills what the overrides leave alone.
    assert_eq!(row["supportedInputModalities"], json!(["text", "image", "pdf"]));
    // A rule that does not match changes nothing.
    let other = fb.fill(
        "solo/claude-x",
        &model("claude", json!({"id": "claude-x", "context_length": 7})),
    );
    assert_eq!(other["context_length"], json!(7));
}

#[test]
fn plans_are_cached_per_config_snapshot() {
    let cfg = Config::parse("").unwrap();
    let a = fallback(&cfg);
    let b = fallback(&cfg);
    assert!(Arc::ptr_eq(&a, &b));
    let info = model("claude", json!({"id": "claude-haiku-4-5-20251001"}));
    let first = a.fill("claude-haiku-4-5-20251001", &info);
    assert_eq!(a.plans.lock().unwrap().len(), 1);
    assert_eq!(b.fill("claude-haiku-4-5-20251001", &info), first);
    assert_eq!(a.plans.lock().unwrap().len(), 1);
}

#[test]
fn a_large_listing_compiles_each_id_once_in_order() {
    let fb = fallback_for("metadata: {chain: [], models: [{match: '*', overrides: {context_window: 7}}]}\n");
    let row = model("openai", json!({"id": "m"}));
    let ids: Vec<String> = (0..200_000).map(|i| format!("m{}", i % 100_000)).collect();
    let rows: Vec<(&str, &ModelInfo)> = ids.iter().map(|id| (id.as_str(), &row)).collect();
    let filled = fb.fill_many(&rows);
    assert_eq!(filled.len(), 200_000);
    assert!(filled.iter().all(|r| r["context_length"] == json!(7)));
    assert_eq!(fb.plans.lock().unwrap().len(), 100_000);
}

#[test]
fn ids_a_refresh_replaced_leave_the_plan_cache_at_its_limit() {
    let fb = fallback_for("");
    let row = model("openai", json!({"id": "m"}));
    let long = |tag: &str| tag.repeat(MAX_CACHED_ID_BYTES / 2);
    let (old, kept, new) = (long("o"), "kept".to_owned(), long("n"));
    fb.fill_many(&[(&old, &row), (&kept, &row)]);
    fb.fill_many(&[(&new, &row), (&kept, &row)]);
    let plans = fb.plans.lock().unwrap();
    assert_eq!(plans.len(), 2);
    assert!(plans.contains_key(&new) && plans.contains_key(&kept));
}
