//! Enabling and disabling a credential.
use super::codex_lock::with_codex_lock;
use super::document::{Committed, KeyGroup, key_group, memory_hash};
use super::reply::Refusal;
use super::save::{committed, note_disabled, patch_error, save_file_backed};
use crate::management::api::Management;
use crate::runtime::credential_store::PatchError;
use ck_provider::credential::{Credential, Source};
use ck_provider::credentials;
use std::sync::{Arc, PoisonError};

/// Why an API key of the configuration was not switched.
enum KeyRefusal {
    Missing,
    Changed,
    Failed(String),
}

/// Go `toggleConfigAPIKeyExcludedAll`: a config API key is disabled by adding `*` to
/// its excluded models. The key's own list is written (group inheritance resolved).
/// Nothing is written unless the hash of its key group is `expected`. The caller holds
/// `disk`.
fn toggle_config_key(
    state: &Management,
    disk: &std::sync::MutexGuard<'_, ()>,
    id: &str,
    expected: &str,
    disabled: bool,
) -> Result<Committed, Refusal> {
    let message = format!("{} {id}", if disabled { "disable" } else { "enable" });
    let missing = || KeyRefusal::Missing;
    let mut stored = String::new();
    let edited = state.edit_document(disk, "credentials-api", &message, |doc| -> Result<(), KeyRefusal> {
        // Locate the key in the document being edited, which may be newer than the
        // published config (another process committed since the last poll).
        let Some(KeyGroup { at, hash }) = key_group(doc, id).map_err(KeyRefusal::Failed)? else {
            return Err(KeyRefusal::Missing);
        };
        if hash != expected {
            return Err(KeyRefusal::Changed);
        }
        let credentials::KeyLocation {
            family,
            group: g,
            key: k,
        } = at;
        let group = doc.get(&["api-keys", family]).and_then(|v| v.get(g)).cloned();
        let key_value = group.as_ref().and_then(|grp| grp.get("keys")?.get(k)).cloned();
        let next = exclusions(key_value.as_ref(), group.as_ref(), disabled);
        let mut keys = group
            .and_then(|grp| grp.get("keys").cloned())
            .and_then(|v| v.as_sequence().cloned())
            .ok_or_else(missing)?;
        let entry = keys
            .get_mut(k)
            .and_then(serde_yaml_ng::Value::as_mapping_mut)
            .ok_or_else(missing)?;
        entry.insert(
            "excluded-models".into(),
            serde_yaml_ng::Value::Sequence(next.into_iter().map(Into::into).collect()),
        );
        // Sequence elements are replaced through their parent list.
        let mut groups = doc
            .get(&["api-keys", family])
            .and_then(|v| v.as_sequence().cloned())
            .ok_or_else(missing)?;
        if let Some(grp) = groups.get_mut(g).and_then(serde_yaml_ng::Value::as_mapping_mut) {
            grp.insert("keys".into(), serde_yaml_ng::Value::Sequence(keys));
        }
        doc.update(&["api-keys", family], serde_yaml_ng::Value::Sequence(groups), false)
            .map_err(|e| KeyRefusal::Failed(e.to_string()))?;
        stored = key_group(doc, id)
            .map_err(KeyRefusal::Failed)?
            .ok_or_else(missing)?
            .hash;
        Ok(())
    });
    let failed = match edited {
        Ok(_) => {
            let credential = state.rt.store().get(id).ok_or_else(Refusal::missing)?;
            return Ok(Committed {
                credential,
                hash: stored,
            });
        }
        Err(Ok(KeyRefusal::Missing)) => return Err(Refusal::missing()),
        Err(Ok(KeyRefusal::Changed)) => return Err(Refusal::changed()),
        Err(Ok(KeyRefusal::Failed(e))) => e,
        Err(Err(e)) => e.to_string(),
    };
    // Like /admin: the response carries fixed text only.
    tracing::error!("failed to update config api key: {failed}");
    Err(Refusal::store("failed to update the API key in the configuration"))
}

/// The key's excluded models, or those of its group, with the `*` that switches it off.
fn exclusions(key: Option<&serde_yaml_ng::Value>, group: Option<&serde_yaml_ng::Value>, disabled: bool) -> Vec<String> {
    let pick = |v: Option<&serde_yaml_ng::Value>| -> Option<Vec<String>> {
        v.filter(|v| !v.is_null())?
            .as_sequence()
            .map(|s| s.iter().filter_map(|m| m.as_str().map(str::to_owned)).collect())
    };
    let current = pick(key.and_then(|kv| kv.get("excluded-models")))
        .or_else(|| pick(group.and_then(|grp| grp.get("excluded-models"))))
        .unwrap_or_default();
    let mut next: Vec<String> = current.into_iter().filter(|m| m.trim() != "*").collect();
    if disabled {
        next.push("*".into());
    }
    credentials::normalize_excluded(&next)
}

/// `c` switched off or on in memory.
pub(super) fn switched(c: &Credential, disabled: bool) -> Credential {
    let mut next = c.clone();
    next.disabled = disabled;
    next.metadata.insert("disabled".into(), disabled.into());
    next
}

/// Switches the credential `id` off or on while its document hash is `expected`.
pub(super) async fn toggle(
    state: &Arc<Management>,
    id: String,
    expected: String,
    disabled: bool,
) -> Result<Committed, Refusal> {
    let target = state.rt.store().get(&id).ok_or_else(Refusal::missing)?;
    if matches!(target.source, Source::Runtime) {
        // Go `applyAuthDisabledState` then `Manager.Update`, which never persists a
        // runtime-only auth: the change lives in memory until the relay session ends.
        if memory_hash(&target) != expected {
            return Err(Refusal::changed());
        }
        let store = state.rt.store();
        let credential = store
            .replace_config_backed(switched(&target, disabled), target.revision)
            .map_err(patch_error)?;
        note_disabled(state, &id, Some(disabled));
        let hash = memory_hash(&credential);
        return Ok(Committed { credential, hash });
    }
    let saved = with_codex_lock(state, move |state, lock| {
        let disk = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(target.source, Source::Config { .. }) {
            return Ok(toggle_config_key(state, &disk, &id, &expected, disabled));
        }
        // Go v8.0.35 `Manager.Modify`: the flag lands on the record as it is now; its
        // document still has to be the one that the request names.
        let mut current = target.clone();
        for _ in 0..16 {
            let mut metadata = current.metadata.clone();
            metadata.insert("disabled".into(), disabled.into());
            match save_file_backed(state, &current, &metadata, &[], Some(&expected), lock) {
                Ok(saved) => {
                    note_disabled(state, &id, Some(disabled));
                    return Ok(committed(saved));
                }
                Err(PatchError::LockBusy(path)) => return Err(path),
                Err(PatchError::Stale { .. }) => match state.rt.store().get(&id) {
                    Some(c) => current = c,
                    None => return Ok(Err(Refusal::missing())),
                },
                Err(e) => return Ok(Err(patch_error(e))),
            }
        }
        let current = current.revision;
        Ok(Err(patch_error(PatchError::Stale { current })))
    })
    .await;
    saved.unwrap_or_else(|e| Err(patch_error(PatchError::Io(e))))
}

#[cfg(test)]
mod tests {
    use super::super::document::document_hash;
    use super::super::fixtures::{edit, management, refresh};
    use super::*;
    use crate::management::api::Management;
    use ck_provider::credential::Source;
    use serde_json::json;

    #[tokio::test]
    async fn config_key_toggles_are_stored_and_published() {
        let (state, dir) = management("config-toggle", &[]);
        state
            .config_store()
            .import_yaml(
                "api-keys:\n  claude:\n    - excluded-models: [hidden]\n      keys:\n        - api-key: test-key\n",
                "test",
                "",
            )
            .unwrap();
        crate::management::watching::reload(&state).unwrap();
        let id = state
            .rt
            .store()
            .snapshot()
            .iter()
            .find(|c| matches!(c.source, Source::Config { .. }))
            .unwrap()
            .id
            .clone();
        for disabled in [true, false] {
            let disk = state.disk.lock().unwrap();
            let hash = document_hash(&state, &state.rt.store().get(&id).unwrap(), None).unwrap();
            let refused = toggle_config_key(&state, &disk, &id, &"0".repeat(64), disabled).err();
            assert_eq!(refused.unwrap().status, 412);
            let done = toggle_config_key(&state, &disk, &id, &hash, disabled).ok().unwrap();
            let shown = document_hash(&state, &done.credential, None);
            assert_eq!(
                shown,
                Some(done.hash),
                "the answer has the hash that the next read shows"
            );
            let loaded = state.config_store().load().unwrap();
            let provider = loaded.resources.iter().find(|r| r.kind.name() == "provider").unwrap();
            let excluded = provider.spec["keys"][0]["excluded-models"].as_array().unwrap();
            assert_eq!(excluded.iter().any(|v| v == "*"), disabled);
            assert!(excluded.iter().any(|v| v == "hidden"));
            assert_eq!(
                state.rt.store().get(&id).unwrap().attributes["excluded_models"]
                    .split(',')
                    .any(|v| v == "*"),
                disabled
            );
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A patch re-reads only its own credential. A whole-folder rescan could publish
    /// another credential's file as a scan read it before that credential's refresh
    /// committed; here that older file sits on disk while the store holds the refresh.
    #[tokio::test]
    async fn a_patch_publishes_only_the_credential_it_changed() {
        let (state, dir) = management(
            "only",
            &[
                ("a.json", r#"{"type":"claude","access_token":"fake-a"}"#),
                ("c.json", r#"{"type":"claude","access_token":"fake-old"}"#),
            ],
        );
        refresh(&state, "c.json", "fake-new");
        std::fs::write(dir.join("c.json"), r#"{"type":"claude","access_token":"fake-old"}"#).unwrap();
        let token = |state: &Management| state.rt.store().get("c.json").unwrap().metadata["access_token"].clone();
        edit(&state, "a.json", r#"{"note":1}"#).await.unwrap();
        edit(&state, "a.json", r#"{"type":"codex"}"#).await.unwrap();
        edit(&state, "a.json", r#"{"disabled":true}"#).await.unwrap();
        assert_eq!(token(&state), "fake-new");
        let a = state.rt.store().get("a.json").unwrap();
        assert_eq!(
            (a.provider.as_str(), a.disabled, &a.metadata["note"]),
            ("codex", true, &json!(1))
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
