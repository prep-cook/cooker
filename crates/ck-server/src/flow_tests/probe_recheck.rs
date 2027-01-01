//! A cooled credential's trial place when the dispatch recheck refuses the credential.

use std::time::{Duration, Instant, SystemTime};

use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{BODY, BOOM, REPLY, head, serving, status_line};

async fn send(addr: std::net::SocketAddr) -> tokio::net::TcpStream {
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client
            .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
            .await
            .unwrap();
        client
    })
    .await
    .unwrap()
}

/// The trial's pick is refused before it is sent (the credential changed in between), so
/// nothing will ever answer it: its place is free for the next pick at once.
#[tokio::test]
async fn a_trial_refused_at_the_recheck_leaves_its_place_free() {
    let upstream = StreamUpstream::start([
        Reply::status(429, "application/json", BOOM).header("retry-after", "3600"),
        Reply::json(REPLY),
        Reply::json(REPLY),
    ])
    .await;
    let text = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\nrouting:\n  cooldown:\n    max-trusted-cooldown: 10\n  retry:\n    max-retry-credentials: 1\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&text).await;
    let status = status_line(&mut send(addr).await).await;
    assert!(status.contains(" 429 "), "{status}");
    let credential = &rt.store.snapshot()[0];
    let cooldowns = rt.control.selector().upstream();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let records = cooldowns.records(&credential.id, &credential.provider, now, wall);
    let [record] = records.as_slice() else {
        panic!("expected one cooldown: {records:?}");
    };
    // Keep the real 429 and its bounded retry window, but install it in the past.
    cooldowns.reset_cooldowns(&credential.id);
    assert!(cooldowns.restore(&credential.id, record, now - Duration::from_secs(11), wall));

    let (ready, selected) = oneshot::channel();
    let (resume, release) = oneshot::channel();
    *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
    let mut trial = send(addr).await;
    tokio::time::timeout(Duration::from_secs(10), selected)
        .await
        .unwrap()
        .unwrap();
    // The trial holds the place: nobody else reaches the credential.
    let status = status_line(&mut send(addr).await).await;
    assert!(status.contains(" 429 "), "the trial held no place: {status}");
    assert_eq!(upstream.requests(), 1);
    let mut next = (*rt.store.snapshot().pop().unwrap()).clone();
    next.revision = 0;
    next.attributes.insert("api_key".into(), "key-a2".into());
    rt.store.reconcile(vec![next]);
    resume.send(()).unwrap();

    // The refused request picks again, the first pick after the refusal.
    let status = status_line(&mut trial).await;
    assert!(status.contains(" 200 "), "the place was still held: {status}");
    let status = status_line(&mut send(addr).await).await;
    assert!(status.contains(" 200 "), "{status}");
    let sent = upstream.captured();
    assert_eq!(sent.len(), 3);
    for request in &sent[1..] {
        assert_eq!(request.header("authorization"), Some("Bearer key-a2"));
    }
    server.abort();
    let _ = tokio::time::timeout(Duration::from_secs(10), server).await;
    let store = rt.store.clone();
    tokio::time::timeout(Duration::from_secs(10), rt.finish_shutdown())
        .await
        .unwrap()
        .unwrap();
    // The refused pick recorded nothing: only the 429 failed.
    let stats = store.stats();
    assert_eq!((stats.success, stats.failure, stats.cancelled), (2, 1, 0));
}
