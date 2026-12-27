//! Devin models, grouped by base ID so effort variants share a catalog entry.

use std::sync::{LazyLock, RwLock};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{ModelInfo, ThinkingSupport, go_model_json, model_json::decode_model_json};
use crate::gostr::GoStr;

mod aggregate;
pub use aggregate::split_model_id;
use aggregate::*;
mod store;
pub use store::{Store, global, lookup, models, static_models, validate};

pub static EMBEDDED: &[u8] = include_bytes!("devin_models.json");

/// Only fields used in aggregation need to be typed here. The remaining catalog
/// fields, including `config.override_header`, pass through unchanged.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
struct Model {
    id: String,
    object: String,
    owned_by: String,
    #[serde(rename = "type")]
    kind: String,
    display_name: String,
    #[serde(rename = "inputTokenLimit")]
    input_token_limit: i64,
    #[serde(rename = "outputTokenLimit")]
    output_token_limit: i64,
    #[serde(rename = "supportedGenerationMethods")]
    supported_generation_methods: Vec<String>,
    context_length: i64,
    max_completion_tokens: i64,
    #[serde(rename = "supportedInputModalities")]
    supported_input_modalities: Vec<String>,
    #[serde(rename = "supportedOutputModalities")]
    supported_output_modalities: Vec<String>,
    thinking: Option<ThinkingSupport>,
    #[serde(flatten)]
    other: Map<String, Value>,
}

struct TypeError;

impl Model {
    fn decode(value: &Value) -> Result<Option<Self>, TypeError> {
        match value {
            Value::Null => Ok(None),
            Value::Object(obj) => {
                let normalized = decode_model_json(obj, false).map_err(|_| TypeError)?;
                serde_json::from_value(normalized).map(Some).map_err(|_| TypeError)
            }
            _ => Err(TypeError),
        }
    }

    fn info(self) -> ModelInfo {
        let Value::Object(raw) = serde_json::to_value(self).expect("model serializes as JSON") else {
            unreachable!("model serializes as an object")
        };
        render(&raw)
    }
}

fn render(raw: &Map<String, Value>) -> ModelInfo {
    let Ok(Value::Object(raw)) = go_model_json(raw) else {
        unreachable!("catalog model has valid fields")
    };
    ModelInfo::from_raw(raw).expect("catalog model renders a valid ModelInfo")
}

fn with_builtins(mut models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    const ID: &str = "devin/swe-1-6-slow";
    models.retain(|m| m.id != ID);
    let raw = serde_json::json!({
        "id": ID,
        "object": "model",
        "type": "devin",
        "owned_by": "cognition",
        "display_name": "SWE-1.6 Slow",
        "context_length": 200_000,
        "max_completion_tokens": 64_000,
        "inputTokenLimit": 200_000,
        "outputTokenLimit": 64_000,
        "supportedInputModalities": ["text", "image"],
        "supportedOutputModalities": ["text"],
        "supportedGenerationMethods": ["generateContent", "countTokens"],
    });
    models.push(render(raw.as_object().expect("built-in is an object")));
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_lookup_uses_the_embedded_devin_catalog() {
        let catalog = super::super::pinned();
        for id in ["swe-2", "glm-5-3", "gemini-3-8-flash"] {
            let model = catalog.lookup(&format!("devin/{id}")).unwrap();
            assert_eq!(model.raw["max_completion_tokens"], 64_000, "{id}");
        }
        assert_eq!(
            catalog.lookup("devin/glm-5-2").unwrap().raw["thinking"]["levels"],
            serde_json::json!(["none", "max"])
        );
        assert_eq!(
            static_models().iter().filter(|m| m.id == "devin/swe-1-6-slow").count(),
            1
        );
    }

    #[test]
    fn devin_aggregation_preserves_thinking_metadata_and_headers() {
        let raw = br#"[{"id":"m-high","config":{"Override_Header":{"X-Test":"fake"}}},
            {"id":"m","thinking":{"min":12,"dynamic_allowed":true,"disable_type":"between_tools","levels":["low"]}}]"#;
        let models = validate(raw).unwrap();
        let model = &models[0];
        assert_eq!(model.id, "devin/m");
        let thinking = model.thinking.as_ref().unwrap();
        assert_eq!(thinking.disable_type, "between_tools");
        assert!(thinking.dynamic_allowed);
        assert_eq!(thinking.min, 12);
        assert_eq!(thinking.levels, ["low", "high"]);
        assert_eq!(model.raw["config"]["override_header"]["X-Test"], "fake");

        let models = validate(br#"[{"id":"first","ID":"last"}]"#).unwrap();
        assert_eq!(models[0].id, "devin/last");
        for raw in [r#"[{"id":123,"ID":"m"}]"#, r#"[{"id":"m","created":-0.0}]"#] {
            assert!(validate(raw.as_bytes()).is_err(), "{raw}");
        }
    }

    #[test]
    fn display_names_lose_effort_words_repeatedly() {
        assert_eq!(clean_display_name(" GLM 5 High Fast "), "GLM 5");
        assert_eq!(clean_display_name("M Medium Thinking Fast"), "M");
        assert_eq!(clean_display_name("Fast"), "Fast", "needs the leading space");
        assert_eq!(clean_display_name("X Thinking Low"), "X");
    }

    #[test]
    fn split_follows_go_suffix_precedence() {
        assert_eq!(split_model_id("n_low"), ("n".into(), "low".into()));
        assert_eq!(split_model_id("q-thinking-1m"), ("q-1m".into(), String::new()));
        assert_eq!(split_model_id("glm-5-2-max-1m"), ("glm-5-2-1m".into(), "max".into()));
        assert_eq!(split_model_id("a-low-priority"), ("a".into(), "low".into()));
        assert_eq!(split_model_id("swe-1-6-fast"), ("swe-1-6".into(), String::new()));
        assert_eq!(split_model_id("plain"), ("plain".into(), String::new()));
    }
}
