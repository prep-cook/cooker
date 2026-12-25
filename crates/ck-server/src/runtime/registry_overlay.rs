//! Publishes the runtime's model registry to the translators and executors.

use std::sync::{Arc, Weak};

use ck_provider::registry::{self, ModelInfo};

use super::state::Runtime;

/// Reads [`Runtime::registry`] on every call, so a changed account, model list, setting or
/// catalog shows at once.
struct Overlay(Weak<Runtime>);

/// Installs `rt`'s registry as the one `ck_provider::registry::lookup_model` and its siblings
/// read. The lookup is process-wide: call it once, at startup.
pub fn install_registry(rt: &Arc<Runtime>) {
    registry::install_overlay(Some(Arc::new(Overlay(Arc::downgrade(rt)))));
}

impl registry::Overlay for Overlay {
    fn lookup(&self, id: &str, provider: Option<&str>) -> Option<ModelInfo> {
        self.0.upgrade()?.registry().info(id, provider).map(|s| s.to_info())
    }

    fn for_credential(&self, credential_id: &str, model: &str) -> Option<ModelInfo> {
        let registry = self.0.upgrade()?.registry();
        registry.client_model(credential_id, model).map(|s| s.to_info())
    }

    fn available_by_provider(&self, provider: &str) -> Vec<ModelInfo> {
        let Some(rt) = self.0.upgrade() else {
            return Vec::new();
        };
        rt.registry()
            .available_by_provider(provider, |client, model| rt.suspension(client, model))
            .iter()
            .map(|s| s.to_info())
            .collect()
    }

    fn available(&self) -> Vec<ModelInfo> {
        let Some(rt) = self.0.upgrade() else {
            return Vec::new();
        };
        rt.registry()
            .available_with(|client, model| rt.suspension(client, model))
            .map(|s| s.to_info())
            .collect()
    }

    fn model_providers(&self, model: &str) -> Vec<String> {
        let Some(rt) = self.0.upgrade() else {
            return Vec::new();
        };
        rt.registry().model_providers(model)
    }
}
