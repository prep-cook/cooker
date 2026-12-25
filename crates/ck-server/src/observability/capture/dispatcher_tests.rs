use super::*;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Json, Router, routing::post};
use std::time::{Duration, Instant};
use tower::ServiceExt;

const WAIT: Duration = Duration::from_secs(10);
fn hold_staging(owner: &Dispatcher) -> (mpsc::Receiver<Uuid>, mpsc::Sender<()>) {
    let (staged, ready) = mpsc::channel();
    let (release, held) = mpsc::channel();
    *owner.shared.staged.lock().unwrap() = Some(Box::new(move |id| {
        staged.send(id).unwrap();
        held.recv_timeout(WAIT).unwrap();
    }));
    (ready, release)
}
async fn chat(app: &Router) {
    let req = Request::post("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", "Bearer dummy-access")
        .body(Body::from(
            r#"{"model":"fast","messages":[{"role":"user","content":"hello fixture"}]}"#,
        ))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!to_bytes(response.into_body(), 16384).await.unwrap().is_empty());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_chat_staging_revoked_across_reopen_and_shutdown_never_recovers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let upstream=Router::new().route("/v1/chat/completions",post(||async{Json(serde_json::json!({"id":"c1","object":"chat.completion","created":1,"model":"model-a","choices":[{"index":0,"message":{"role":"assistant","content":"fixture"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}))}));
    let upstream = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let text = format!(
        "access: {{api-keys: [dummy-access]}}\nobservability: {{logs: {{request-log: true}}}}\napi-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://127.0.0.1:{port}/v1\n      keys: [{{api-key: dummy-upstream}}]\n      models: [{{name: model-a, alias: fast}}]\n"
    );
    let rt = crate::testing::runtime(&text).await;
    let root = std::env::temp_dir().join(format!("obs1-gate-{}", Uuid::new_v4()));
    let cfg = rt.config();
    DirBuilder::new().mode(0o700).create(&root).unwrap();
    DirBuilder::new().mode(0o700).create(root.join("observations")).unwrap();
    let dispatcher = Dispatcher::with_owner(Owner::fixture(&root), &cfg);
    assert!(rt.observation.set(dispatcher.clone()).is_ok());
    let app = crate::observability::api::router(&rt, crate::router(rt.clone()));
    let (ready, release) = hold_staging(&dispatcher);
    chat(&app).await;
    let stale = ready.recv_timeout(WAIT).unwrap();
    let private = root.join("observations/stage");
    assert_eq!(fs::read_dir(&private).unwrap().count(), 1);
    chat(&app).await; // queued under the old epoch, not yet staged
    let mut off = (*cfg).clone();
    off.document["observability"]["logs"]["request-log"] = false.into();
    assert!(rt.publish_config(off.clone()));
    assert!(rt.publish_config((*cfg).clone()));
    assert!(dispatcher.read(&stale.to_string()).unwrap().is_none());
    let (fresh_ready, fresh_release) = hold_staging(&dispatcher);
    release.send(()).unwrap();
    chat(&app).await;
    let fresh = fresh_ready.recv_timeout(WAIT).unwrap();
    fresh_release.send(()).unwrap();
    let deadline = Instant::now() + WAIT;
    while dispatcher.read(&fresh.to_string()).unwrap().is_none() {
        assert!(Instant::now() < deadline);
        tokio::task::yield_now().await;
    }
    assert!(dispatcher.read(&stale.to_string()).unwrap().is_none());
    assert_eq!(dispatcher.shared.gate.lock().unwrap().committed.len(), 1);
    assert!(rt.publish_config(off));
    assert!(dispatcher.read(&fresh.to_string()).unwrap().is_some());
    assert!(rt.publish_config((*cfg).clone()));
    let (ready, release) = hold_staging(&dispatcher);
    chat(&app).await;
    let shutdown_staged = ready.recv_timeout(WAIT).unwrap();
    drop(app);
    rt.begin_shutdown();
    assert!(dispatcher.snapshot().is_none());
    assert!(private.is_dir());
    let (joining, started_join) = mpsc::channel();
    *dispatcher.joining.lock().unwrap() = Some(joining);
    let drain = tokio::spawn(rt.finish_shutdown());
    started_join.recv_timeout(WAIT).unwrap();
    assert!(private.is_dir());
    assert!(!drain.is_finished());
    release.send(()).unwrap();
    drain.await.unwrap().unwrap();
    assert_eq!(fs::read_dir(&private).unwrap().count(), 0);
    let restored = Dispatcher::with_owner(Owner::fixture(&root), &cfg);
    assert!(restored.read(&stale.to_string()).unwrap().is_none());
    assert!(restored.read(&shutdown_staged.to_string()).unwrap().is_none());
    assert!(restored.read(&fresh.to_string()).unwrap().is_some());
    assert_eq!(restored.shared.gate.lock().unwrap().committed.len(), 1);
    restored.join();
    fs::remove_dir_all(root).unwrap();
    upstream.abort();
}
#[test]
fn saturated_admission_and_record_queue_release_without_publishing() {
    let cfg = ck_config::Config::parse("observability: {logs: {request-log: true}}\n").unwrap();
    let parent = std::env::temp_dir().join(format!("obs1-unused-{}", Uuid::new_v4()));
    DirBuilder::new().mode(0o700).create(&parent).unwrap();
    DirBuilder::new()
        .mode(0o700)
        .create(parent.join("observations"))
        .unwrap();
    let owner = Dispatcher::with_owner(Owner::fixture(&parent), &cfg);
    let epoch = owner.snapshot().unwrap();
    let admit = || owner.admit(Snapshot(epoch, Uuid::new_v4()));
    let active = (0..IN_FLIGHT).map(|_| admit().unwrap()).collect::<Vec<_>>();
    assert!(admit().is_none());
    for _ in 0..CAPTURE_FRAMES {
        active[0].record(Record {
            view: View::ClientRequest,
            fact: Fact::ChatRequest { stream: false },
        });
    }
    assert!(active[0].lost.load(Ordering::Acquire));
    assert!(admit().is_some());
    assert_eq!(owner.shared.drops.load(Ordering::Relaxed), 2);
    owner.stop();
    assert_eq!(owner.slots.available_permits(), IN_FLIGHT);
    assert_eq!(fs::read_dir(parent.join("observations/stage")).unwrap().count(), 0);
    owner.join();
    fs::remove_dir_all(parent).unwrap();
}

/// A server without a directory keeps no record; a store that fails to open is a failure.
#[test]
fn a_store_that_fails_to_open_is_not_a_missing_one() {
    let cfg = ck_config::Config::default();
    let kept = |code: i32| Dispatcher::with_owner(Err(io::Error::from_raw_os_error(code)), &cfg).kept;
    assert!(!kept(libc::ENOENT));
    assert!(kept(libc::EIO));
}
