use super::*;
use super::{sqlite_state, sqlite_state_with};

/// The login client has no request timeout, so only the shutdown's limit ends the wait
/// for a token endpoint that accepted the exchange and has not answered. Tokens it
/// sends after shutdown returned are not stored.
#[tokio::test]
async fn shutdown_leaves_a_login_whose_token_endpoint_has_not_answered() {
    use crate::net::listener::CLOSE_WITHIN;
    use base64::Engine as _;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let endpoint = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (settled, mut finished) = tokio::sync::mpsc::unbounded_channel();
    let options = super::super::super::Options {
        login_base: Some(format!("http://{}", endpoint.local_addr().unwrap())),
        login_settled: Some(settled),
        ..Default::default()
    };
    let (root, state, db) = sqlite_state_with("shutdown-hung-exchange", options);
    assert!(start_codex(state.clone(), false).await.is_ok());
    let sid = state.oauth.lock().keys().next().unwrap().clone();
    state.oauth.deliver("codex", &sid, "test-code", "");
    let (mut exchange, _) = endpoint.accept().await.unwrap();

    let limit = Duration::from_secs(30);
    tokio::time::pause();
    let signalled = tokio::time::Instant::now();
    state.rt.cut_responses_after(limit);
    // Half the limit is over before its timer first runs: it still counts from the signal.
    tokio::time::advance(limit / 2).await;
    tokio::time::timeout(limit * 2, state.shutdown())
        .await
        .expect("shutdown returns after the limit");
    let waited = signalled.elapsed();
    assert!(
        (limit + CLOSE_WITHIN..limit + CLOSE_WITHIN * 2).contains(&waited),
        "{waited:?}"
    );

    tokio::time::resume();
    assert!(exchange.read(&mut [0; 4096]).await.unwrap() > 0);
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"email":"late@example.com"}"#);
    let body = format!(
        r#"{{"access_token":"late-at","refresh_token":"late-rt","id_token":"e30.{claims}.sig","expires_in":3600}}"#
    );
    let answer = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    exchange.write_all(answer.as_bytes()).await.unwrap();
    let worker = tokio::time::timeout(BOUNDED, finished.recv()).await;
    assert_eq!(worker.expect("the worker got the answer"), Some(sid.clone()));
    db.admit_work().unwrap();
    assert!(db.documents().unwrap().is_empty(), "stored after shutdown");
    assert!(state.oauth.get(&sid).is_none());
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_waits_for_a_login_save_that_started_before_the_limit() {
    use futures_util::FutureExt as _;
    let (root, state, db) = sqlite_state("shutdown-slow-save");
    state.oauth.register("slow-save", "vertex");
    let (entered, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let (publishing, published) = tokio::sync::oneshot::channel();
    let (publish, may_publish) = std::sync::mpsc::channel::<()>();
    let worker = state.clone();
    spawn_login(&state, "slow-save", "vertex", None, async move {
        let write = move |dir: PathBuf, (), save: LoginSave| {
            let _ = entered.send(());
            let _ = released.lock().unwrap().recv();
            let path = dir.join("vertex.json");
            save_login(Some(&save), std::slice::from_ref(&path), || {
                std::fs::write(&path, VERTEX_SAVED).map_err(|error| error.to_string())
            })?;
            Ok(path)
        };
        let outcome = save_if_pending(&worker, "slow-save", "vertex", (), write, "save failed").await;
        // Publication takes `disk`: while it is held here, the written save is not published.
        let (locked, held) = std::sync::mpsc::channel();
        let holder = worker.clone();
        std::thread::spawn(move || {
            let _disk = holder.disk.lock().unwrap();
            locked.send(()).unwrap();
            let _ = may_publish.recv();
        });
        held.recv().unwrap();
        let mut settling = std::pin::pin!(settle(&worker, "slow-save", outcome));
        assert!((&mut settling).now_or_never().is_none());
        publishing.send(()).unwrap();
        settling.await;
    });
    started.recv().await.unwrap();
    tokio::time::pause();
    let mut shutdown = Box::pin(state.shutdown());
    crate::testing::poll_past_the_shutdown_limit(&state.rt, shutdown.as_mut()).await;
    assert!(state.oauth.get("slow-save").is_none(), "the pending session ends");
    release.send(()).unwrap();
    published.await.unwrap();
    assert!(
        shutdown.as_mut().now_or_never().is_none(),
        "shutdown left a save that is not published"
    );
    tokio::time::resume();
    publish.send(()).unwrap();
    tokio::time::timeout(BOUNDED, shutdown).await.unwrap();
    assert_eq!(
        db.read(&db.auth_dir().join("vertex.json")).unwrap().unwrap(),
        VERTEX_SAVED
    );
    assert!(state.rt.store().get("vertex.json").is_some());
    drop((state, db));
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_stops_online_admission_and_joins_an_already_completed_login() {
    use std::future::Future as _;
    use std::task::Poll;
    use tower::ServiceExt as _;
    let (root, state, db) = sqlite_state("shutdown-owned-login");
    let workspace = state.config.working_directory().unwrap().to_owned();
    let raw = br#"{"type":"vertex","opaque":"owned-completed-grant"}"#.to_vec();
    let expected = raw.clone();
    let (entered, started) = tokio::sync::oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    state.oauth.register("shutdown-owned", "vertex");
    let (worker, held) = (state.clone(), release.clone());
    spawn_login(&state, "shutdown-owned", "vertex", None, async move {
        entered.send(()).unwrap();
        held.notified().await;
        let outcome = save_if_pending(
            &worker,
            "shutdown-owned",
            "vertex",
            raw,
            |dir, raw, save| {
                let path = dir.join("shutdown-owned.json");
                save_login(Some(&save), std::slice::from_ref(&path), || {
                    std::fs::write(&path, raw).map_err(|error| error.to_string())
                })?;
                Ok(path)
            },
            "save failed",
        )
        .await;
        settle(&worker, "shutdown-owned", outcome).await;
    });
    started.await.unwrap();
    state.begin_shutdown();
    let revision = state.config.load().unwrap().rev;
    let response = super::super::super::router(state.clone())
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/admin/v0/config/apply")
                .header("if-match", format!("\"{revision}\""))
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-only")
                .body(axum::body::Body::from(r#"{"ops":[]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(state.config.load().unwrap().rev, revision);
    let mut shutdown = Box::pin(state.shutdown());
    let early = std::future::poll_fn(|cx| Poll::Ready(shutdown.as_mut().poll(cx).is_ready())).await;
    release.notify_one();
    if !early {
        shutdown.as_mut().await;
    }
    drop(shutdown);
    assert!(!early, "shutdown returned before the owned login result was saved");
    assert_eq!(
        db.read(&db.auth_dir().join("shutdown-owned.json")).unwrap().unwrap(),
        expected
    );
    assert!(state.oauth.get("shutdown-owned").unwrap().2);
    state.rt.begin_credential_shutdown();
    state.rt.codex_refreshes.tasks.close();
    state.rt.codex_refreshes.tasks.wait().await;
    drop(state);
    drop(db);
    assert!(!workspace.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_reports_and_retains_an_unpublished_checkpoint_for_resume() {
    let (root, state, db) = sqlite_state("shutdown-unresolved");
    let workspace = state.config.working_directory().unwrap().to_owned();
    let published = root.join("config.db");
    std::fs::rename(&published, root.join("old.db")).unwrap();
    std::fs::create_dir(&published).unwrap();
    let raw = br#"{"type":"vertex","opaque":"completed-before-publication-failure"}"#;
    let path = db.auth_dir().join("pending.json");
    assert!(db.save(&path, raw).is_err());
    state.shutdown().await;
    assert!(
        state
            .rt
            .clone()
            .finish_shutdown()
            .await
            .unwrap_err()
            .to_string()
            .contains("incomplete")
    );
    drop(state);
    drop(db);
    assert!(workspace.is_dir(), "failed shutdown erased the only newer checkpoint");
    std::fs::remove_dir(&published).unwrap();
    std::fs::rename(root.join("old.db"), &published).unwrap();
    let resumed = Arc::new(crate::testing::config_store(&published).unwrap());
    let db = crate::store::credential_store::CredentialDb::initialize(resumed.clone()).unwrap();
    assert_eq!(db.read(&path).unwrap().unwrap(), raw);
    drop(db);
    drop(resumed);
    assert!(!workspace.exists());
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_cancels_callback_wait_without_starting_an_exchange() {
    let (root, state, db) = sqlite_state("shutdown-callback-wait");
    assert!(start_claude(state.clone(), false).await.is_ok());
    state.shutdown().await;
    let sessions = state.oauth.lock();
    assert_eq!(sessions.len(), 1);
    assert!(
        sessions
            .values()
            .all(|session| session.status.contains("shutting down") && !session.completed)
    );
    drop(sessions);
    drop(state);
    drop(db);
    std::fs::remove_dir_all(root).unwrap();
}
