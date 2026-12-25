//! Model listings.
use crate::management::api::Management;
use crate::management::api::v0::credentials::types::{CredentialModel, ModelDefinition};
use ck_provider::credential::Credential;
use serde_json::{Map, Value};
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
    let rt = &state.rt;
    let mut models: Vec<_> = rt
        .registry()
        .available_by_provider(channel, |client, model| rt.suspension(client, model))
        .iter()
        .map(|spec| spec.to_info().raw)
        .collect();
    models.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    models.iter().filter_map(definition).collect()
}

/// Go `GetModelsForClient`: the models the credential registers (the dynamic
/// registry's `models_for`), in registration order.
pub(in crate::management::api) fn models_for(state: &Management, c: &Credential) -> Vec<CredentialModel> {
    let cfg = state.rt.config();
    let aliases = ck_provider::registry::dynamic::global_aliases(&cfg);
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let mut seen = std::collections::HashSet::new();
    ck_provider::registry::dynamic::models_for(&cfg, &aliases, c, now)
        .into_iter()
        .filter(|m| !m.id.is_empty() && seen.insert(m.id.clone()))
        .map(|m| CredentialModel {
            id: m.id,
            display_name: m.display_name,
            kind: m.kind,
            owned_by: m.owned_by,
        })
        .collect()
}
