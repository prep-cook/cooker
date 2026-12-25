use super::*;
use crate::management::api::{self as management, Management};
use crate::observability::{api as access_log, capture::Epoch};
use crate::store::{config_store::ConfigStore, credential_store::CredentialDb};
use ck_quota::{Snapshot as QuotaSnapshot, Store};
use std::{io, process::Command};
pub(super) const ADMIN: &str = "dummy-management-fixture";
pub(super) const KEY: &str = "dummy-realtime-client";
#[path = "count_epoch.rs"]
mod count_epoch;

struct Disk(ck_utils::JsonFile);
impl Store for Disk {
    fn load(&self) -> io::Result<Option<QuotaSnapshot>> {
        self.0.load()
    }
    fn save(&self, s: &QuotaSnapshot) -> io::Result<()> {
        self.0.save(s)
    }
}

pub(super) struct Mounted {
    pub(super) rt: Arc<Runtime>,
    pub(super) quota_dir: std::path::PathBuf,
    pub(super) epoch: Epoch,
    pub(super) proxy: String,
    pub(super) ids: tokio::sync::mpsc::UnboundedReceiver<String>,
    pub(super) stop: tokio::sync::oneshot::Sender<()>,
    pub(super) serving: tokio::task::JoinHandle<io::Result<()>>,
    pub(super) writer: ck_quota::Writer,
}

pub(super) async fn start(upstream_url: String) -> Mounted {
    mount("codex-voice.json", mock_document(), Some(upstream_url)).await
}

async fn mount(file: &str, document: serde_json::Value, codex_url: Option<String>) -> Mounted {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let config = root.join("config.yaml");
    let quota_dir = root.join("data");
    let yaml = format!(
        "management: {{secret-key: {}}}\nobservability: {{logs: {{request-log: true}}}}\nquota: {{directory: {}}}\naccess: {{control-keys: [{{ref: realtime-issuer, key: {KEY}}}]}}\n",
        bcrypt::hash(ADMIN, 4).unwrap(),
        quota_dir.display()
    );
    std::fs::write(&config, yaml + &mounted_catalog::embedded_catalog_sources(root)).unwrap();
    let setup = Command::new(std::env::var_os("WITNESS_COOKER").unwrap())
        .current_dir(root)
        .args(["quota", "init", "--config"])
        .arg(&config)
        .args(["--ref", "realtime-issuer", "--tokens", "100"])
        .output()
        .unwrap();
    assert!(setup.status.success(), "first config import and quota init");
    let store = Arc::new(ConfigStore::open(&root.join("cooker.db")).unwrap());
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let loaded = store.load().unwrap();
    let revision = loaded.rev;
    assert!(revision > 0);
    let mut cfg = loaded.config;
    cfg.auth_dir = db.auth_dir();
    let disk = Disk(ck_utils::JsonFile::open(cfg.quota_directory().unwrap(), "quota.json").unwrap());
    let (quota, writer) = ck_quota::start(Arc::new(disk), Arc::new(ck_quota::TokioClock))
        .await
        .unwrap();
    let path = db.auth_dir().join(file);
    db.save(&path, &serde_json::to_vec(&document).unwrap()).unwrap();
    let credentials = db.scan(&cfg).unwrap().credentials;
    assert_eq!(credentials.len(), 1, "mock credential loaded from the owning database");
    let control = ck_data_control::DataControl::new(Arc::new(cfg), quota, ck_data_control::RequestIds::new(16));
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let mut rt = crate::Runtime::new(Arc::new(control), streams, credentials, db).unwrap();
    let runtime = Arc::get_mut(&mut rt).unwrap();
    if let Some(url) = &codex_url {
        runtime.executors.codex = mock_executor(url);
    }
    runtime.realtime_fixture = Some(crate::realtime::fixture::Fixture {
        passthrough: codex_url.is_some(),
        _directory: directory,
    });
    let mgmt = Management::new(rt.clone(), store.clone());
    assert_eq!(mgmt.published_rev(), revision);
    assert!(Arc::ptr_eq(mgmt.config_store(), &store));
    assert!(rt.config().document["observability"]["logs"]["request-log"].as_bool() == Some(true));
    let dispatcher = rt.observation.get().unwrap();
    let epoch = dispatcher.snapshot().expect("no startup capture epoch");
    eprintln!("WITNESS config_revision={revision} shared_store=true capture_epoch=ready");
    // Keep only the ordinary request IDs assigned by the production access layer.
    let (send, ids) = tokio::sync::mpsc::unbounded_channel();
    let app = crate::app(rt.clone(), management::router(mgmt.clone())).layer(axum::middleware::from_fn(
        move |req: Request, next: axum::middleware::Next| {
            if let Some(id) = req.extensions().get::<access_log::RequestId>() {
                send.send(id.0.clone()).unwrap();
            }
            next.run(req)
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let app = access_log::router(&rt, app);
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(crate::net::listener::serve(listener, app, None, mgmt, async move {
        stopped.await.unwrap()
    }));
    Mounted {
        rt,
        quota_dir,
        epoch,
        proxy,
        ids,
        stop,
        serving,
        writer,
    }
}
