//! Explicit private catalog files for service fixtures that are not testing catalog downloads.

use std::path::Path;

use ck_provider::registry::{MODELS_JSON, codex_client_models, devin};

pub fn embedded_catalog_sources(root: &Path) -> String {
    let mut yaml = "\nmodels:\n  prices: off\n".to_owned();
    for (key, data) in [
        ("catalog", MODELS_JSON.as_bytes()),
        ("codex-catalog", codex_client_models::CLIENT_MODELS_JSON.as_bytes()),
        ("devin-catalog", devin::EMBEDDED),
    ] {
        let path = root.join(format!("{key}.json"));
        std::fs::write(&path, data).unwrap();
        // JSON strings are also YAML strings; quote paths even in unusual TMPDIRs.
        yaml.push_str(&format!("  {key}: {}\n", serde_json::to_string(&path).unwrap()));
    }
    yaml
}
