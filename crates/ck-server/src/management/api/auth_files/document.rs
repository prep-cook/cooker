//! The document behind a credential: where it is, and the hash a write has to name.
use super::record::{managed_name, path_of};
use crate::management::api::Management;
use crate::store::config_store;
use ck_config::ConfigDocument;
use ck_provider::credential::{Credential, Source};
use ck_provider::credentials::{self, KeyLocation};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::path::PathBuf;
use std::sync::Arc;

pub(in crate::management::api) fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// A credential as a write published it, and the hash of the document that the write stored.
pub(in crate::management::api) struct Committed {
    pub(in crate::management::api) credential: Arc<Credential>,
    pub(in crate::management::api) hash: String,
}

pub(in crate::management::api) fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The document of the credential `id`. A document that is stored but not loaded goes by its
/// file name, which must not name another directory.
pub(in crate::management::api) fn document_path(state: &Management, id: &str) -> Option<PathBuf> {
    match state.rt.store().get(id) {
        Some(c) => path_of(&c).map(ToOwned::to_owned),
        None => managed_name(id).then(|| state.rt.config().auth_dir.join(id)),
    }
}

/// The hash that a write of `c` has to name, as `c` was read. `published` is the digest of the
/// document that `c` was loaded from.
pub(in crate::management::api) fn document_hash(
    state: &Management,
    c: &Credential,
    published: Option<&[u8; 32]>,
) -> Option<String> {
    match &c.source {
        Source::File(_) => published.map(hex),
        Source::Runtime => Some(memory_hash(c)),
        Source::Config { .. } => {
            let (_, resources) = state.config.snapshot().ok()?;
            let json = config_store::resources::document(&resources, true);
            let document = ConfigDocument::from_value(serde_yaml_ng::to_value(&json).ok()?);
            Some(key_group(&document, &c.id).ok()??.hash)
        }
    }
}

/// The hash of a credential that has no document: of its fields in memory.
pub(super) fn memory_hash(c: &Credential) -> String {
    hash(Value::from(c.metadata.clone()).to_string().as_bytes())
}

/// The key group of the configuration that holds an API key.
pub(super) struct KeyGroup {
    pub(super) at: KeyLocation,
    pub(super) hash: String,
}

/// The group of `document` that holds the API key `id`, `None` when there is no such key.
pub(super) fn key_group(document: &ConfigDocument, id: &str) -> Result<Option<KeyGroup>, String> {
    let json = serde_json::to_value(ck_config::AsJson(document.value())).map_err(|e| e.to_string())?;
    let resources = ck_config::resources::split(&json, &[]).map_err(|e| e.to_string())?;
    let (config, _) = config_store::resources::config(&resources).map_err(|e| e.to_string())?;
    let Some(at) = credentials::config_key_location(&config, id) else {
        return Ok(None);
    };
    let group = &json["api-keys"][at.family][at.group];
    Ok(Some(KeyGroup {
        at,
        hash: hash(group.to_string().as_bytes()),
    }))
}
