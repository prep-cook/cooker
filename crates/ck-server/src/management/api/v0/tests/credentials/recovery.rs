use super::*;
use crate::store::credential_store::CredentialDb;
use ck_utils::config_db::installation::{self, Stage};

#[tokio::test]
async fn recovered_deletion_removes_running_account() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Arc::new(crate::testing::config_store(&path).unwrap());
    store.import_yaml("config-version: 8", "test", "").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(config, vec![], executors(), db);
    let server = served_on(rt, store, KEY, "http://127.0.0.1:1/latest", true);
    let db = server.state.rt.store().credential_backend();
    db.save(&db.auth_dir().join("a.json"), A.as_bytes()).unwrap();
    server.state.reconcile_credentials(None);
    assert_eq!(server.state.rt.store().snapshot().len(), 1);
    let tag = format!("\"{}\"", hash_of(A));
    let headers = [("if-match", tag.as_str())];
    let fault = installation::once(&path, Stage::BeforeReplace, || {
        Err(std::io::Error::other("storage fault"))
    });
    assert!(send(&server, ("DELETE", ONE), &headers, "").await.0 >= 500);
    drop(fault);
    assert_eq!(send(&server, ("DELETE", ONE), &headers, "").await.0, 404);
    assert!(stored(&server)[0].is_none());
    assert!(server.state.rt.store().snapshot().is_empty());
}
