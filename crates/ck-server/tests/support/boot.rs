//! A runtime assembled through the public entry points `cooker::serve` uses, shared by the
//! heap budget test and examples/claude_latency.rs.

use std::path::Path;
use std::sync::Arc;

use ck_config::Config;
use ck_data_control::{DataControl, RequestIds};
use ck_provider::credential::Credential;
use ck_quota::{Snapshot, Store, TokioClock, Writer};
use ck_server::Runtime;
use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;

/// No `quota.directory`: nothing to load, and nothing is saved.
struct NoQuota;

impl Store for NoQuota {
    fn load(&self) -> std::io::Result<Option<Snapshot>> {
        Ok(None)
    }

    fn save(&self, _: &Snapshot) -> std::io::Result<()> {
        Err(std::io::Error::other("no quota.directory is configured"))
    }
}

pub struct Booted {
    pub runtime: Arc<Runtime>,
    pub config_store: Arc<ConfigStore>,
    /// Held for as long as the runtime serves.
    _quota: Writer,
}

/// A runtime serving the configuration `yaml`, with the upstream keys it configures and
/// the login files' credentials `logins`. The configuration database is made in `dir`.
pub async fn boot(dir: &Path, yaml: &str, logins: Vec<Credential>) -> Booted {
    let config_store = Arc::new(ConfigStore::open(&dir.join("cooker.db")).unwrap());
    config_store.import_yaml(yaml, "import", "").unwrap();
    let db = CredentialDb::initialize(config_store.clone()).unwrap();
    let mut config = Config::parse(yaml).unwrap();
    config.auth_dir = db.auth_dir();
    let mut credentials = logins;
    credentials.extend(ck_provider::credentials::from_config(&config));
    let (quota, writer) = ck_quota::start(Arc::new(NoQuota), Arc::new(TokioClock)).await.unwrap();
    let ids = RequestIds::new(RequestIds::DEFAULT_CAPACITY);
    let control = Arc::new(DataControl::new(Arc::new(config), quota, ids));
    let streams = ck_stream::Store::open(ck_stream::Config::new(dir.join("streams"))).unwrap();
    Booted {
        runtime: Runtime::new(control, streams, credentials, db).unwrap(),
        config_store,
        _quota: writer,
    }
}
