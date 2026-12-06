// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/models.rs (openai_list).
//! Client presentation over a borrowed set of registered models.

use crate::metadata::{ListingEdit, fallback};
use ck_config::Config;
use ck_provider::registry::dynamic::Spec;
use serde_json::{Map, Value, json};

pub(crate) fn metadata_edits(cfg: &Config, models: &[&Spec]) -> Vec<Vec<ListingEdit>> {
    let fallback = fallback(cfg);
    if fallback.disabled() {
        return (0..models.len()).map(|_| Vec::new()).collect();
    }
    let info: Vec<_> = models.iter().map(|model| model.listing_info()).collect();
    let rows: Vec<_> = models
        .iter()
        .zip(&info)
        .map(|(model, info)| (model.id.as_str(), info))
        .collect();
    fallback.listing_edits(&rows)
}

/// Go `OpenAIModels`, plus presentation-only additions for the configured metadata chain.
pub fn openai_list<'a>(models: impl Iterator<Item = &'a Spec>, cfg: Option<&Config>) -> Value {
    let models: Vec<_> = models.collect();
    let edits = cfg.map(|cfg| metadata_edits(cfg, &models));
    let data: Vec<Value> = models
        .into_iter()
        .enumerate()
        .map(|(i, m)| {
            let mut entry = Map::new();
            entry.insert("id".into(), m.id.clone().into());
            entry.insert("object".into(), "model".into());
            entry.insert("owned_by".into(), m.owned_by.clone().into());
            if m.created > 0 {
                entry.insert("created".into(), m.created.into());
            }
            if let Some(edits) = &edits {
                for edit in &edits[i] {
                    if let Some(value) = &edit.value {
                        let value = if edit.key == "thinking" {
                            json!({ "levels": value })
                        } else {
                            value.clone()
                        };
                        entry.insert(edit.key.into(), value);
                    }
                }
            }
            Value::Object(entry)
        })
        .collect();
    json!({ "object": "list", "data": data })
}
