use super::*;
use super::{VERTEX_SAVED, save_vertex, sqlite_state};

/// Once a save has the provider's result the credential is stored whatever comes, so a
/// cancellation says that it came too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sign_in_is_past_cancelling_once_its_save_has_begun() {
    let (root, state, db) = sqlite_state("late-cancel");
    let (held_tx, held) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn({
        let state = state.clone();
        move || {
            let _disk = state.disk.lock().unwrap();
            held_tx.send(()).unwrap();
            released.recv().unwrap();
        }
    });
    held.await.unwrap();
    state.oauth.register("late", "vertex");
    let saving = tokio::spawn({
        let state = state.clone();
        async move {
            let outcome = save_vertex(&state, "late").await;
            settle(&state, "late", outcome).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.oauth.saves.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the save begins");
    let cancelled = state.oauth.cancel("late");
    // Its answer is kept until the save has ended, also past the expiry.
    let session = |state: &Management| state.oauth.get("late").map(|(_, error, completed)| (error, completed));
    if let Some(late) = state.oauth.map.lock().unwrap().get_mut("late") {
        late.expires = Instant::now();
    }
    let waiting = session(&state);
    release.send(()).unwrap();
    holder.join().unwrap();
    saving.await.unwrap();
    let stored = db.read(&db.auth_dir().join("vertex.json")).unwrap();
    assert_eq!(stored.as_deref(), Some(VERTEX_SAVED));
    assert!(!cancelled, "a credential is stored after the cancellation");
    assert_eq!(waiting, Some((String::new(), false)));
    assert_eq!(session(&state), Some((String::new(), true)));
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn completed_builtin_login_survives_failures_before_complete_bytes_exist() {
    for phase in ["before-writer", "hydrate"] {
        let (root, state, db) = sqlite_state(phase);
        let path = db.auth_dir().join("codex.json");
        db.save(&path, br#"{"type":"codex","access_token":"R0","opaque":"keep"}"#)
            .unwrap();
        state.publish((*state.rt.config()).clone(), None);
        state.oauth.register("consumed", "codex");
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = attempts.clone();
        let runtime = state.rt.clone();
        // This value represents one completed exchange. Only local rendering
        // is repeated: no upstream effect is inside the held result.
        let outcome = save_if_pending(
            &state,
            "consumed",
            "codex",
            "R2".to_owned(),
            move |dir, token, save| {
                let first = observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
                if !first {
                    let old = runtime.store().get("codex.json").unwrap();
                    assert!(
                        runtime.store().tokens_rejected(&old),
                        "withhold through rendering, not only until owner admission"
                    );
                }
                if first && phase == "before-writer" {
                    return Err("injected pre-render effect failure".into());
                }
                let path = dir.join("codex.json");
                if first && phase == "hydrate" {
                    std::fs::remove_file(&path).unwrap();
                    std::fs::create_dir(&path).unwrap(); // Real hydration I/O fails before writer output.
                }
                save_login(Some(&save), std::slice::from_ref(&path), || {
                    let mut raw: Value =
                        serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?).unwrap();
                    raw["access_token"] = token.into();
                    std::fs::write(&path, serde_json::to_vec(&raw).unwrap()).map_err(|e| e.to_string())?;
                    Ok(path.clone())
                })
            },
            "save failed",
        )
        .await;
        assert!(
            matches!(outcome, Outcome::Failed(_)),
            "{phase}: do not acknowledge unresolved result"
        );
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let old = state.rt.store().get("codex.json").unwrap();
        assert!(
            state.rt.store().tokens_rejected(&old),
            "{phase}: withhold potentially invalidated old credentials"
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&db.read(&path).unwrap().unwrap()).unwrap()["access_token"],
            "R0"
        );
        state.oauth.set_error("consumed", "save failed"); // Reported failure is not cancellation.
        // UI expiry must not expire an already-consumed provider result.
        state.oauth.map.lock().unwrap().get_mut("consumed").unwrap().expires = Instant::now();
        assert!(state.oauth.get("consumed").is_none());
        assert!(
            state.rt.store().tokens_rejected(&old),
            "expiry cannot release the source fence"
        );
        db.admit_work().unwrap();
        let raw: Value = serde_json::from_slice(&db.read(&path).unwrap().unwrap()).unwrap();
        assert_eq!(
            raw["access_token"], "R2",
            "{phase}: original completed result recovered"
        );
        assert_eq!(raw["opaque"], "keep");
        state.publish((*state.rt.config()).clone(), None);
        let adopted = state.rt.store().get("codex.json").unwrap();
        assert_eq!(adopted.str("access_token"), Some("R2"));
        assert!(!state.rt.store().tokens_rejected(&adopted));
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        db.admit_work().unwrap();
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "result finished once"
        );
        drop((state, db));
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_login_results_merge_behind_pending_publication_without_success() {
    let (root, state, db) = sqlite_state("pending-logins");
    let database = state.config_store().clone();
    let blocked = crate::testing::block_publication(database.path().unwrap());
    assert!(
        database
            .import_yaml("server: {port: 8318}\n", "test", "pending")
            .is_err()
    );
    for name in ["a.json", "b.json"] {
        state.oauth.register(name, "codex");
        let outcome = save_if_pending(
            &state,
            name,
            "codex",
            name.to_owned(),
            |dir, name, save| {
                let path = dir.join(&name);
                save_login(Some(&save), std::slice::from_ref(&path), || {
                    crate::store::credential_store::atomic_write(&path,&serde_json::to_vec(&serde_json::json!({
                    "type":"codex","access_token":format!("grant-{name}"),"refresh_token":format!("refresh-{name}")
                })).unwrap())?;
                    Ok(path.clone())
                })
            },
            "save pending",
        )
        .await;
        assert!(
            matches!(outcome, Outcome::Failed(_)),
            "preservation is not save success"
        );
    }
    let ordinary = db.auth_dir().join("ordinary.json");
    assert!(
        db.save(&ordinary, br#"{"type":"codex","access_token":"manual"}"#)
            .is_err()
    );
    assert!(db.documents().unwrap().is_empty(), "accepted memory is still old");
    drop(blocked);
    db.admit_work().unwrap();
    let docs = db.documents().unwrap();
    assert_eq!(
        docs.len(),
        2,
        "both completed initial results survive, not the refused ordinary save"
    );
    for (path, bytes) in docs {
        let document: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            document["refresh_token"],
            format!("refresh-{}", path.file_name().unwrap().to_str().unwrap())
        );
    }
    drop((state, db, database));
    std::fs::remove_dir_all(root).unwrap();
}
