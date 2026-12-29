//! Model listings.
use crate::management::api::Management;
use crate::management::api::v0::credentials::types::ModelDefinition;
use ck_provider::credential::Credential;
use ck_provider::registry::dynamic::{self, Spec};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::time::SystemTime;

/// A model as Go's `registry.ModelInfo` decodes and encodes it
/// ([`ck_provider::registry::go_model_json`]). Catalog refreshes refuse a catalog Go's
/// decode refuses, and registered models are typed, so nothing is dropped here.
fn definition(raw: &Map<String, Value>) -> Option<ModelDefinition> {
    let model = ck_provider::registry::go_model_json(raw).ok()?;
    serde_json::from_value(model).ok()
}

/// Go `GetStaticModelDefinitions`: the built-in catalog for `channel`, else the models
/// its credentials registered, sorted by ID.
pub(in crate::management::api) fn definitions(state: &Management, channel: &str) -> Vec<ModelDefinition> {
    match ck_provider::registry::dynamic::static_definitions(channel) {
        Some(models) if !models.is_empty() => models.iter().filter_map(|m| definition(&m.raw)).collect(),
        _ => dynamic_definitions(state, channel),
    }
}

/// The models `channel`'s credentials registered, each as `registry.ModelInfo` encodes.
fn dynamic_definitions(state: &Management, channel: &str) -> Vec<ModelDefinition> {
    let mut models: Vec<_> = state
        .rt
        .available_by_provider(channel)
        .iter()
        .map(|spec| spec.to_info().raw)
        .collect();
    models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    models.iter().filter_map(definition).collect()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Only registered models qualify for a test or a cooldown reset.
pub(in crate::management::api) fn models_for(state: &Management, cfg: &ck_config::Config, c: &Credential) -> Vec<Spec> {
    let aliases = dynamic::global_aliases(cfg);
    let catalogs = state.rt.executors.devices.copilot.catalogs();
    let mut seen = HashSet::new();
    dynamic::account_models(cfg, &aliases, c, now(), &catalogs)
        .into_iter()
        .filter(|m| !m.id.is_empty() && seen.insert(m.id.clone()))
        .collect()
}

pub(in crate::management::api) fn model_listing(
    state: &Management,
    cfg: &ck_config::Config,
    c: &Credential,
) -> Vec<(Spec, bool)> {
    let aliases = dynamic::global_aliases(cfg);
    let catalogs = state.rt.executors.devices.copilot.catalogs();
    let mut seen = HashSet::new();
    dynamic::account_model_listing(cfg, &aliases, c, now(), &catalogs)
        .filter(|(m, _)| !m.id.is_empty() && seen.insert(m.id.clone()))
        .collect()
}
