use super::*;

use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use ck_data_control::select::{Failure, Outcome};
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::{CodexOAuth, REFRESH_LEAD};
use ck_provider::exec::FailureScope;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::runtime::credential_store::stall_next_write;
use crate::store::credential_store::CredentialDb;

const OLD_TOKEN: &str = "fixture-refresh-old";
const NEXT_TOKEN: &str = "fixture-refresh-next";
const WAIT: Duration = Duration::from_secs(12);

struct PrivateDir(PathBuf);

impl PrivateDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("cooker-refresh-{}", uuid::Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}

impl Drop for PrivateDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Grant {
    matched: bool,
    release: oneshot::Sender<()>,
}

struct MockGrants {
    endpoint: String,
    attempts: mpsc::UnboundedReceiver<Grant>,
    server: tokio::task::JoinHandle<()>,
}

impl MockGrants {
    async fn new(expected: &'static str) -> Self {
        let (tx, attempts) = mpsc::unbounded_channel();
        let route = axum::routing::post(move |body: String| {
            let tx = tx.clone();
            async move {
                let matched = body
                    .split('&')
                    .any(|pair| pair.strip_prefix("refresh_token=") == Some(expected));
                let matched = matched
                    || serde_json::from_str::<Value>(&body)
                        .ok()
                        .is_some_and(|body| body["refresh_token"].as_str() == Some(expected));
                let (release, held) = oneshot::channel();
                let _ = tx.send(Grant { matched, release });
                let _ = held.await;
                axum::Json(json!({
                    "access_token": "fixture-access-next",
                    "refresh_token": NEXT_TOKEN,
                    "expires_in": 864000,
                }))
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/grant", listener.local_addr().unwrap());
        let router = axum::Router::new().route("/grant", route);
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            endpoint,
            attempts,
            server,
        }
    }

    async fn receive(&mut self) -> Grant {
        let grant = tokio::time::timeout(WAIT, self.attempts.recv())
            .await
            .expect("no loopback grant")
            .unwrap();
        assert!(grant.matched, "unexpected synthetic grant identity");
        grant
    }

    fn quiet(&mut self) {
        assert!(
            matches!(self.attempts.try_recv(), Err(mpsc::error::TryRecvError::Empty)),
            "unexpected grant"
        );
    }
}

impl Drop for MockGrants {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn codex(token: &str, until_due: chrono::TimeDelta) -> Value {
    json!({
        "type": "codex",
        "access_token": format!("{token}-access"),
        "refresh_token": token,
        "expired": (chrono::Utc::now() + REFRESH_LEAD + until_due).to_rfc3339(),
        "proxy_url": "direct",
    })
}

fn seed(backend: &CredentialDb, id: &str, document: Value) {
    backend
        .save(&backend.auth_dir().join(id), &serde_json::to_vec(&document).unwrap())
        .unwrap();
}

fn make_runtime(cfg: Config, backend: Arc<CredentialDb>, endpoint: &str) -> Arc<Runtime> {
    let scanned = backend.scan(&cfg).unwrap();
    let mut rt = crate::testing::runtime_new(cfg, scanned.credentials, backend);
    let client = wreq::Client::builder().no_proxy().build().unwrap();
    let codex_oauth =
        CodexOAuth::with_endpoints(client.clone(), endpoint, endpoint, endpoint).with_siwc_token_url(endpoint);
    let claude_oauth = ck_provider::oauth::OAuth::with_endpoints(client.clone(), endpoint, endpoint, endpoint);
    let exec = &mut Arc::get_mut(&mut rt).unwrap().executors;
    exec.codex = CodexExecutor::with_client(client.clone(), codex_oauth);
    exec.claude = ck_provider::claude::ClaudeExecutor::with_client(client, endpoint).with_oauth(claude_oauth);
    rt.store.note_loaded(&scanned.read);
    rt
}

fn fixture(
    root: &Path,
    docs: impl IntoIterator<Item = (&'static str, Value)>,
    endpoint: &str,
) -> (Arc<Runtime>, Arc<CredentialDb>) {
    let config = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    let backend = CredentialDb::initialize(config).unwrap();
    let mut cfg = Config::parse("oauth: {auth-auto-refresh-workers: 1}").unwrap();
    cfg.auth_dir = backend.auth_dir();
    for (id, document) in docs {
        seed(&backend, id, document);
    }
    (make_runtime(cfg, backend.clone(), endpoint), backend)
}

fn mark_unauthorized(rt: &Runtime, credential: &Arc<Credential>, cooldown: bool) {
    rt.store.record_result(
        credential,
        &Outcome::Failure(Failure {
            go_status: 401,
            action: ck_quota::upstream::Action {
                cooldown,
                ..Default::default()
            },
            ..Default::default()
        }),
        || {},
    );
}

fn reconcile(rt: &Runtime, backend: &CredentialDb) {
    let next = backend.scan(&rt.config()).unwrap();
    assert!(rt.store.reconcile_scanned(next.credentials, &next.read).is_empty());
}

async fn settle(rt: Arc<Runtime>) {
    tokio::time::timeout(WAIT, rt.finish_shutdown())
        .await
        .expect("refresh shutdown did not settle")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nondue_credential_wakes_at_its_deadline_without_an_event() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let (rt, _) = fixture(
        &root.0,
        [("deadline.json", codex(OLD_TOKEN, chrono::TimeDelta::seconds(4)))],
        &mock.endpoint,
    );
    let (jobs, wake) = scan(&rt, &rt.config());
    assert!(
        jobs.is_empty() && wake.is_some(),
        "initial scan must plan a future wake, not grant work"
    );
    rt.start_auto_refresh();
    mock.quiet();
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn qualifying_codex_cooldown_401_refreshes_a_nondue_credential() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let mut nondue = codex(OLD_TOKEN, chrono::TimeDelta::days(3));
    nondue["siwc"] = json!({
        "access_token": "fixture-siwc-access",
        "refresh_token": "fixture-siwc-refresh",
        "client_id": "fixture-siwc-client",
        "expired": (chrono::Utc::now() + chrono::TimeDelta::days(3)).to_rfc3339(),
    });
    let (rt, _) = fixture(&root.0, [("unauthorized.json", nondue)], &mock.endpoint);
    let current = rt.store.get("unauthorized.json").unwrap();
    mark_unauthorized(&rt, &current, false);
    assert!(
        scan(&rt, &rt.config()).0.is_empty(),
        "a 401 without cooldown must not reserve work"
    );
    rt.start_auto_refresh();
    mark_unauthorized(&rt, &current, true);
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_old_revision_sends_no_grant_and_preserves_replacement_401() {
    assert_queued_replacement_is_untouched(RefreshTrigger::Unauthorized).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_due_revision_cannot_spend_a_same_id_replacement() {
    assert_queued_replacement_is_untouched(RefreshTrigger::Due).await;
}

async fn assert_queued_replacement_is_untouched(trigger: RefreshTrigger) {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(NEXT_TOKEN).await;
    let until_due = match trigger {
        RefreshTrigger::Due => -chrono::TimeDelta::days(1),
        RefreshTrigger::Unauthorized => chrono::TimeDelta::days(3),
    };
    let (rt, backend) = fixture(&root.0, [("same.json", codex(OLD_TOKEN, until_due))], &mock.endpoint);
    let old = rt.store.get("same.json").unwrap();
    let gate = rt.store.prepare_lock(&old.id).lock_owned().await;
    if trigger == RefreshTrigger::Unauthorized {
        mark_unauthorized(&rt, &old, true);
    }
    let (mut jobs, _) = scan(&rt, &rt.config());
    assert_eq!(jobs.len(), 1);
    seed(&backend, &old.id, codex(NEXT_TOKEN, until_due));
    reconcile(&rt, &backend);
    let replacement = rt.store.get(&old.id).unwrap();
    assert_ne!(replacement.revision, old.revision);
    mark_unauthorized(&rt, &replacement, true);
    drop(gate);
    tokio::time::timeout(WAIT, jobs.pop().unwrap())
        .await
        .expect("old job sent a grant")
        .unwrap();
    mock.quiet();
    assert_eq!(
        rt.store.unauthorized().pending.get(&old.id).unwrap().0,
        replacement.revision
    );
    rt.start_auto_refresh();
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_recovery_at_document_lock_spends_no_queued_codex_grant() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(NEXT_TOKEN).await;
    let (rt, backend) = fixture(
        &root.0,
        [("recovered.json", codex(OLD_TOKEN, -chrono::TimeDelta::days(1)))],
        &mock.endpoint,
    );
    let old = rt.store.get("recovered.json").unwrap();
    let path = backend.auth_dir().join(&old.id);
    let lock = rt.lock_codex_file(&path).await.unwrap();
    let (mut jobs, _) = scan(&rt, &rt.config());
    assert_eq!(jobs.len(), 1);
    crate::runtime::credential_store::refresh::lock_waited(&path).await;
    seed(&backend, &old.id, codex(NEXT_TOKEN, -chrono::TimeDelta::days(1)));
    assert_eq!(
        rt.store.get(&old.id).unwrap().revision,
        old.revision,
        "only durable authority was replaced"
    );
    drop(lock);
    tokio::time::timeout(WAIT, jobs.pop().unwrap())
        .await
        .expect("queued wake spent a recovered grant")
        .unwrap();
    mock.quiet();
    assert_ne!(rt.store.get(&old.id).unwrap().revision, old.revision);
    rt.start_auto_refresh();
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn canonical_recovery_at_document_lock_spends_no_queued_claude_grant() {
    fn expired(token: &str) -> Value {
        json!({
            "type": "claude",
            "access_token": "sk-ant-oat-fixture",
            "refresh_token": token,
            "expired": "2020-01-01T00:00:00Z",
            "account_uuid": "fixture",
            "claude_device_ids": ["b".repeat(64)],
            "proxy_url": "direct",
        })
    }
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(NEXT_TOKEN).await;
    let (rt, backend) = fixture(&root.0, [("claude.json", expired(OLD_TOKEN))], &mock.endpoint);
    let old = rt.store.get("claude.json").unwrap();
    let path = backend.auth_dir().join(&old.id);
    let lock = rt.lock_codex_file(&path).await.unwrap();
    let (mut jobs, _) = scan(&rt, &rt.config());
    assert_eq!(jobs.len(), 1);
    seed(&backend, &old.id, expired(NEXT_TOKEN));
    drop(lock);
    tokio::time::timeout(WAIT, jobs.pop().unwrap())
        .await
        .expect("queued wake spent a recovered grant")
        .unwrap();
    mock.quiet();
    assert_ne!(rt.store.get(&old.id).unwrap().revision, old.revision);
    rt.start_auto_refresh();
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_static_disabled_and_permanently_refused_stay_quiet_until_enabled() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let due = codex(OLD_TOKEN, -chrono::TimeDelta::days(1));
    let mut disabled = due.clone();
    disabled["disabled"] = true.into();
    let (rt, backend) = fixture(
        &root.0,
        [
            ("static.json", json!({"type": "codex", "api_key": "fixture-static"})),
            ("disabled.json", disabled),
            ("refused.json", codex("fixture-refused", -chrono::TimeDelta::days(1))),
        ],
        &mock.endpoint,
    );
    let (refused, registered) = rt.store.get_registered("refused.json").unwrap();
    let error = ExecError::local(400, FailureScope::Credential, r#"{"error":"invalid_grant"}"#);
    assert!(rt.store.reject_refused(&refused, registered.registration, &error));
    let (jobs, wake) = scan(&rt, &rt.config());
    assert!(jobs.is_empty() && wake.is_none());
    rt.start_auto_refresh();
    seed(&backend, "disabled.json", due);
    reconcile(&rt, &backend);
    mock.receive().await.release.send(()).unwrap();
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_bound_yields_permit_but_keeps_the_revision_reserved() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let (rt, _) = fixture(
        &root.0,
        [
            ("first.json", codex(OLD_TOKEN, -chrono::TimeDelta::days(1))),
            ("second.json", codex(OLD_TOKEN, -chrono::TimeDelta::days(1))),
        ],
        &mock.endpoint,
    );
    // The OAuth client's own single-flight combines identical refresh inputs; use
    // different inputs so a second exchange observes the semaphore independently.
    let (rt, backend) = (rt.clone(), rt.store.credential_backend());
    seed(&backend, "second.json", codex(NEXT_TOKEN, -chrono::TimeDelta::days(1)));
    reconcile(&rt, &backend);
    let (jobs, _) = scan(&rt, &rt.config());
    assert_eq!(jobs.len(), 2);
    let first = tokio::time::timeout(WAIT, mock.attempts.recv()).await.unwrap().unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(150), mock.attempts.recv())
            .await
            .is_err(),
        "worker limit did not queue the other grant"
    );
    let second = tokio::time::timeout(WAIT, mock.attempts.recv())
        .await
        .expect("worker never yielded its permit")
        .unwrap();
    assert_ne!(first.matched, second.matched);
    assert!(
        scan(&rt, &rt.config()).0.is_empty(),
        "worker yield must not release either in-flight reservation"
    );
    first.release.send(()).unwrap();
    second.release.send(()).unwrap();
    for job in jobs {
        tokio::time::timeout(WAIT, job).await.unwrap().unwrap();
    }
    settle(rt).await;
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scanner_replacement_and_stop_settle_a_grant_before_clean_process_reuse() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let (rt, backend) = fixture(
        &root.0,
        [("durable.json", codex(OLD_TOKEN, -chrono::TimeDelta::days(1)))],
        &mock.endpoint,
    );
    let path = backend.auth_dir().join("durable.json");
    let (at_save, release_save) = stall_next_write(&path);
    rt.start_auto_refresh();
    let grant = mock.receive().await;
    let previous = rt.proactive_refresh.scanner.lock().unwrap().as_ref().unwrap().clone();
    rt.start_auto_refresh();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !previous.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the replaced scanner remained alive");
    assert!(
        scan(&rt, &rt.config()).0.is_empty(),
        "replacement scanner duplicated reserved work"
    );
    rt.begin_credential_shutdown();
    rt.start_auto_refresh();
    assert!(
        rt.proactive_refresh.scanner.lock().unwrap().is_none(),
        "listener stop must close scanner admission"
    );
    let mut shutdown = tokio::spawn(settle(rt));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut shutdown)
            .await
            .is_err(),
        "shutdown returned while a grant was in flight"
    );
    grant.release.send(()).unwrap();
    tokio::task::spawn_blocking(move || at_save.recv_timeout(WAIT))
        .await
        .unwrap()
        .expect("grant did not reach persistence after listener stop");
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut shutdown)
            .await
            .is_err(),
        "shutdown returned before the owned grant saved"
    );
    release_save.send(()).unwrap();
    tokio::time::timeout(WAIT, shutdown).await.unwrap().unwrap();
    mock.quiet();
    drop(backend);

    let clean = PrivateDir::new();
    let published = clean.0.join("only.db");
    std::fs::copy(root.0.join("cooker.db"), &published).unwrap();
    drop(root);
    assert!(!path.exists(), "the original materialized credential must be gone");
    run_clean_process(&published).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_obtained_codex_grant_adopts_its_partition_after_other_partition_changes() {
    let root = PrivateDir::new();
    let mut mock = MockGrants::new(OLD_TOKEN).await;
    let mut original = codex(OLD_TOKEN, -chrono::TimeDelta::days(1));
    original["siwc"] = json!({ "access_token": "fixture-siwc-old" });
    let (rt, backend) = fixture(&root.0, [("partition.json", original.clone())], &mock.endpoint);
    let (mut jobs, _) = scan(&rt, &rt.config());
    assert_eq!(jobs.len(), 1);
    let grant = mock.receive().await;

    // Inject an authoritative split-partition change after the outer grant started,
    // independently of the scanner and the refresher's frozen before-image.
    original["siwc"]["access_token"] = "fixture-siwc-other".into();
    seed(&backend, "partition.json", original);
    reconcile(&rt, &backend);
    grant.release.send(()).unwrap();
    tokio::time::timeout(WAIT, jobs.pop().unwrap()).await.unwrap().unwrap();
    let current = rt.store.get("partition.json").unwrap();
    let path = backend.auth_dir().join(&current.id);
    let published: Value = serde_json::from_slice(&backend.read(&path).unwrap().unwrap()).unwrap();
    assert!(current.str("refresh_token") == Some(NEXT_TOKEN));
    assert!(published["refresh_token"].as_str() == Some(NEXT_TOKEN));
    assert!(published["siwc"]["access_token"].as_str() == Some("fixture-siwc-other"));
    settle(rt).await;
    mock.quiet();
}

const CHILD_DATABASE: &str = "COOKER_REFRESH_TEST_PUBLISHED_DATABASE";

async fn run_clean_process(database: &Path) {
    let mut mock = MockGrants::new(NEXT_TOKEN).await;
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::proactive_refresh::tests::clean_process_uses_the_published_rotation",
        ])
        .env(CHILD_DATABASE, database)
        .env("COOKER_REFRESH_TEST_ENDPOINT", &mock.endpoint)
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    mock.receive().await.release.send(()).unwrap();
    assert!(
        tokio::time::timeout(WAIT, child.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    mock.quiet();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn clean_process_uses_the_published_rotation() {
    let Some(db) = std::env::var_os(CHILD_DATABASE) else {
        return;
    };
    let endpoint = std::env::var("COOKER_REFRESH_TEST_ENDPOINT").unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    let store = Arc::new(crate::testing::existing_config_store(Path::new(&db)).unwrap());
    let backend = CredentialDb::initialize(store).unwrap();
    let mut cfg = Config::parse("").unwrap();
    cfg.auth_dir = backend.auth_dir();
    let rt = make_runtime(cfg, backend, &endpoint);
    let credential = rt.store.get("durable.json").unwrap();
    assert!(
        credential.str("access_token") == Some("fixture-access-next"),
        "clean process did not load rotated access"
    );
    // An intentional fresh-process control uses the persisted refresh token on the wire.
    rt.refresh_credential(&credential.id)
        .await
        .map_err(|_| "clean process grant failed")
        .unwrap();
    settle(rt).await;
}

/// An `invalid_grant` whose cause we do not know, though its words come near a known
/// sentence, is not recorded: the scheduler tries it again after the invalid_grant backoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_invalid_grant_of_unknown_cause_waits_the_backoff() {
    use crate::runtime::par_refresh_harness::{Disk, claude_file};

    let id = "claude.json";
    let document = claude_file("sk-ant-oat-old-fake", "claude-ref-A", -chrono::TimeDelta::minutes(1));
    let f = Disk::gated(&[(id, &document)], 1000).await;
    f.mock.refuse.store(true, std::sync::atomic::Ordering::SeqCst);
    *f.mock.refusal.lock().unwrap() =
        r#"{"error":"invalid_grant","error_description":"Refresh token check failed: certificate expired"}"#;
    let (credential, registered) = f.rt.store.get_registered(id).unwrap();
    let identity = QueuedRefresh {
        revision: credential.revision,
        registered,
        trigger: RefreshTrigger::Due,
    };
    let started = Instant::now();
    f.rt.start_auto_refresh();
    // Known only once the job has ended.
    let next = tokio::time::timeout(WAIT, async {
        loop {
            let next = f.rt.proactive_refresh.state.lock().unwrap().retry_at(id, identity);
            if let Some(next) = next {
                break next;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no scheduled refresh");
    assert!(next >= started + Duration::from_secs(60), "sooner than the backoff");
    assert!(
        next < started + Duration::from_secs(300),
        "not the invalid_grant backoff"
    );
    assert!(!f.rt.store.tokens_rejected(&f.current(id)));
    settle(f.rt.clone()).await;
}
