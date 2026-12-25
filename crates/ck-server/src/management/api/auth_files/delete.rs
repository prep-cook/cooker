//! Credential file deletion.
use super::document::{document_path, hash};
use super::reply::{Refusal, blocking};
use super::source::resync;
use crate::management::api::Management;
use std::path::Path;
use std::sync::{Arc, PoisonError};

/// Deletion does not wait for a refresh holding the document's lock: a busy document
/// leaves the durable set intact.
fn delete_lock(path: &Path) -> Result<std::fs::File, Refusal> {
    let file = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(Refusal::store)?;
    if !ck_provider::codex_siwc_bind::try_lock(&file).map_err(Refusal::store)? {
        return Err(Refusal::busy("credential refresh in progress; retry deletion"));
    }
    Ok(file)
}

/// Deletes the document of the credential `id` while its hash is `expected`. A credential
/// without a document is not found. Callers hold `disk` and resync afterwards.
pub(in crate::management::api) fn delete_locked(state: &Management, id: &str, expected: &str) -> Result<(), Refusal> {
    let target = document_path(state, id).ok_or_else(Refusal::missing)?;
    let db = state.rt.store().credential_backend();
    let internal = |e: anyhow::Error| Refusal::store(e.to_string());
    let _lock = delete_lock(&target)?;
    let stored = db.read(&target).map_err(internal)?.ok_or_else(Refusal::missing)?;
    if hash(&stored) != expected {
        return Err(Refusal::changed());
    }
    db.delete(&target).map_err(internal)?;
    state.oauth.invalidate_siwc(&target);
    Ok(())
}

/// [`delete_locked`] off the async workers.
pub(in crate::management::api) async fn delete(
    state: &Arc<Management>,
    id: String,
    expected: String,
) -> Result<(), Refusal> {
    blocking(state, move |state| {
        let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
        let deleted = delete_locked(state, &id, &expected);
        resync(state);
        deleted
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::sqlite_management;
    use super::*;

    #[tokio::test]
    async fn sqlite_deletion_conflicts_with_inflight_refresh_without_losing_documents() {
        let (state, db, root) = sqlite_management();
        let path = db.auth_dir().join("a.json");
        let held = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
        let before = db.read(&path).unwrap().unwrap();
        let refused = delete_locked(&state, "a.json", &hash(&before)).unwrap_err();
        assert_eq!((refused.status, refused.code), (409, "credential_busy"));
        assert!(refused.detail.contains("retry deletion"), "{refused:?}");
        assert_eq!(db.read(&path).unwrap().unwrap(), before);
        drop(held);
        let refused = delete_locked(&state, "a.json", &hash(b"other")).unwrap_err();
        assert_eq!((refused.status, refused.code), (412, "precondition_failed"));
        assert_eq!(db.read(&path).unwrap().unwrap(), before);
        std::fs::remove_file(&path).unwrap();
        delete_locked(&state, "a.json", &hash(&before)).unwrap();
        assert!(db.read(&path).unwrap().is_none());
        assert!(!path.exists());
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
