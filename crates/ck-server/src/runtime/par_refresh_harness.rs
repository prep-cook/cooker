//! Shared fixtures of the credential refresh parity tests.

use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ck_config::Config;
use ck_provider::claude::ClaudeExecutor;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use ck_provider::credential::Credential;
use ck_provider::exec::ExecError;
use ck_provider::kimi::KimiExecutor;
use serde_json::{Value, json};
use tokio::sync::Semaphore;

use crate::Runtime;
use crate::runtime::credential_store::RefreshAdmission;
use crate::store::config_store::ConfigStore;
use crate::store::credential_store::CredentialDb;

pub(in crate::runtime) const WAIT: Duration = Duration::from_secs(10);
pub(in crate::runtime) const INVALID_GRANT: &str = r#"{"error":"invalid_grant","error_description":"revoked"}"#;

const MESSAGE: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":1}}"#;

/// The upstream's 401 reports usage too, which nobody may be charged for.
const REFUSAL: &str = r#"{"type":"error","error":{"type":"authentication_error","message":"token expired"},"usage":{"input_tokens":9,"output_tokens":9}}"#;

const CHAT: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"kimi-k2","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

const KIMI_TOKENS: &str = r#"{"access_token":"kimi-refreshed","refresh_token":"kimi-ref-refreshed","token_type":"Bearer","expires_in":36000}"#;

const RESPONSES: &str = concat!(
    r#"data: {"type":"response.created","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.5","status":"in_progress","output":[]}}"#,
    "\n\n",
    r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok"}]}}"#,
    "\n\n",
    r#"data: {"type":"response.completed","response":{"id":"up_1","object":"response","created_at":1,"model":"gpt-5.5","status":"completed","output":[{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":1,"output_tokens":1,"total_tokens":2}}}"#,
    "\n\n",
);

pub(in crate::runtime) type Grants = Vec<(&'static str, String, String)>;

/// Loopback token endpoints. Each grant is recorded, takes a gate permit, then answers;
/// `refuse` makes every exchange answer `refusal`, an `invalid_grant` unless a test sets another.
pub(in crate::runtime) struct Tokens {
    pub base: String,
    pub grants: Arc<Mutex<Grants>>,
    pub gate: Arc<Semaphore>,
    pub refuse: Arc<AtomicBool>,
    pub refusal: Arc<Mutex<&'static str>>,
    pub calls: Arc<AtomicUsize>,
    /// The `authorization` of every inference request, in arrival order.
    pub seen: Arc<Mutex<Vec<String>>>,
    /// Each inference answer takes a permit.
    pub answers: Arc<Semaphore>,
    /// The upstream refuses refreshed tokens too.
    pub revoked: Arc<AtomicBool>,
}

type Upstream = (Arc<Mutex<Vec<String>>>, Arc<Semaphore>, Arc<AtomicBool>);

/// An inference route that accepts a refreshed token or a spare one and refuses any other.
fn upstream(
    (seen, answers, revoked): Upstream,
    kind: &'static str,
    reply: &'static str,
) -> axum::routing::MethodRouter {
    axum::routing::post(move |headers: axum::http::HeaderMap| async move {
        let auth = headers.get("authorization").and_then(|v| v.to_str().ok());
        let auth = auth.unwrap_or_default().to_owned();
        seen.lock().unwrap().push(auth.clone());
        answers.acquire().await.unwrap().forget();
        let refreshed = auth.contains("-new-") || auth.ends_with("-refreshed");
        if auth.contains("spare") || refreshed && !revoked.load(Ordering::SeqCst) {
            return (axum::http::StatusCode::OK, [("content-type", kind)], reply);
        }
        let kind = [("content-type", "application/json")];
        (axum::http::StatusCode::UNAUTHORIZED, kind, REFUSAL)
    })
}

impl Tokens {
    pub async fn serve(permits: usize) -> Self {
        let grants = Arc::new(Mutex::new(Vec::new()));
        let gate = Arc::new(Semaphore::new(permits));
        let refuse = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let refusal = Arc::new(Mutex::new(INVALID_GRANT));
        let route = |partition: &'static str, answer: &'static str| {
            let (grants, gate, refuse, calls) = (grants.clone(), gate.clone(), refuse.clone(), calls.clone());
            let refusal = refusal.clone();
            axum::routing::post(move |body: String| async move {
                let json: Value = serde_json::from_str(&body).unwrap_or_default();
                let field = |key: &str| match json[key].as_str() {
                    Some(v) => v.to_owned(),
                    None => url::form_urlencoded::parse(body.as_bytes())
                        .find(|(k, _)| k == key)
                        .map(|(_, v)| v.into_owned())
                        .unwrap_or_default(),
                };
                calls.fetch_add(1, Ordering::SeqCst);
                grants
                    .lock()
                    .unwrap()
                    .push((partition, field("refresh_token"), field("client_id")));
                gate.acquire().await.unwrap().forget();
                if refuse.load(Ordering::SeqCst) {
                    return (axum::http::StatusCode::BAD_REQUEST, *refusal.lock().unwrap());
                }
                (axum::http::StatusCode::OK, answer)
            })
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let answers = Arc::new(Semaphore::new(1000));
        let revoked = Arc::new(AtomicBool::new(false));
        let state = (seen.clone(), answers.clone(), revoked.clone());
        let upstream = |kind, reply| upstream(state.clone(), kind, reply);
        let app = axum::Router::new()
            .route("/v1/messages", upstream("application/json", MESSAGE))
            .route("/responses", upstream("text/event-stream", RESPONSES))
            .route("/coding/v1/chat/completions", upstream("application/json", CHAT))
            .route(
                "/claude/profile",
                axum::routing::get(|| async { r#"{"account":{"uuid":"acct-fake"}}"# }),
            )
            .route("/api/oauth/token", route("kimi", KIMI_TOKENS))
            .route(
                "/oauth/token",
                route(
                    "outer",
                    r#"{"access_token":"outer-access-refreshed","refresh_token":"outer-ref-refreshed","expires_in":864000}"#,
                ),
            )
            .route(
                "/siwc/token",
                route(
                    "siwc",
                    r#"{"access_token":"siwc-access-refreshed","refresh_token":"siwc-ref-refreshed","scope":"openid chatgpt.tokens.use.direct","expires_in":3600}"#,
                ),
            )
            .route(
                "/claude/token",
                route(
                    "claude",
                    r#"{"access_token":"sk-ant-oat-new-fake","refresh_token":"claude-ref-refreshed","expires_in":36000}"#,
                ),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            base,
            grants,
            gate,
            refuse,
            refusal,
            calls,
            seen,
            answers,
            revoked,
        }
    }
}

/// A private SQLite credential backend, a runtime over it and the token endpoints.
pub(in crate::runtime) struct Disk {
    root: PathBuf,
    pub database: Arc<ConfigStore>,
    pub backend: Arc<CredentialDb>,
    pub rt: Arc<Runtime>,
    pub dir: PathBuf,
    pub mock: Tokens,
}

impl Drop for Disk {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Disk {
    pub async fn new(files: &[(&str, &Value)]) -> Self {
        Self::gated(files, 1000).await
    }

    pub async fn gated(files: &[(&str, &Value)], permits: usize) -> Self {
        let mock = Tokens::serve(permits).await;
        let root = std::env::temp_dir().join(format!("cooker-par-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
        let database = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
        let backend = CredentialDb::initialize(database.clone()).unwrap();
        for (name, body) in files {
            backend
                .save(&backend.auth_dir().join(name), body.to_string().as_bytes())
                .unwrap();
        }
        let rt = runtime_over(backend.clone(), &mock.base);
        let dir = backend.auth_dir();
        Self {
            root,
            database,
            backend,
            rt,
            dir,
            mock,
        }
    }

    /// Another runtime over the same documents, with its own refresh coordination.
    pub fn other_process(&self) -> Arc<Runtime> {
        runtime_over(self.backend.clone(), &self.mock.base)
    }

    pub fn save(&self, name: &str, body: &Value) {
        self.backend
            .save(&self.dir.join(name), body.to_string().as_bytes())
            .unwrap();
    }

    /// Takes the current documents into the store, as the file watcher does.
    pub fn reload(&self) {
        let next = self.backend.scan(&self.rt.config()).unwrap();
        self.rt.store.reconcile_scanned(next.credentials, &next.read);
    }

    pub fn current(&self, name: &str) -> Arc<Credential> {
        self.rt.store.get(name).unwrap()
    }

    pub async fn granted(&self) {
        tokio::time::timeout(WAIT, async {
            while self.mock.grants.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("a grant");
    }

    pub fn grants(&self) -> Grants {
        std::mem::take(&mut *self.mock.grants.lock().unwrap())
    }

    /// `fields` of the working file, which the stored credential must agree with.
    pub fn tokens(&self, name: &str, fields: &[&str]) -> Vec<Value> {
        let disk: Value = serde_json::from_slice(&std::fs::read(self.dir.join(name)).unwrap()).unwrap();
        let stored = Value::Object(self.current(name).metadata.clone());
        let pick = |m: &Value| -> Vec<Value> {
            fields
                .iter()
                .map(|f| m.pointer(f).cloned().unwrap_or(Value::Null))
                .collect()
        };
        assert_eq!(pick(&disk), pick(&stored), "file and store differ");
        pick(&disk)
    }
}

pub(in crate::runtime) fn runtime_over(backend: Arc<CredentialDb>, base: &str) -> Arc<Runtime> {
    let mut cfg = Config::parse("access:\n  api-keys: [client-key]\n").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let scanned = backend.scan(&cfg).unwrap();
    let mut rt = crate::testing::runtime_new(cfg, scanned.credentials, backend);
    point_executors(&mut rt, base);
    rt.store.note_loaded(&scanned.read);
    rt
}

/// Sends the runtime's inference and token requests to [`Tokens`] at `base`.
pub(in crate::runtime) fn point_executors(rt: &mut Arc<Runtime>, base: &str) {
    let client = wreq::Client::builder().no_proxy().build().unwrap();
    let codex = CodexOAuth::with_endpoints(client.clone(), &format!("{base}/oauth/token"), "", "")
        .with_siwc_token_url(&format!("{base}/siwc/token"))
        .with_retry_delay(Duration::from_millis(1));
    let claude = ck_provider::oauth::OAuth::with_endpoints(
        client.clone(),
        &format!("{base}/claude/token"),
        &format!("{base}/claude/profile"),
        &format!("{base}/claude/roles"),
    );
    let executors = &mut Arc::get_mut(rt).unwrap().executors;
    executors.codex = CodexExecutor::with_client(client.clone(), codex);
    executors.devices.kimi = KimiExecutor::with_client(client.clone()).with_oauth_host(base);
    executors.claude = ClaudeExecutor::with_client(client, base).with_oauth(claude);
}

pub(in crate::runtime) fn codex_file(outer: (&str, chrono::TimeDelta), siwc: (&str, &str, chrono::TimeDelta)) -> Value {
    let now = chrono::Utc::now();
    json!({
        "type": "codex",
        "access_token": format!("outer-{}", outer.0),
        "refresh_token": format!("outer-ref-{}", outer.0),
        "expired": (now + outer.1).to_rfc3339(),
        "use_siwc": true,
        "siwc": {
            "access_token": format!("siwc-{}", siwc.0),
            "refresh_token": format!("siwc-ref-{}", siwc.0),
            "client_id": siwc.1,
            "device_id": "e61bbe28-07ef-466d-8e5d-a344f94ab305",
            "expired": (now + siwc.2).to_rfc3339(),
        },
    })
}

pub(in crate::runtime) fn claude_file(access: &str, refresh: &str, expires_in: chrono::TimeDelta) -> Value {
    json!({
        "type": "claude",
        "access_token": access,
        "refresh_token": refresh,
        "expired": (chrono::Utc::now() + expires_in).to_rfc3339(),
        "account_uuid": "acct-fake",
        "claude_device_ids": ["b".repeat(64)],
    })
}

/// Old `Runtime::prepare_credential(id, cfg, None)`: a due preparation.
pub(in crate::runtime) async fn prepare(rt: &Runtime, id: &str) -> Result<Arc<Credential>, ExecError> {
    rt.prepare_credential_with(id, &rt.config(), None, false, None, None)
        .await
        .map(RefreshAdmission::credential)
}

/// Old `Runtime::refresh_after_unauthorized` over the forced preparation the background
/// 401 job uses: the replacement of the refused revision, if any.
pub(in crate::runtime) async fn after_401(rt: &Runtime, refused: &Credential) -> Option<Arc<Credential>> {
    rt.prepare_credential_with(
        &refused.id,
        &rt.config(),
        Some(refused.revision),
        false,
        Some(refused),
        None,
    )
    .await
    .ok()
    .map(RefreshAdmission::credential)
    .filter(|c| c.revision != refused.revision)
}

pub(in crate::runtime) async fn joined<T>(job: tokio::task::JoinHandle<T>) -> T {
    tokio::time::timeout(WAIT, job)
        .await
        .expect("the refresh ends")
        .unwrap()
}
