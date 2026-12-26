//! Credentials that change while a request is in flight.

use super::*;

/// How the store changes credential B while attempt A is pending.
#[derive(Clone, Copy, Debug)]
enum Change {
    Removed,
    Disabled,
    Rotated,
}

/// Every pick reads the store's current credentials. While
/// attempt A is pending the store removes, disables or re-keys credential B; the failover
/// after A's 500 never sends to B as it was: a removed or disabled B gets nothing, a
/// re-keyed B only its new key. The one failed attempt is the only failure reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failover_never_sends_to_a_credential_changed_during_the_attempt() {
    use tokio::io::AsyncWriteExt as _;
    for change in [Change::Removed, Change::Disabled, Change::Rotated] {
        let release = Arc::new(tokio::sync::Notify::new());
        let a = stream_upstream::StreamUpstream::start([
            stream_upstream::Reply::status(500, "application/json", BOOM).pause_reply(release.clone())
        ])
        .await;
        let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
        let text = format!(
            "{}routing:\n  session-affinity: false\n  providers:\n    order: [up-a, up-b]\n",
            two_entries(&a.url(), &b.url())
        );
        let (rt, addr, server) = serving(&text).await;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while a.requests() == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "{change:?}: A was never sent to"
            );
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let next: Vec<_> = rt
            .store
            .snapshot()
            .iter()
            .filter_map(|c| {
                let mut c = (**c).clone();
                if c.attributes.get("compat_name").map(String::as_str) != Some("up-b") {
                    return Some(c);
                }
                c.revision = 0;
                match change {
                    Change::Removed => return None,
                    Change::Disabled => c.disabled = true,
                    Change::Rotated => {
                        c.attributes.insert("api_key".into(), "key-b2".into());
                    }
                }
                Some(c)
            })
            .collect();
        rt.store.reconcile(next);
        release.notify_one();
        let status = status_line(&mut client).await;
        assert!(a.delivered(0).await.complete, "{change:?}: A answered");
        match change {
            Change::Removed | Change::Disabled => {
                assert_eq!(b.requests(), 0, "{change:?}: the failover reached B ({status})");
                assert!(status.contains(" 500 "), "{change:?}: {status}");
            }
            Change::Rotated => {
                assert!(status.contains(" 200 "), "{change:?}: {status}");
                let sent = b.captured();
                assert_eq!(sent.len(), 1);
                assert_eq!(
                    sent[0].header("authorization"),
                    Some("Bearer key-b2"),
                    "B's old key was sent"
                );
            }
        }
        server.abort();
        let _ = server.await;
        let store = rt.store.clone();
        rt.finish_shutdown().await.unwrap();
        // Response headers can reach the client before the service-owned finalizer records success.
        let stats = store.stats();
        let successes = u64::from(matches!(change, Change::Rotated));
        assert_eq!((stats.failure, stats.success), (1, successes), "{change:?}");
    }
}

/// The handler may select before its service-owned dispatch task is polled. A changed
/// revision in that interval never sends the old token and does not spend the only
/// credential attempt or exclude the new revision of the same ID.
#[tokio::test]
async fn a_pick_reselects_when_the_credential_rotates_before_dispatch() {
    use tokio::io::AsyncWriteExt as _;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\nrouting:\n  retry:\n    max-retry-credentials: 1\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let (ready, selected) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), selected)
        .await
        .unwrap()
        .unwrap();
    let mut next = (*rt.store.snapshot().pop().unwrap()).clone();
    next.revision = 0;
    next.attributes.insert("api_key".into(), "key-a2".into());
    rt.store.reconcile(vec![next]);
    resume.send(()).unwrap();
    let status = status_line(&mut client).await;
    assert!(status.contains(" 200 "), "the new revision was not retried: {status}");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].header("authorization"), Some("Bearer key-a2"));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// Each further model of an alias pool is
/// a further send on the picked credential, made only while the store still holds that
/// credential as picked. Release the first model's 500 after rotating its key or recording a
/// permanent token rejection; the pool's second model must not be sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pool_stops_sending_on_a_credential_changed_during_its_attempt() {
    use tokio::io::AsyncWriteExt as _;
    for rotate in [true, false] {
        let release = Arc::new(tokio::sync::Notify::new());
        let upstream = stream_upstream::StreamUpstream::start([
            stream_upstream::Reply::status(500, "application/json", BOOM).pause_reply(release.clone()),
            stream_upstream::Reply::json(REPLY),
        ])
        .await;
        let text = format!(
            "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: m1, alias: pool}}, {{name: m2, alias: pool}}]}}\nrouting:\n  session-affinity: false\n",
            upstream.url()
        );
        let (rt, addr, server) = serving(&text).await;
        let body = r#"{"model":"pool","messages":[{"role":"user","content":"hi"}]}"#;
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(format!("{}{body}", head(body)).as_bytes())
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while upstream.requests() == 0 {
            assert!(tokio::time::Instant::now() < deadline, "the pool was never sent to");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        let mut credentials = rt.store.snapshot();
        if rotate {
            let mut next = (*credentials.pop().unwrap()).clone();
            next.revision = 0;
            next.attributes.insert("api_key".into(), "key-a2".into());
            rt.store.reconcile(vec![next]);
        } else {
            let c = &credentials[0];
            rt.control
                .selector()
                .upstream()
                .reject_tokens(&c.id, &candidate::token_fingerprint(c), "refused");
        }
        release.notify_one();
        let status = status_line(&mut client).await;
        assert!(status.contains(" 500 "), "{status}");
        assert_eq!(
            upstream.requests(),
            1,
            "the pool's next model went out on the old credential"
        );
        server.abort();
        let _ = server.await;
        rt.finish_shutdown().await.unwrap();
    }
}
