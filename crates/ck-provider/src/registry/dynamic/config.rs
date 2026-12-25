//! Models declared in the configuration.

use super::*;

/// One configured model entry (`models[]` of an API-key or OpenAI-compatible entry).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, rename_all = "kebab-case")]
pub struct ConfigModel {
    pub name: String,
    pub alias: String,
    pub display_name: String,
    pub max_context_length: i64,
    pub force_mapping: bool,
    pub is_compat: bool,
    pub support_configuration_update: bool,
    pub image: bool,
    #[serde(deserialize_with = "config_thinking")]
    pub thinking: Option<ThinkingSupport>,
    pub input_modalities: Vec<String>,
    pub output_modalities: Vec<String>,
    #[serde(skip)]
    pub(super) listing_presence: u8,
}

impl ConfigModel {
    pub(super) fn public_id(&self) -> &str {
        let alias = self.alias.trim();
        if alias.is_empty() { self.name.trim() } else { alias }
    }
}

/// `models[].thinking` as config YAML spells it (`zero-allowed`, `dynamic-allowed`,
/// `disable-type`).
fn config_thinking<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<ThinkingSupport>, D::Error> {
    #[derive(Default, Deserialize)]
    #[serde(default, rename_all = "kebab-case")]
    struct Thinking {
        min: i64,
        max: i64,
        zero_allowed: bool,
        dynamic_allowed: bool,
        disable_type: String,
        levels: Vec<String>,
    }
    Ok(Option::<Thinking>::deserialize(de)?.map(|t| ThinkingSupport {
        min: t.min,
        max: t.max,
        zero_allowed: t.zero_allowed,
        dynamic_allowed: t.dynamic_allowed,
        disable_type: t.disable_type,
        levels: t.levels,
    }))
}

/// Configured models carried on a config-backed credential: full entries under
/// metadata `models` when synthesis provides them, otherwise `model_aliases` pairs.
pub fn config_models(c: &Credential) -> Vec<ConfigModel> {
    if !matches!(c.source, Source::Config { .. }) {
        return Vec::new();
    }
    let raw = c.metadata.get("models").or_else(|| c.metadata.get("model_aliases"));
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|v| {
            let mut v = v.clone();
            // Accept snake_case spellings from JSON metadata too.
            if let Value::Object(m) = &mut v {
                for key in [
                    "display_name",
                    "max_context_length",
                    "force_mapping",
                    "is_compat",
                    "support_configuration_update",
                    "input_modalities",
                    "output_modalities",
                ] {
                    if let Some(x) = m.remove(key) {
                        m.entry(key.replace('_', "-")).or_insert(x);
                    }
                }
            }
            let presence = listing_presence(
                v.as_object()?,
                &[
                    ("context_length", "max-context-length"),
                    ("supportedInputModalities", "input-modalities"),
                    ("supportedOutputModalities", "output-modalities"),
                ],
            );
            let mut model: ConfigModel = serde_json::from_value(v).ok()?;
            model.listing_presence = presence;
            Some(model)
        })
        .collect()
}

/// Go `buildConfigModels`; `metadata_channel` is the static channel whose native
/// capabilities a configured upstream name inherits.
pub(super) fn build_config_models(
    models: &[ConfigModel],
    owned_by: &str,
    kind: &str,
    metadata_channel: &str,
    now: i64,
) -> Vec<Spec> {
    let mut seen = std::collections::HashSet::new();
    let statics = static_channel(metadata_channel);
    models
        .iter()
        .filter_map(|m| {
            let name = m.name.trim();
            let alias = m.public_id();
            if alias.is_empty() || !seen.insert(alias.go_lower()) {
                return None;
            }
            let display = [m.display_name.trim(), name, alias]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or(alias);
            let base = canonical_model(name);
            let thinking = m
                .thinking
                .clone()
                .map(normalize_thinking)
                .or_else(|| pinned().lookup(base).and_then(|i| i.thinking.clone()));
            Some(Spec {
                id: alias.to_owned(),
                metadata_model_id: if name.is_empty() {
                    alias.to_owned()
                } else {
                    name.to_owned()
                },
                object: "model".into(),
                created: now,
                owned_by: owned_by.into(),
                kind: kind.into(),
                display_name: display.to_owned(),
                context_length: m.max_context_length.max(0),
                max_context_length: m.max_context_length.max(0),
                thinking,
                is_compat: m.is_compat,
                support_configuration_update: m.support_configuration_update,
                user_defined: true,
                explicit_thinking: m.thinking.is_some(),
                listing_presence: m.listing_presence,
                native_web_search: lookup_by_channel(&statics, metadata_channel, name)
                    .and_then(|s| s.native_web_search),
                ..Spec::default()
            })
        })
        .collect()
}

/// `NormalizeThinkingSupport`: lowercase unique levels; `none` and `auto` flags.
pub fn normalize_thinking(mut t: ThinkingSupport) -> ThinkingSupport {
    let mut seen = std::collections::HashSet::new();
    let levels = std::mem::take(&mut t.levels);
    for level in levels {
        let level = level.trim().go_lower();
        if level.is_empty() {
            continue;
        }
        match level.as_str() {
            "none" => t.zero_allowed = true,
            "auto" => t.dynamic_allowed = true,
            _ => {}
        }
        if seen.insert(level.clone()) {
            t.levels.push(level);
        }
    }
    t
}

pub(super) fn compat_models(models: &[ConfigModel], owned_by: &str, now: i64) -> Vec<Spec> {
    models
        .iter()
        .filter_map(|m| {
            let name = m.name.trim();
            let alias = if m.alias.trim().is_empty() {
                name
            } else {
                m.alias.trim()
            };
            if alias.is_empty() {
                return None;
            }
            let display = [m.display_name.trim(), m.alias.trim(), alias]
                .into_iter()
                .find(|s| !s.is_empty())
                .unwrap_or(alias);
            let thinking = match &m.thinking {
                Some(t) => Some(normalize_thinking(t.clone())),
                None if !m.image => Some(ThinkingSupport {
                    levels: vec!["low".into(), "medium".into(), "high".into()],
                    ..ThinkingSupport::default()
                }),
                None => None,
            };
            Some(Spec {
                id: alias.to_owned(),
                metadata_model_id: if name.is_empty() {
                    alias.to_owned()
                } else {
                    name.to_owned()
                },
                object: "model".into(),
                created: now,
                owned_by: owned_by.into(),
                kind: if m.image {
                    "openai-image".into()
                } else {
                    "openai-compatibility".into()
                },
                display_name: display.to_owned(),
                context_length: m.max_context_length.max(0),
                max_context_length: m.max_context_length.max(0),
                thinking,
                is_compat: m.is_compat,
                explicit_thinking: m.thinking.is_some(),
                listing_presence: m.listing_presence,
                explicit_input_modalities: !m.input_modalities.is_empty(),
                supported_input_modalities: normalize_modalities(&m.input_modalities),
                supported_output_modalities: normalize_modalities(&m.output_modalities),
                ..Spec::default()
            })
        })
        .collect()
}
