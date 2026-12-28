use serde_yaml_ng::Value;

use crate::{Config, go_string, routing::parse_providers};

use super::sequence;

pub struct ModelRouter<'a>(&'a Value);

pub struct RouterModel {
    pub model: String,
    pub benchmark: String,
    pub prices: Option<(f64, f64)>,
}

fn text(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        go_string(value).trim().to_owned()
    }
}

impl ModelRouter<'_> {
    pub fn name(&self) -> String {
        text(&self.0["name"])
    }

    /// Warnings about configured selectors quote the written string name only.
    pub fn name_for_diagnostics(&self) -> &str {
        self.0["name"].as_str().unwrap_or_default().trim()
    }

    pub fn judge(&self) -> &str {
        self.0["judge"].as_str().unwrap_or_default().trim()
    }

    pub fn tier(&self) -> String {
        text(&self.0["tier"])
    }

    pub fn models(&self) -> impl Iterator<Item = RouterModel> + '_ {
        sequence(self.0.get("models")).iter().map(|value| {
            if value.is_mapping() {
                RouterModel {
                    model: text(&value["model"]),
                    benchmark: text(&value["aa"]),
                    prices: value["price"]["input"].as_f64().zip(value["price"]["output"].as_f64()),
                }
            } else {
                RouterModel {
                    model: text(value),
                    benchmark: String::new(),
                    prices: None,
                }
            }
        })
    }

    pub fn fallback_models(&self) -> usize {
        self.0["fallback-models"].as_u64().unwrap_or(0) as usize
    }

    pub fn provider_selectors(&self) -> (Vec<String>, Vec<Vec<String>>, Vec<String>) {
        parse_providers(&self.0["providers"])
    }
}

impl Config {
    pub fn model_routers(&self) -> impl Iterator<Item = ModelRouter<'_>> {
        sequence(self.document.get("model-routers")).iter().map(ModelRouter)
    }

    pub fn routing_provider_selectors(&self) -> (Vec<String>, Vec<Vec<String>>, Vec<String>) {
        parse_providers(&self.document["routing"]["providers"])
    }
}
