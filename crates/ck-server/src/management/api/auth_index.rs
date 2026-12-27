//! Each `api-keys` entry with its credential's live `auth_index` (Go v8.0.35
//! `injectV8APIKeyAuthIndexesLocked`, `0fb50a18`), for config reads. Writes drop the
//! field again ([`ck_config::resources::strip_read_annotations_at`]).

use std::collections::HashMap;

use ck_config::Config;
use ck_provider::credential::Credential;
use ck_provider::credentials;
use serde_json::{Map, Value};

/// Adds `auth_index` to the v8 `api-keys` entry that each credential synthesized from `cfg`
/// comes from, preferring the index the live credential with that ID carries. Of repeated
/// entries, only the one that the credential comes from has it.
pub(super) fn inject(root: &mut Value, cfg: &Config, live: &HashMap<String, String>) {
    let Some(api_keys) = root.get_mut("api-keys") else {
        return;
    };
    let index = |c: &Credential| match live.get(&c.id).map(|i| i.trim()).filter(|i| !i.is_empty()) {
        Some(i) => i.to_owned(),
        None => credentials::auth_index(c),
    };
    let mut compatible = Vec::new();
    for (c, at) in credentials::synthesize(cfg) {
        let Some(at) = at else {
            compatible.push(c);
            continue;
        };
        let key = api_keys
            .get_mut(at.family)
            .and_then(|family| family.get_mut(at.group)?.get_mut("keys")?.get_mut(at.key));
        if let Some(key) = key.and_then(Value::as_object_mut) {
            set(key, index(&c));
        }
    }
    let Some(groups) = api_keys.get_mut("openai-compatibility").and_then(Value::as_array_mut) else {
        return;
    };
    // These have no location: each carries the position of its group among those with a
    // base URL.
    let based = groups.iter_mut().filter_map(Value::as_object_mut).filter(|group| {
        let base = group.get("base-url").and_then(Value::as_str);
        base.is_some_and(|base| !base.trim().is_empty())
    });
    for (position, group) in based.enumerate() {
        let position = position.to_string();
        let mine: Vec<&Credential> = compatible
            .iter()
            .filter(|c| c.attributes.get("config_index") == Some(&position))
            .collect();
        match group.get_mut("keys").and_then(Value::as_array_mut) {
            Some(keys) if !keys.is_empty() => {
                for (key, c) in keys.iter_mut().zip(&mine) {
                    if let Some(key) = key.as_object_mut() {
                        set(key, index(c));
                    }
                }
            }
            _ => {
                if let Some(c) = mine.iter().find(|c| !c.attributes.contains_key("api_key")) {
                    set(group, index(c));
                }
            }
        }
    }
}

fn set(entry: &mut Map<String, Value>, index: String) {
    if !index.is_empty() {
        entry.insert("auth_index".into(), index.into());
    }
}

#[cfg(test)]
mod tests;
