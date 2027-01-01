//! Client presentation over a borrowed set of registered models.

use crate::metadata::{Fallback, ListingEdit, fallback};
use ck_config::Config;
use ck_provider::registry::ModelInfo;
use ck_provider::registry::dynamic::Spec;
use serde_json::{Map, Value, json};

/// The registry fields a list entry shows. The rest of a row is internal.
const LISTED: [&str; 6] = [
    "context_length",
    "inputTokenLimit",
    "max_completion_tokens",
    "outputTokenLimit",
    "supportedInputModalities",
    "supportedOutputModalities",
];

pub(crate) fn metadata_edits<'a>(
    fallback: &Fallback,
    info: impl Iterator<Item = &'a ModelInfo>,
) -> Vec<Vec<ListingEdit>> {
    let rows: Vec<_> = info.map(|row| (row.id.as_str(), row)).collect();
    fallback.listing_edits(&rows)
}

/// What an entry of another format shows of a model: the configured `metadata` decision where
/// there is one, else the registry's. The token limits are 0 where neither says.
pub struct Listed {
    pub context: i64,
    pub output: i64,
    pub thinking: Option<Value>,
}

pub fn listed(cfg: &Config, models: &[&Spec]) -> Vec<Listed> {
    let rows: Vec<_> = models.iter().map(|model| model.listing_info()).collect();
    metadata_edits(&fallback(cfg), rows.iter())
        .iter()
        .zip(models)
        .map(|(edits, model)| {
            // A Gemini row's edits carry Gemini's key names.
            let limit = |keys: [&str; 2], registry: i64| match edits.iter().find(|e| keys.contains(&e.key)) {
                Some(edit) => edit.value.as_ref().and_then(Value::as_f64).unwrap_or_default() as i64,
                None => registry,
            };
            Listed {
                context: limit(["context_length", "inputTokenLimit"], model.context_length),
                output: limit(
                    ["max_completion_tokens", "outputTokenLimit"],
                    model.max_completion_tokens,
                ),
                thinking: match edits.iter().find(|edit| edit.key == "thinking") {
                    Some(edit) => edit.value.as_ref().map(|names| json!({ "levels": names })),
                    None => registry_levels(model),
                },
            }
        })
        .collect()
}

/// The reasoning levels a request may name. A model steered by a token budget has none.
fn registry_levels(model: &Spec) -> Option<Value> {
    let names = &model.thinking.as_ref()?.levels;
    (!names.is_empty()).then(|| json!({ "levels": names }))
}

/// The OpenAI list: each model's identity and registry facts, then what the configured
/// metadata chain and overrides set or clear.
pub fn openai_list<'a>(models: impl Iterator<Item = &'a Spec>, cfg: Option<&Config>) -> Value {
    let models: Vec<_> = models.map(|model| (model, model.listing_info())).collect();
    let edits = cfg
        .map(fallback)
        .filter(|fallback| !fallback.disabled())
        .map(|fallback| metadata_edits(&fallback, models.iter().map(|(_, row)| row)));
    let data: Vec<Value> = models
        .into_iter()
        .enumerate()
        .map(|(i, (m, row))| {
            let mut entry = Map::new();
            entry.insert("id".into(), m.id.clone().into());
            entry.insert("object".into(), "model".into());
            entry.insert("owned_by".into(), m.owned_by.clone().into());
            if m.created > 0 {
                entry.insert("created".into(), m.created.into());
            }
            for key in LISTED {
                // Zero and empty say the model has none, which the list leaves out.
                if let Some(value) = row.raw.get(key).filter(|value| {
                    value.as_i64().is_some_and(|n| n > 0) || value.as_array().is_some_and(|list| !list.is_empty())
                }) {
                    entry.insert(key.into(), value.clone());
                }
            }
            if let Some(thinking) = registry_levels(m) {
                entry.insert("thinking".into(), thinking);
            }
            for edit in edits.iter().flat_map(|edits| &edits[i]) {
                apply(&mut entry, edit);
            }
            Value::Object(entry)
        })
        .collect();
    json!({ "object": "list", "data": data })
}

/// Sets or clears one field, under every name the entry carries it by.
fn apply(entry: &mut Map<String, Value>, edit: &ListingEdit) {
    let Some(value) = &edit.value else {
        for key in edit.known {
            entry.shift_remove(*key);
        }
        return;
    };
    let value = if edit.key == "thinking" {
        json!({ "levels": value })
    } else {
        value.clone()
    };
    for key in edit.known {
        if let Some(present) = entry.get_mut(*key) {
            *present = value.clone();
        }
    }
    entry.insert(edit.key.into(), value);
}
