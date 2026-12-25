//! Devin model catalog (internal/registry/devin_models.go, devin_models_updater.go's
//! store, and `staticDevinModels` in model_definitions.go).
//!
//! Three layers, as in Go:
//! - the active catalog: `devin_models.json` (embedded verbatim from CLIProxyAPI
//!   6fecc6e, replaceable at runtime by the remote updater through [`Store::load`]),
//!   validated, namespaced under `devin/` and aggregated so effort variants
//!   (`swe-2-high`, `glm-5-2-max-1m`) collapse into one base model with thinking levels;
//! - [`static_models`]: the hard-coded fallback list, which Go's `LookupStaticModelInfo`
//!   searches between xAI and Meta;
//! - the built-in `devin/swe-1-6-slow`, upserted into every catalog.
//!
//! Models are rendered as Go's `json.Marshal(ModelInfo)` would publish them, so
//! [`ModelInfo::raw`] keeps Go's field order and omitempty rules.

use std::sync::{LazyLock, RwLock};

use serde_json::{Map, Value};

use super::ModelInfo;
use crate::gostr::GoStr;

mod aggregate;
pub use aggregate::split_model_id;
use aggregate::*;
mod store;
use store::*;
pub use store::{Store, global, lookup, models, validate};

/// The devin_models.json built into the binary.
pub static EMBEDDED: &[u8] = include_bytes!("devin_models.json");
const BUILTIN_SWE16_SLOW_ID: &str = "devin/swe-1-6-slow";

/// One Go `registry.ModelInfo` as the Devin catalog decodes and publishes it.
#[derive(Debug, Clone, Default, PartialEq)]
struct Model {
    id: String,
    object: String,
    created: i64,
    owned_by: String,
    kind: String,
    display_name: String,
    name: String,
    version: String,
    description: String,
    input_token_limit: i64,
    output_token_limit: i64,
    supported_generation_methods: Vec<String>,
    context_length: i64,
    max_completion_tokens: i64,
    supported_parameters: Vec<String>,
    supported_input_modalities: Vec<String>,
    supported_output_modalities: Vec<String>,
    supports_web_search: bool,
    thinking: Option<Thinking>,
    /// `config.override_header`, or `Some(empty)` for a present `config` object.
    config: Option<Vec<(String, String)>>,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Thinking {
    min: i64,
    max: i64,
    zero_allowed: bool,
    dynamic_allowed: bool,
    levels: Vec<String>,
}

/// Go `encoding/json` field matching: an exact key wins, otherwise a case-insensitive
/// one; with duplicates the last matching key in the object wins.
// ponytail: ASCII case folding; Go also folds the Kelvin sign and long s.
fn field<'a>(obj: &'a Map<String, Value>, name: &str) -> Option<&'a Value> {
    let mut found = None;
    for (key, value) in obj {
        if key.eq_ignore_ascii_case(name) {
            found = Some(value);
        }
    }
    found
}

/// A decode failure (Go's `UnmarshalTypeError`): the whole payload is rejected.
#[derive(Debug)]
struct TypeError;

fn de_string(v: Option<&Value>, out: &mut String) -> Result<(), TypeError> {
    match v {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(s)) => {
            *out = s.clone();
            Ok(())
        }
        Some(_) => Err(TypeError),
    }
}

fn de_int(v: Option<&Value>, out: &mut i64) -> Result<(), TypeError> {
    match v {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Number(n)) => {
            // Go decodes integers only from integer literals that fit.
            let literal = n.to_string();
            *out = literal.parse::<i64>().map_err(|_| TypeError)?;
            Ok(())
        }
        Some(_) => Err(TypeError),
    }
}

fn de_bool(v: Option<&Value>, out: &mut bool) -> Result<(), TypeError> {
    match v {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Bool(b)) => {
            *out = *b;
            Ok(())
        }
        Some(_) => Err(TypeError),
    }
}

fn de_strings(v: Option<&Value>, out: &mut Vec<String>) -> Result<(), TypeError> {
    match v {
        None => Ok(()),
        Some(Value::Null) => {
            out.clear();
            Ok(())
        }
        Some(Value::Array(items)) => {
            let mut list = Vec::with_capacity(items.len());
            for item in items {
                let mut s = String::new();
                de_string(Some(item), &mut s)?;
                list.push(s);
            }
            *out = list;
            Ok(())
        }
        Some(_) => Err(TypeError),
    }
}

impl Model {
    /// `json.Unmarshal` into `*ModelInfo`: `None` for `null`.
    fn decode(value: &Value) -> Result<Option<Self>, TypeError> {
        let obj = match value {
            Value::Null => return Ok(None),
            Value::Object(obj) => obj,
            _ => return Err(TypeError),
        };
        let mut m = Model::default();
        de_string(field(obj, "id"), &mut m.id)?;
        de_string(field(obj, "object"), &mut m.object)?;
        de_int(field(obj, "created"), &mut m.created)?;
        de_string(field(obj, "owned_by"), &mut m.owned_by)?;
        de_string(field(obj, "type"), &mut m.kind)?;
        de_string(field(obj, "display_name"), &mut m.display_name)?;
        de_string(field(obj, "name"), &mut m.name)?;
        de_string(field(obj, "version"), &mut m.version)?;
        de_string(field(obj, "description"), &mut m.description)?;
        de_int(field(obj, "inputTokenLimit"), &mut m.input_token_limit)?;
        de_int(field(obj, "outputTokenLimit"), &mut m.output_token_limit)?;
        de_strings(
            field(obj, "supportedGenerationMethods"),
            &mut m.supported_generation_methods,
        )?;
        de_int(field(obj, "context_length"), &mut m.context_length)?;
        de_int(field(obj, "max_completion_tokens"), &mut m.max_completion_tokens)?;
        de_strings(field(obj, "supported_parameters"), &mut m.supported_parameters)?;
        de_strings(
            field(obj, "supportedInputModalities"),
            &mut m.supported_input_modalities,
        )?;
        de_strings(
            field(obj, "supportedOutputModalities"),
            &mut m.supported_output_modalities,
        )?;
        de_bool(field(obj, "supports_web_search"), &mut m.supports_web_search)?;
        // Go's UnmarshalJSON also reads these two internal fields.
        let mut support_update = false;
        de_bool(field(obj, "support_configuration_update"), &mut support_update)?;
        // ponytail: native_capabilities is type-checked as an object only; the Devin
        // catalog never carries it and nothing reads it for Devin.
        match field(obj, "native_capabilities") {
            None | Some(Value::Null) | Some(Value::Object(_)) => {}
            Some(_) => return Err(TypeError),
        }
        match field(obj, "thinking") {
            None | Some(Value::Null) => {}
            Some(Value::Object(t)) => {
                let mut thinking = Thinking::default();
                de_int(field(t, "min"), &mut thinking.min)?;
                de_int(field(t, "max"), &mut thinking.max)?;
                de_bool(field(t, "zero_allowed"), &mut thinking.zero_allowed)?;
                de_bool(field(t, "dynamic_allowed"), &mut thinking.dynamic_allowed)?;
                de_strings(field(t, "levels"), &mut thinking.levels)?;
                m.thinking = Some(thinking);
            }
            Some(_) => return Err(TypeError),
        }
        match field(obj, "config") {
            None | Some(Value::Null) => {}
            Some(Value::Object(c)) => {
                let mut headers = Vec::new();
                match field(c, "override_header") {
                    None | Some(Value::Null) => {}
                    Some(Value::Object(h)) => {
                        for (k, v) in h {
                            let mut s = String::new();
                            de_string(Some(v), &mut s)?;
                            headers.retain(|(n, _): &(String, String)| n != k);
                            headers.push((k.clone(), s));
                        }
                    }
                    Some(_) => return Err(TypeError),
                }
                headers.sort();
                m.config = Some(headers);
            }
            Some(_) => return Err(TypeError),
        }
        Ok(Some(m))
    }

    /// `json.Marshal(ModelInfo)`: Go's field order and omitempty rules.
    fn marshal(&self) -> Map<String, Value> {
        let mut out = Map::new();
        out.insert("id".into(), self.id.clone().into());
        out.insert("object".into(), self.object.clone().into());
        out.insert("created".into(), self.created.into());
        out.insert("owned_by".into(), self.owned_by.clone().into());
        out.insert("type".into(), self.kind.clone().into());
        let strings = |out: &mut Map<String, Value>, key: &str, v: &[String]| {
            if !v.is_empty() {
                out.insert(key.into(), v.to_vec().into());
            }
        };
        for (key, value) in [
            ("display_name", &self.display_name),
            ("name", &self.name),
            ("version", &self.version),
            ("description", &self.description),
        ] {
            if !value.is_empty() {
                out.insert(key.into(), value.clone().into());
            }
        }
        for (key, value) in [
            ("inputTokenLimit", self.input_token_limit),
            ("outputTokenLimit", self.output_token_limit),
        ] {
            if value != 0 {
                out.insert(key.into(), value.into());
            }
        }
        strings(
            &mut out,
            "supportedGenerationMethods",
            &self.supported_generation_methods,
        );
        for (key, value) in [
            ("context_length", self.context_length),
            ("max_completion_tokens", self.max_completion_tokens),
        ] {
            if value != 0 {
                out.insert(key.into(), value.into());
            }
        }
        strings(&mut out, "supported_parameters", &self.supported_parameters);
        strings(&mut out, "supportedInputModalities", &self.supported_input_modalities);
        strings(&mut out, "supportedOutputModalities", &self.supported_output_modalities);
        if self.supports_web_search {
            out.insert("supports_web_search".into(), true.into());
        }
        if let Some(t) = &self.thinking {
            let mut thinking = Map::new();
            if t.min != 0 {
                thinking.insert("min".into(), t.min.into());
            }
            if t.max != 0 {
                thinking.insert("max".into(), t.max.into());
            }
            if t.zero_allowed {
                thinking.insert("zero_allowed".into(), true.into());
            }
            if t.dynamic_allowed {
                thinking.insert("dynamic_allowed".into(), true.into());
            }
            strings(&mut thinking, "levels", &t.levels);
            out.insert("thinking".into(), Value::Object(thinking));
        }
        if let Some(headers) = &self.config {
            let mut config = Map::new();
            if !headers.is_empty() {
                let h: Map<String, Value> = headers.iter().map(|(k, v)| (k.clone(), v.clone().into())).collect();
                config.insert("override_header".into(), Value::Object(h));
            }
            out.insert("config".into(), Value::Object(config));
        }
        out
    }

    fn info(&self) -> ModelInfo {
        ModelInfo::from_raw(self.marshal()).expect("catalog model renders a valid ModelInfo")
    }
}

fn builtin_swe16_slow() -> Model {
    Model {
        id: BUILTIN_SWE16_SLOW_ID.into(),
        object: "model".into(),
        kind: "devin".into(),
        owned_by: "cognition".into(),
        display_name: "SWE-1.6 Slow".into(),
        context_length: 200_000,
        max_completion_tokens: 64_000,
        input_token_limit: 200_000,
        output_token_limit: 64_000,
        supported_input_modalities: vec!["text".into(), "image".into()],
        supported_output_modalities: vec!["text".into()],
        supported_generation_methods: vec!["generateContent".into(), "countTokens".into()],
        ..Model::default()
    }
}

/// `WithDevinBuiltins` (`upsertModelInfos`): built-ins replace models with the same ID
/// (case-insensitive) and are appended at the end.
fn with_builtins(models: Vec<Model>) -> Vec<Model> {
    let builtin = builtin_swe16_slow();
    let key = builtin.id.go_lower();
    let mut out: Vec<Model> = models
        .into_iter()
        .filter(|m| {
            let id = m.id.trim();
            !id.is_empty() && id.go_lower() != key
        })
        .collect();
    out.push(builtin);
    out
}

fn static_model(id: &str, owned_by: &str, display: &str, context: i64, max: i64, levels: &[&str]) -> Model {
    Model {
        id: id.into(),
        kind: "devin".into(),
        owned_by: owned_by.into(),
        display_name: display.into(),
        context_length: context,
        max_completion_tokens: max,
        thinking: Some(Thinking {
            levels: levels.iter().map(|l| (*l).to_owned()).collect(),
            ..Thinking::default()
        }),
        ..Model::default()
    }
}

/// `staticDevinModels`.
fn static_list() -> Vec<Model> {
    vec![
        builtin_swe16_slow(),
        static_model(
            "devin/swe-2",
            "cognition",
            "SWE-2",
            262_000,
            128_000,
            &["medium", "high", "max"],
        ),
        static_model(
            "devin/claude-fable-5-1",
            "anthropic",
            "Claude Fable 5.1",
            1_000_000,
            64_000,
            &["low", "medium", "high", "xhigh", "max"],
        ),
        static_model(
            "devin/gpt-6-astra",
            "openai",
            "GPT-6 Astra",
            1_000_000,
            64_000,
            &["low", "medium", "high", "xhigh", "max"],
        ),
        static_model("devin/glm-5-2", "zhipu", "GLM-5.2", 200_000, 64_000, &["none", "high"]),
        static_model(
            "devin/glm-5-3",
            "zhipu",
            "GLM-5.3",
            1_048_576,
            128_000,
            &["low", "high", "max"],
        ),
        static_model(
            "devin/glm-5-3-flash",
            "zhipu",
            "GLM-5.3 Flash",
            1_000_000,
            128_000,
            &["low", "high", "max"],
        ),
        static_model(
            "devin/gpt-5-6-sol",
            "openai",
            "GPT-5.6 Sol",
            1_000_000,
            128_000,
            &["none", "low", "medium", "high", "xhigh", "max"],
        ),
        static_model(
            "devin/gemini-3-8-flash",
            "google",
            "Gemini 3.8 Flash",
            1_048_576,
            65_536,
            &["low", "medium", "high"],
        ),
        static_model(
            "devin/grok-4-6",
            "xai",
            "Grok 4.6",
            500_000,
            131_072,
            &["low", "medium", "high", "xhigh"],
        ),
        static_model(
            "devin/deepseek-v4-flash",
            "deepseek",
            "DeepSeek V4 Flash",
            1_048_576,
            64_000,
            &["high", "max"],
        ),
        static_model(
            "devin/deepseek-v4-1-flash",
            "deepseek",
            "DeepSeek V4.1 Flash",
            1_048_576,
            64_000,
            &["high", "max"],
        ),
    ]
}

/// `staticDevinModels`, which Go's `LookupStaticModelInfo` searches after the
/// models.json `devin` section.
pub fn static_models() -> &'static [ModelInfo] {
    static STATIC: LazyLock<Vec<ModelInfo>> = LazyLock::new(|| static_list().iter().map(Model::info).collect());
    &STATIC
}

#[cfg(test)]
mod tests {
    use super::*;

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
