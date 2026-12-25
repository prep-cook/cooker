//! Admin contract tests use a disposable SQLite database and real loopback HTTP.
//! No provider requests, real credentials, or default auth directory are involved.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::Runtime;
use crate::management::api::{self as management, Management, Options};
use crate::store::config_store::Kind;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[path = "admin_contract/access.rs"]
mod access;
mod admin_errors;
#[path = "admin_contract/config_history.rs"]
mod config_history;
#[path = "admin_contract/configuration.rs"]
mod configuration;
#[path = "admin_contract/credentials.rs"]
mod credentials;
#[path = "admin_contract/moved.rs"]
mod moved;
#[path = "admin_contract/secrets.rs"]
mod secrets;

const KEY: &str = "admin-http-test-key";
const BODY_LIMIT: usize = 16 * 1024 * 1024;
static NEXT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct Fixture {
    pub(super) dir: PathBuf,
    state: Arc<Management>,
    pub(super) rt: Arc<Runtime>,
    client: wreq::Client,
    base: String,
    server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    pub(super) async fn new(name: &str, trusted_proxy: bool) -> Self {
        Self::with_management_password(name, trusted_proxy, String::new()).await
    }

    async fn with_management_password(name: &str, trusted_proxy: bool, management_password: String) -> Self {
        let dir = Path::new("/var/tmp").join(format!(
            "admin-contract-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(dir.join("auth")).unwrap();
        let hash = bcrypt::hash(KEY, 4).unwrap();
        let trusted = if trusted_proxy {
            "trusted-proxies: ['127.0.0.1']"
        } else {
            "trusted-proxies: []"
        };
        let store = Arc::new(crate::testing::config_store(&dir.join("config.db")).unwrap());
        store.import_yaml(&format!(
            "config-version: 8\nserver: {{host: '127.0.0.1', port: 0, {trusted}}}\nmanagement: {{secret-key: '{hash}', allow-remote: false}}\nrouting: {{retry: {{request-retry: 3}}}}\naccess: {{api-keys: [client-http-test-secret]}}\nobservability: {{logs: {{request-log: true}}}}\n"), "test", "fixture").unwrap();
        let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
        let mut cfg = store.load().unwrap().config;
        cfg.auth_dir = db.auth_dir();
        let credentials = ck_provider::credentials::from_config(&cfg);
        let rt = crate::testing::management_runtime_with_db(
            cfg,
            credentials,
            ck_provider::executors::Executors {
                claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
                codex: Default::default(),
                devices: Default::default(),
                openai: Default::default(),
                google: Default::default(),
            },
            db,
        );
        let state = Management::with_options(
            rt.clone(),
            store,
            Options {
                management_password: Some(management_password),
                log_dir: Some(dir.join("logs")),
                ..Default::default()
            },
        );
        let app = crate::observability::api::router(&rt, crate::app(rt.clone(), management::router(state.clone())));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let client = wreq::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            dir,
            state,
            rt,
            client,
            base,
            server,
        }
    }

    pub(super) fn request(&self, method: wreq::Method, path: &str) -> wreq::RequestBuilder {
        self.client
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(KEY)
    }

    /// A write that names what it replaces now: the revision of the one resource, that
    /// the resource is new, or the global revision.
    pub(super) async fn write(&self, method: wreq::Method, path: &str) -> wreq::RequestBuilder {
        let bare = path.split('?').next().unwrap_or(path);
        let (name, value) = if bare.starts_with("/admin/v0/config/resources/") {
            let read = self.request(wreq::Method::GET, bare).send().await.unwrap();
            match read.headers().get("etag") {
                Some(tag) => ("if-match", tag.to_str().unwrap().to_owned()),
                None => ("if-none-match", "*".to_owned()),
            }
        } else {
            ("if-match", format!("\"{}\"", self.head()))
        };
        self.request(method, path).header(name, value)
    }

    pub(super) async fn export(&self) -> (String, Value) {
        let response = self
            .request(wreq::Method::GET, "/admin/v0/config/export")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let tag = response.headers()["etag"].to_str().unwrap().to_owned();
        let revision = response.headers()["x-ck-revision"]
            .to_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let body = response.json::<Value>().await.unwrap();
        assert_eq!(body["revision"], revision);
        assert_eq!(tag, format!("\"{revision}\""));
        (tag, body)
    }

    fn head(&self) -> u64 {
        self.state.config_store().snapshot().unwrap().0
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn batch_document(name: &str, data: &[u8]) -> Value {
    use base64::Engine as _;
    json!({"name": name, "data": base64::engine::general_purpose::STANDARD.encode(data)})
}

/// A batch document that says it is new.
pub(super) fn new_document(name: &str, data: &[u8]) -> Value {
    let mut document = batch_document(name, data);
    document["if_none_match"] = true.into();
    document
}

/// A batch document that replaces one holding `current`.
fn replacing(name: &str, data: &[u8], current: &[u8]) -> Value {
    use sha2::Digest as _;
    let mut document = batch_document(name, data);
    document["if_match"] = format!("{:x}", sha2::Sha256::digest(current)).into();
    document
}

async fn download_credential(f: &Fixture, name: &str) -> Vec<u8> {
    let response = f
        .request(wreq::Method::GET, &format!("/admin/v0/credentials/{name}/download"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.bytes().await.unwrap().to_vec()
}

async fn rejected(response: wreq::Response, status: u16, code: &str) -> Value {
    assert_eq!(response.status().as_u16(), status);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("application/json")
    );
    assert_eq!(response.headers()["cache-control"], "no-store");
    let id = response.headers()["x-request-id"].to_str().unwrap().to_owned();
    assert!(!id.is_empty());
    let body = response.json::<Value>().await.unwrap();
    let error = admin_errors::assert_common(&body);
    assert_eq!(error["code"], code);
    assert_eq!(error["status"], status);
    assert_eq!(error["request_id"], id);
    error.clone()
}

async fn raw_http(base: &str, headers: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(base.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    stream.write_all(headers.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(response).unwrap()
}
