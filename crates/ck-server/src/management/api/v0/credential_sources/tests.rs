use super::*;
use crate::testing::installation_effects::{self, Stage};
use serde_json::Value;
use std::time::Duration;

fn batch_fixture(root: &Path, seed: &[u8]) -> Arc<Management> {
    let config = Arc::new(crate::testing::config_store(&root.join("cooker.db")).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(config.clone()).unwrap();
    db.save(&db.auth_dir().join("probed.json"), seed).unwrap();
    let mut cfg = config.load().unwrap().config;
    cfg.auth_dir = db.auth_dir();
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        Vec::new(),
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        db,
    );
    Management::new(rt, config)
}

/// The probe releases each document lock before the batch commits. A refresh that
/// takes the lock in that window must read the batch's bytes, never the source they
/// replace: its restore waits for the store command the batch still holds.
#[tokio::test]
async fn refresh_locking_after_the_batch_probe_reads_the_batch() {
    let root = std::env::temp_dir().join(format!("cooker-batch-probe-{}", uuid::Uuid::new_v4()));
    let seed = br#"{"type":"claude","access_token":"probe-seed-fixture"}"#;
    let batch = br#"{"type":"claude","access_token":"probe-batch-fixture"}"#;
    let state = batch_fixture(&root, seed);
    let db = state.rt.store().credential_backend();
    let path = db.auth_dir().join("probed.json");

    let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let _parked = installation_effects::once(&db.auth_dir(), Stage::CredentialBatchProbed, move || {
        if parked_tx.send(()).is_ok() {
            let _ = release_rx.recv();
        }
        Ok(())
    });
    let document = CredentialDocument {
        name: "probed.json".into(),
        data: base64::engine::general_purpose::STANDARD.encode(batch),
        if_match: Some(format!("{:x}", Sha256::digest(seed))),
        if_none_match: false,
    };
    let parts: CredentialBatchParts = (vec![(document, path.clone(), batch.to_vec())], Vec::new());
    let (done_tx, committed) = tokio::sync::oneshot::channel();
    std::thread::spawn({
        let state = state.clone();
        move || {
            let done = matches!(credential_batch_attempt(&state, &parts), Ok(BatchAttempt::Done(_)));
            drop(state);
            let _ = done_tx.send(done);
        }
    });
    let (lock, read) = tokio::time::timeout(Duration::from_secs(60), async {
        parked_rx.await.expect("the batch reaches the probe");
        let (locked_tx, locked) = tokio::sync::oneshot::channel();
        let _locked = installation_effects::once(&path, Stage::CredentialReadLocked, move || {
            let _ = locked_tx.send(());
            Ok(())
        });
        let (read_tx, mut reading) = tokio::sync::oneshot::channel();
        // The restore blocks on the owner gate. Keep it off the runtime so even a
        // deadlock cannot stall the timeout or runtime shutdown.
        let handle = tokio::runtime::Handle::current();
        std::thread::spawn({
            let (path, db) = (path.clone(), db.clone());
            move || {
                let shutdown = tokio_util::sync::CancellationToken::new();
                let read = handle.block_on(crate::runtime::credential_store::refresh::read_locked_codex_file(
                    &path, &shutdown, db,
                ));
                let _ = read_tx.send(read);
            }
        });
        locked.await.expect("the refresh takes the probed lock");
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut reading)
                .await
                .is_err(),
            "the read waits for the batch's command"
        );
        release_tx.send(()).expect("the batch waits at the probe");
        let result = reading.await.expect("the refresh returns").unwrap();
        assert!(committed.await.unwrap(), "the batch commits");
        result
    })
    .await
    .expect("the batch and refresh finish");
    assert_eq!(
        Value::Object(read),
        serde_json::from_slice::<Value>(batch).unwrap(),
        "a refresh locking after the probe read the replaced source"
    );
    assert_eq!(db.read(&path).unwrap().unwrap(), batch);
    drop(lock);
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn sixteen_busy_deletion_attempts_leave_the_document_alone() {
    use axum::response::IntoResponse as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = std::env::temp_dir().join(format!("cooker-batch-retry-{}", uuid::Uuid::new_v4()));
    let seed = br#"{"type":"claude","access_token":"retry-seed-fixture"}"#;
    let state = batch_fixture(&root, seed);
    let db = state.rt.store().credential_backend();
    let path = db.auth_dir().join("probed.json");
    let expected = format!("{:x}", Sha256::digest(seed));
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let target = path.clone();
    let refused = retry_busy(&state, move |state| {
        let _held = ck_provider::codex_siwc_bind::lock_file(&target).unwrap();
        count.fetch_add(1, Ordering::Relaxed);
        delete_locked(state, "probed.json", &expected)
    })
    .await
    .unwrap_err();
    assert_eq!(attempts.load(Ordering::Relaxed), 16);
    assert_eq!(refused.into_response().status(), 409);
    assert_eq!(db.read(&path).unwrap().unwrap(), seed);
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}
