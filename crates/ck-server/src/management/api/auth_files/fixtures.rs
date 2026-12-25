//! Fixtures the credential tests share.
use super::document::{document_path, hash};
use super::fields::patch;
use super::reply::Refusal;
use crate::management::api::Management;
use ck_provider::credential::{Credential, MetadataPatch};
use ck_provider::credentials;
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::sync::Arc;

pub(super) fn management(name: &str, files: &[(&str, &str)]) -> (Arc<Management>, std::path::PathBuf) {
    management_with(name, files, |_| {})
}

/// [`management`], with `edit` applied to the loaded credentials first.
fn management_with(
    name: &str,
    files: &[(&str, &str)],
    edit: impl FnOnce(&mut Vec<Credential>),
) -> (Arc<Management>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("cooker-modify-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (file, body) in files {
        std::fs::write(dir.join(file), body).unwrap();
    }
    let store = Arc::new(crate::store::config_store::ConfigStore::memory_with(""));
    let mut cfg = store.load().unwrap().config;
    cfg.auth_dir = dir.clone();
    let mut scan = credentials::scan_auth_dir(&cfg);
    edit(&mut scan.credentials);
    let rt = crate::testing::management_runtime(
        cfg.clone(),
        scan.credentials,
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
    );
    let materialized = rt.config().auth_dir.clone();
    let read = scan
        .read
        .into_iter()
        .map(|(path, hash)| (materialized.join(path.strip_prefix(&dir).unwrap()), hash))
        .collect();
    rt.store().note_loaded(&read);
    std::fs::remove_dir_all(dir).unwrap();
    (Management::new(rt, store), materialized)
}

pub(super) fn sqlite_management() -> (
    Arc<Management>,
    Arc<crate::store::credential_store::CredentialDb>,
    PathBuf,
) {
    let root = std::env::temp_dir().join(format!("cooker-management-sqlite-{}", uuid::Uuid::new_v4()));
    let config = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    config.import_yaml("oauth: {}\n", "test", "").unwrap();
    let db = crate::store::credential_store::CredentialDb::initialize(config.clone()).unwrap();
    db.save(
        &db.auth_dir().join("a.json"),
        br#"{"type":"claude","access_token":"old","extra_field":{"keep":true}}"#,
    )
    .unwrap();
    let mut cfg = config.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let scan = credentials::scan_auth_dir(&cfg);
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        scan.credentials,
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        db.clone(),
    );
    (Management::new(rt, config), db, root)
}

/// What a token refresh commits: the store's compare-and-swap patch.
pub(super) fn refresh(state: &Management, id: &str, token: &str) {
    let current = state.rt.store().get(id).unwrap();
    let patch = MetadataPatch {
        set: Map::from_iter([("access_token".into(), token.into())]),
        remove: vec![],
    };
    state.rt.store().apply_patch(id, current.revision, &patch).unwrap();
}

pub(super) fn on_disk(dir: &std::path::Path, file: &str) -> Value {
    serde_json::from_slice(&std::fs::read(dir.join(file)).unwrap()).unwrap()
}

/// A `PATCH` of `id` that names the hash of its document as stored now.
pub(super) async fn edit(state: &Arc<Management>, id: &str, body: &str) -> Result<(), Refusal> {
    let db = state.rt.store().credential_backend();
    let path = document_path(state, id).ok_or_else(Refusal::missing)?;
    let stored = db.read(&path).unwrap().unwrap_or_default();
    let edited = patch(state, id.to_owned(), hash(&stored), body.as_bytes()).await;
    edited.map(drop)
}
