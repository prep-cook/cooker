//! Credential file download.
use super::document::document_path;
use super::reply::{Refusal, blocking};
use super::source::read_file;
use crate::management::api::Management;
use std::sync::Arc;

/// The file name and the stored bytes of the credential `id`, secrets included.
pub(in crate::management::api) async fn download(
    state: &Arc<Management>,
    id: String,
) -> Result<(String, Vec<u8>), Refusal> {
    blocking(state, move |state| {
        let path = document_path(state, &id).ok_or_else(Refusal::missing)?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        match read_file(state, &path) {
            Ok(bytes) => Ok((name, bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Refusal::missing()),
            Err(e) => Err(Refusal::store(format!("failed to read the credential: {e}"))),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::{edit, sqlite_management};
    use super::*;
    use serde_json::Value;
    use std::sync::Arc;

    #[tokio::test]
    async fn sqlite_fields_download_and_delete_survive_discarded_working_files() {
        let (state, db, root) = sqlite_management();
        edit(&state, "a.json", r#"{"note":"saved"}"#).await.unwrap();
        edit(&state, "a.json", r#"{"disabled":true}"#).await.unwrap();
        let auth = db.auth_dir().join("a.json");
        let bytes = db.read(&auth).unwrap().unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["note"], "saved");
        assert_eq!(doc["disabled"], true);
        assert_eq!(doc["extra_field"]["keep"], true);
        std::fs::remove_file(&auth).unwrap();
        let (name, sent) = download(&state, "a.json".into()).await.unwrap();
        assert_eq!((name.as_str(), sent.as_slice()), ("a.json", bytes.as_ref()));
        drop(state);
        let cache = db.auth_dir();
        drop(db);
        std::fs::remove_dir_all(&cache).unwrap();
        let store = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
        let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
        assert_eq!(std::fs::read(&auth).unwrap(), bytes);
        std::fs::remove_file(&auth).unwrap();
        db.delete(&auth).unwrap();
        drop(db);
        drop(store);
        std::fs::remove_dir_all(&cache).unwrap();
        let db = crate::store::credential_store::CredentialDb::initialize(Arc::new(
            crate::testing::config_store(&root.join("cooker.db")).unwrap(),
        ))
        .unwrap();
        assert!(db.read(&auth).unwrap().is_none());
        assert!(!auth.exists());
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn sqlite_external_downloads_use_source_bytes_and_stale_edits_cannot_resurrect_deleted_auths() {
        let (state, db, root) = sqlite_management();
        let external = root.join("explicit.json");
        let bytes = br#"{"type":"claude","access_token":"external","opaque":[1,2]}"#;
        db.save(&external, bytes).unwrap();
        {
            let _disk = state.disk.lock().unwrap();
            state.publish((*state.rt.config()).clone(), None);
        }
        std::fs::remove_file(&external).unwrap();
        let (name, sent) = download(&state, external.display().to_string()).await.unwrap();
        assert_eq!((name.as_str(), sent.as_slice()), ("explicit.json", bytes.as_ref()));
        let deleted = db.auth_dir().join("a.json");
        db.delete(&deleted).unwrap();
        assert!(
            state.rt.store().get("a.json").is_some(),
            "another process's delete has not reconciled yet"
        );
        let refused = edit(&state, "a.json", r#"{"note":"stale"}"#).await.unwrap_err();
        assert_eq!(refused.status, 404);
        let refused = edit(&state, "a.json", r#"{"disabled":true}"#).await.unwrap_err();
        assert_eq!(refused.status, 404);
        assert!(db.read(&deleted).unwrap().is_none());
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }
}
