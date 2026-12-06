// Source: prep-cook/cooker 546ca49d crates/ck-wire/src/codex_catalog.rs (:26-181, the store) and crates/ck-wire/src/codex_client.rs (:32-34, CLIENT_MODELS_JSON). Its test (`validation_matches_go`) runs in ck-model-catalog beside the builder tests, which share the Go fixture.
//! The Codex client catalog store (internal/registry/codex_client_models.go): the
//! embedded catalog, its validation and remote replacement. Request shaping reads the
//! current snapshot (Codex spawn-agent models); ck-model-catalog builds the
//! `GET /v1/models?client_version=` response from it.

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

/// The embedded Codex client model catalog (Go embeds `models/codex_client_models.json`);
/// this store serves it until a remote refresh replaces it.
pub static CLIENT_MODELS_JSON: &str = include_str!("codex_client_models.json");

// --------------------------------------------------------------------------- the store

struct Store {
    data: Arc<Vec<u8>>,
    revision: u64,
}

static STORE: RwLock<Option<Store>> = RwLock::new(None);

fn with_store<T>(f: impl FnOnce(&mut Option<Store>) -> T) -> T {
    let mut store = STORE.write().unwrap_or_else(std::sync::PoisonError::into_inner);
    if store.is_none() {
        // Go's init loads the embedded catalog at revision 1.
        *store = Some(Store {
            data: Arc::new(CLIENT_MODELS_JSON.as_bytes().to_vec()),
            revision: 1,
        });
    }
    f(&mut store)
}

/// `GetCodexClientModelsSnapshot`: the current catalog and its revision.
pub fn snapshot() -> (Arc<Vec<u8>>, u64) {
    {
        let store = STORE.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = store.as_ref() {
            return (store.data.clone(), store.revision);
        }
    }
    with_store(|store| {
        let store = store.as_ref().expect("initialised");
        (store.data.clone(), store.revision)
    })
}

/// `loadCodexClientModelsFromBytes`: validates and installs a catalog. `Ok(false)` when
/// it equals the current one (the revision changes only with the content).
pub fn load(data: &[u8]) -> Result<bool, String> {
    validate(data)?;
    with_store(|store| {
        let store = store.as_mut().expect("initialised");
        if store.data.as_slice() == data {
            return Ok(false);
        }
        store.data = Arc::new(data.to_vec());
        store.revision += 1;
        Ok(true)
    })
}

/// `ValidateCodexClientModelsJSON`: the fields a complete Codex client catalog needs.
// ponytail: decode failures carry serde_json's wording, not encoding/json's; the text
// is only logged.
pub fn validate(data: &[u8]) -> Result<(), String> {
    let root: serde_json::Value =
        serde_json::from_slice(data).map_err(|e| format!("decode Codex client model catalog: {e}"))?;
    let models = match root.get("models") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(models)) => models.clone(),
        Some(_) => return Err("decode Codex client model catalog: models is not an array".into()),
    };
    if models.is_empty() {
        return Err("Codex client model catalog has no models".into());
    }
    let mut seen = HashSet::new();
    for (index, model) in models.iter().enumerate() {
        let empty = serde_json::Map::new();
        let model = model.as_object().unwrap_or(&empty);
        let slug =
            required_string(model, "slug").map_err(|e| format!("Codex client model catalog models[{index}]: {e}"))?;
        if !seen.insert(slug.clone()) {
            return Err(format!("Codex client model catalog contains duplicate slug {slug:?}"));
        }
        validate_model(model).map_err(|e| format!("Codex client model catalog model {slug:?}: {e}"))?;
    }
    Ok(())
}

fn validate_model(model: &serde_json::Map<String, serde_json::Value>) -> Result<(), String> {
    for field in [
        "display_name",
        "description",
        "base_instructions",
        "minimal_client_version",
        "visibility",
        "default_reasoning_level",
    ] {
        required_string(model, field)?;
    }
    let context = required_integer(model, "context_window", true)?;
    let max_context = required_integer(model, "max_context_window", true)?;
    if context > max_context {
        return Err(format!(
            "context_window {context} exceeds max_context_window {max_context}"
        ));
    }
    required_integer(model, "priority", false)?;
    let levels = match model.get("supported_reasoning_levels") {
        Some(serde_json::Value::Array(levels)) if !levels.is_empty() => levels,
        _ => {
            return Err(format!(
                "field {:?} must be a non-empty array",
                "supported_reasoning_levels"
            ));
        }
    };
    let mut seen = HashSet::new();
    for (index, level) in levels.iter().enumerate() {
        let Some(level) = level.as_object() else {
            return Err(format!(
                "field {:?} entry {index} must be an object",
                "supported_reasoning_levels"
            ));
        };
        let effort = required_string(level, "effort")
            .map_err(|e| format!("field {:?} entry {index}: {e}", "supported_reasoning_levels"))?;
        if !seen.insert(effort.clone()) {
            return Err(format!(
                "field {:?} contains duplicate effort {effort:?}",
                "supported_reasoning_levels"
            ));
        }
    }
    let default = required_string(model, "default_reasoning_level")?;
    if !seen.contains(&default) {
        return Err(format!(
            "default_reasoning_level {default:?} is not listed in supported_reasoning_levels"
        ));
    }
    Ok(())
}

fn required_string(model: &serde_json::Map<String, serde_json::Value>, field: &str) -> Result<String, String> {
    match model.get(field).and_then(serde_json::Value::as_str).map(str::trim) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => Err(format!("field {field:?} must be a non-empty string")),
    }
}

fn required_integer(
    model: &serde_json::Map<String, serde_json::Value>,
    field: &str,
    positive: bool,
) -> Result<i64, String> {
    let value = model.get(field).and_then(serde_json::Value::as_f64);
    let Some(value) = value.filter(|v| v.is_finite() && v.trunc() == *v && *v <= i64::MAX as f64) else {
        return Err(format!("field {field:?} must be an integer"));
    };
    if positive && value <= 0.0 {
        return Err(format!("field {field:?} must be positive"));
    }
    if !positive && value < 0.0 {
        return Err(format!("field {field:?} must not be negative"));
    }
    Ok(value as i64)
}
