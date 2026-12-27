use super::save::save_xai_login;
use super::start::{start_claude, start_codex};
use super::*;
use ck_provider::login_store::{LoginSave, save_login};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

mod rejected;
mod retained;
mod shutdown;

fn sqlite_state(
    label: &str,
) -> (
    PathBuf,
    Arc<Management>,
    Arc<crate::store::credential_store::CredentialDb>,
) {
    sqlite_state_with(label, Default::default())
}

fn sqlite_state_with(
    label: &str,
    options: super::super::Options,
) -> (
    PathBuf,
    Arc<Management>,
    Arc<crate::store::credential_store::CredentialDb>,
) {
    let root = std::env::temp_dir().join(format!("oauth-{label}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let config = Arc::new(crate::testing::config_store(&root.join("config.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(config.clone()).unwrap();
    let mut cfg = config.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        Vec::new(),
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        db.clone(),
    );
    (root, Management::with_options(rt, config, options), db)
}

/// Saves a Vertex login result for `sid` through the login save worker.
async fn save_vertex(state: &Arc<Management>, sid: &str) -> Outcome {
    save_if_pending(
        state,
        sid,
        "vertex",
        (),
        |dir, (), save| {
            let path = dir.join("vertex.json");
            save_login(Some(&save), std::slice::from_ref(&path), || {
                std::fs::write(&path, VERTEX_SAVED).map_err(|error| error.to_string())?;
                Ok(path.clone())
            })
        },
        "save failed",
    )
    .await
}

const VERTEX_SAVED: &[u8] = br#"{"type":"vertex","prefix":"saved"}"#;

/// Fires once when the login save finds `path`'s lock held and is about to wait for it.
fn busy_signal(
    path: &std::path::Path,
) -> (
    crate::testing::installation_effects::Guard,
    tokio::sync::oneshot::Receiver<()>,
) {
    use crate::testing::installation_effects::{self, Stage};
    let (busy_tx, busy_rx) = tokio::sync::oneshot::channel();
    let guard = installation_effects::once(path, Stage::LoginRepairBusy, move || {
        let _ = busy_tx.send(());
        Ok(())
    });
    (guard, busy_rx)
}

/// Bounds only a regression's failure; a correct wait ends well before it.
const BOUNDED: Duration = Duration::from_secs(10);

/// Cache repair rewrites every document, so a login save waits while a refresh holds
/// any document's lock, not only its destination's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_save_waits_for_a_lock_on_an_unrelated_document() {
    let (root, state, db) = sqlite_state("unrelated-lock");
    let other = db.auth_dir().join("other.json");
    let before = br#"{"type":"claude","access_token":"unrelated-fixture"}"#;
    db.save(&other, before).unwrap();
    let document = ck_provider::codex_siwc_bind::lock_file(&other).unwrap();
    let (first, busy) = busy_signal(&other);
    state.oauth.register("unrelated-lock", "vertex");
    let saving = tokio::spawn({
        let state = state.clone();
        async move { save_vertex(&state, "unrelated-lock").await }
    });
    tokio::time::timeout(BOUNDED, busy)
        .await
        .expect("the login save found the unrelated lock held")
        .unwrap();
    assert!(
        !saving.is_finished(),
        "the login save repaired the cache under a held lock"
    );
    drop(first);
    let (_again, mut again) = busy_signal(&other);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        again.try_recv().is_err(),
        "the login save probed again without waiting for the held lock"
    );
    drop(document);
    let outcome = tokio::time::timeout(BOUNDED, saving)
        .await
        .expect("the login save waits for the released lock")
        .unwrap();
    assert!(matches!(outcome, Outcome::Saved(_)));
    let path = db.auth_dir().join("vertex.json");
    assert_eq!(db.read(&path).unwrap().unwrap(), VERTEX_SAVED);
    assert_eq!(std::fs::read(&path).unwrap(), VERTEX_SAVED, "the cache was repaired");
    assert_eq!(std::fs::read(&other).unwrap(), before);
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

/// The login result commits at admission, before the cache repair. Locks that keep
/// changing hands therefore delay the repair but never fail a login whose credential
/// is already stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_save_repairs_after_any_number_of_busy_documents() {
    let (root, state, db) = sqlite_state("busy-handoff");
    let documents: Vec<_> = (0..17)
        .map(|i| {
            let data = format!(r#"{{"type":"claude","access_token":"busy-fixture-{i:02}"}}"#);
            (db.auth_dir().join(format!("busy-{i:02}.json")), data.into_bytes())
        })
        .collect();
    db.command().unwrap().save_documents(&documents).unwrap();
    // The repair probes documents in name order, so each wait meets the next lock.
    let held: Vec<_> = documents
        .iter()
        .map(|(path, _)| {
            (
                ck_provider::codex_siwc_bind::lock_file(path).unwrap(),
                busy_signal(path),
            )
        })
        .collect();
    state.oauth.register("busy-handoff", "vertex");
    let saving = tokio::spawn({
        let state = state.clone();
        async move { save_vertex(&state, "busy-handoff").await }
    });
    for (document, (guard, busy)) in held {
        tokio::time::timeout(BOUNDED, busy)
            .await
            .expect("the login save waits for each held lock in turn")
            .unwrap();
        drop(document);
        drop(guard);
    }
    let outcome = tokio::time::timeout(BOUNDED, saving).await.unwrap().unwrap();
    assert!(matches!(outcome, Outcome::Saved(_)));
    assert_eq!(
        db.read(&db.auth_dir().join("vertex.json")).unwrap().unwrap(),
        VERTEX_SAVED
    );
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

/// Shutdown joins login workers, so a save waiting for a refresh's lock must stop
/// waiting. The credential committed at admission stays; the next start's
/// `CredentialDb::initialize` restores every cache file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_stops_a_login_save_waiting_for_a_document_lock() {
    let (root, state, db) = sqlite_state("shutdown-busy");
    let other = db.auth_dir().join("other.json");
    db.save(&other, br#"{"type":"claude","access_token":"shutdown-fixture"}"#)
        .unwrap();
    let document = ck_provider::codex_siwc_bind::lock_file(&other).unwrap();
    let (_busy, busy) = busy_signal(&other);
    state.oauth.register("shutdown-busy", "vertex");
    let worker = state.clone();
    spawn_login(&state, "shutdown-busy", "vertex", None, async move {
        let outcome = save_vertex(&worker, "shutdown-busy").await;
        settle(&worker, "shutdown-busy", outcome).await;
    });
    tokio::time::timeout(BOUNDED, busy)
        .await
        .expect("the login save found the lock held")
        .unwrap();
    tokio::time::timeout(BOUNDED, state.shutdown())
        .await
        .expect("shutdown waited for a login save blocked on a document lock");
    assert_eq!(
        db.read(&db.auth_dir().join("vertex.json")).unwrap().unwrap(),
        VERTEX_SAVED
    );
    assert!(
        state.oauth.get("shutdown-busy").unwrap().2,
        "the stored login reported success"
    );
    drop(document);
    state.rt.begin_credential_shutdown();
    state.rt.codex_refreshes.tasks.close();
    state.rt.codex_refreshes.tasks.wait().await;
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

/// Marks the re-executed test process that runs under a lowered descriptor limit.
#[cfg(unix)]
const LOW_NOFILE_CHILD: &str = "CK_OAUTH_LOW_NOFILE_CHILD";

/// A login save must not hold a descriptor per stored document: the child lowers only
/// its own soft `RLIMIT_NOFILE` before any runtime exists, so the parent and other
/// tests keep theirs.
#[cfg(unix)]
#[test]
fn login_save_beside_2000_documents_fits_a_1024_descriptor_limit() {
    const NAME: &str = "management::api::oauth::tests::login_save_beside_2000_documents_fits_a_1024_descriptor_limit";
    if std::env::var_os(LOW_NOFILE_CHILD).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(LOW_NOFILE_CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "low-descriptor child failed ({}):\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
            output.status
        );
        return;
    }
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit and setrlimit only read and write the given struct.
    assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) }, 0);
    assert!(limit.rlim_max >= 1024, "hard descriptor limit below 1024");
    limit.rlim_cur = 1024;
    assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (root, state, db) = sqlite_state("low-nofile");
            let documents: Vec<_> = (0..2000)
                .map(|i| {
                    let data = format!(r#"{{"type":"claude","access_token":"low-nofile-fixture-{i:04}"}}"#);
                    (db.auth_dir().join(format!("low-nofile-{i:04}.json")), data.into_bytes())
                })
                .collect();
            db.command().unwrap().save_documents(&documents).unwrap();
            state.oauth.register("low-nofile", "vertex");
            let outcome = save_if_pending(
                &state,
                "low-nofile",
                "vertex",
                (),
                |dir, (), save| {
                    let path = dir.join("vertex.json");
                    save_login(Some(&save), std::slice::from_ref(&path), || {
                        std::fs::write(&path, br#"{"type":"vertex","prefix":"saved"}"#)
                            .map_err(|error| error.to_string())?;
                        Ok(path.clone())
                    })
                },
                "save failed",
            )
            .await;
            assert!(matches!(outcome, Outcome::Saved(_)));
            let path = db.auth_dir().join("vertex.json");
            let saved = br#"{"type":"vertex","prefix":"saved"}"#;
            assert_eq!(db.read(&path).unwrap().unwrap(), saved);
            assert_eq!(std::fs::read(&path).unwrap(), saved);
            assert_eq!(db.documents().unwrap().len(), 2001);
            drop(state);
            drop(db);
            std::fs::remove_dir_all(root).unwrap();
        });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_provider_save_waits_for_document_before_taking_disk() {
    let (root, state, db) = sqlite_state("provider-lock-order");
    let path = db.auth_dir().join("vertex.json");
    db.save(&path, br#"{"type":"vertex","prefix":"before"}"#).unwrap();
    let document = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
    state.oauth.register("lock-order", "vertex");
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let started_tx = Arc::new(Mutex::new(Some(started_tx)));
    let saving = tokio::spawn({
        let state = state.clone();
        async move {
            save_if_pending(
                &state,
                "lock-order",
                "vertex",
                (),
                move |dir, (), save| {
                    let path = dir.join("vertex.json");
                    if let Some(started) = started_tx.lock().unwrap().take() {
                        started.send(()).unwrap();
                    }
                    save_login(Some(&save), std::slice::from_ref(&path), || {
                        std::fs::write(&path, br#"{"type":"vertex","prefix":"saved"}"#)
                            .map_err(|error| error.to_string())?;
                        Ok(path.clone())
                    })
                },
                "save failed",
            )
            .await
        }
    });
    started_rx.await.unwrap();
    let (released_tx, released_rx) = tokio::sync::oneshot::channel();
    let disk = tokio::task::spawn_blocking({
        let state = state.clone();
        move || {
            drop(state.disk.lock().unwrap_or_else(PoisonError::into_inner));
            released_tx.send(()).unwrap();
        }
    });
    // The channel proves disk was acquired and released while the document is
    // still locked. The timeout only bounds a lock-order regression's failure.
    let released = tokio::time::timeout(Duration::from_secs(5), released_rx).await;
    drop(document);
    released.expect("document lock wait held management disk").unwrap();
    disk.await.unwrap();
    assert!(matches!(saving.await.unwrap(), Outcome::Saved(_)));
    let saved = br#"{"type":"vertex","prefix":"saved"}"#;
    assert_eq!(db.read(&path).unwrap().unwrap(), saved);
    assert_eq!(std::fs::read(&path).unwrap(), saved);
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn a_copilot_sign_in_stays_pending_as_long_as_its_code() {
    let device = || async {
        axum::Json(
            serde_json::json!({"device_code": "fake-device-code", "user_code": "FAKE-CODE",
            "verification_uri": "https://github.com/login/device", "expires_in": 3600, "interval": 600}),
        )
    };
    let app = axum::Router::new().route("/login/device/code", axum::routing::post(device));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let options = super::super::Options {
        login_base: Some(format!("http://{}", listener.local_addr().unwrap())),
        ..Default::default()
    };
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (root, state, db) = sqlite_state_with("copilot-lifetime", options);
    assert!(start(state.clone(), "copilot", None, false).await.is_ok());
    let sid = state.oauth.lock().keys().next().unwrap().clone();
    let polled_until = Instant::now() + Duration::from_secs(3600);
    assert!(state.oauth.lock()[&sid].expires > polled_until);
    assert!(state.oauth.cancel(&sid));
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}
