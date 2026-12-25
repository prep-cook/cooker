//! Private runtime assembly for local Realtime upstream fixtures.

use std::path::Path;
use std::sync::{Arc, Mutex};

use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use ck_provider::codex::CodexExecutor;
use ck_provider::credential::Credential;
use ck_quota::{Snapshot, Store, TokioClock};

use crate::Runtime;
use crate::store::{config_store::ConfigStore, credential_store::CredentialDb};

pub(crate) struct Fixture {
    pub(crate) passthrough: bool,
    pub(super) _directory: tempfile::TempDir,
}

#[derive(Default)]
struct QuotaStore(Mutex<Option<Snapshot>>);

impl Store for QuotaStore {
    fn load(&self) -> std::io::Result<Option<Snapshot>> {
        Ok(self.0.lock().unwrap().clone())
    }

    fn save(&self, snapshot: &Snapshot) -> std::io::Result<()> {
        *self.0.lock().unwrap() = Some(snapshot.clone());
        Ok(())
    }
}

pub async fn realtime_test_runtime(
    config: Config,
    credentials: Vec<Credential>,
    executor: CodexExecutor,
) -> Arc<Runtime> {
    test_runtime_in(
        config,
        credentials,
        executor,
        tempfile::tempdir().unwrap(),
        Arc::new(QuotaStore::default()),
    )
    .await
    .0
}

pub(super) async fn test_runtime_in(
    mut config: Config,
    credentials: Vec<Credential>,
    executor: CodexExecutor,
    directory: tempfile::TempDir,
    store: Arc<dyn Store>,
) -> (Arc<Runtime>, ck_quota::Writer) {
    let endpoints = executor.live_endpoints();
    for endpoint in [&endpoints.call_url, &endpoints.api_base] {
        let url = url::Url::parse(endpoint).unwrap();
        assert!(matches!(url.host_str(), Some("127.0.0.1" | "[::1]")));
    }
    let root: &Path = directory.path();
    let db = CredentialDb::initialize(Arc::new(
        ConfigStore::open_in(&root.join("cooker.db"), true, root.join("workspace")).unwrap(),
    ))
    .unwrap();
    config.auth_dir = db.auth_dir();
    let mut stream_config = ck_stream::Config::new(root.join("streams"));
    stream_config.pool_bytes = Some(32 * 1024 * 1024);
    let streams = ck_stream::Store::open(stream_config).unwrap();
    for record in &config.control_keys {
        ck_quota::initialize(&*store, &record.reference, 100).unwrap();
    }
    let (quota, writer) = ck_quota::start(store, Arc::new(TokioClock)).await.unwrap();
    let control = Arc::new(DataControl::new(Arc::new(config), quota, RequestIds::new(16)));
    let mut rt = Runtime::new(control, streams, credentials, db).unwrap();
    let runtime = Arc::get_mut(&mut rt).unwrap();
    runtime.executors.codex = executor;
    runtime.realtime_fixture = Some(Fixture {
        passthrough: true,
        _directory: directory,
    });
    (rt, writer)
}
