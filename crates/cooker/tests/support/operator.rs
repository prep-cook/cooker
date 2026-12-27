//! Baseline cooker fixtures over the replacement's public assembly and storage APIs.

use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::Arc;

use ck_config::Config;
use ck_provider::credential::Credential;
use ck_server::Runtime;
use ck_server::store::{config_store::ConfigStore, credential_store::CredentialDb};
use sha2::{Digest as _, Sha256};

pub async fn runtime_with_db(
    config: Config,
    credentials: Vec<Credential>,
    db: Arc<CredentialDb>,
) -> (Arc<Runtime>, cooker::Assembly, tempfile::TempDir) {
    let directory = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let streams = ck_stream::Store::open(ck_stream::Config::new(directory.path().to_path_buf())).unwrap();
    let config = Arc::new(config);
    let store = Arc::new(ConfigStore::open(&directory.path().join("usage.db")).unwrap());
    let assembly = cooker::assemble(config, store).await.unwrap();
    let read = db
        .documents()
        .unwrap()
        .into_iter()
        .map(|(path, bytes)| (path, Sha256::digest(bytes).into()))
        .collect();
    let rt = Runtime::new(assembly.control.clone(), streams, credentials, db).unwrap();
    rt.store().note_loaded(&read);
    (rt, assembly, directory)
}

// The store's private checkpoint is not exposed outside ck-server tests. Locate the
// checkpoint for this test's unique database using ck-utils' canonical path identity.
pub fn working_directory(store: &ConfigStore) -> PathBuf {
    let path = store.path().unwrap().canonicalize().unwrap();
    let hash = format!("{:x}", Sha256::digest(path.as_os_str().as_encoded_bytes()));
    path.parent().unwrap().join(".cooker-work").join(hash)
}

pub struct BlockedCheckpoint {
    path: PathBuf,
    parked: PathBuf,
}

impl Drop for BlockedCheckpoint {
    fn drop(&mut self) {
        std::fs::remove_dir(&self.path).expect("remove checkpoint obstruction");
        std::fs::rename(&self.parked, &self.path).expect("restore old checkpoint");
    }
}

pub fn block_checkpoint_install(store: &ConfigStore) -> BlockedCheckpoint {
    let path = working_directory(store).join("live.db");
    let parked = path.with_extension("blocked-checkpoint");
    std::fs::rename(&path, &parked).unwrap();
    std::fs::create_dir(&path).unwrap();
    BlockedCheckpoint { path, parked }
}
