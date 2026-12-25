//! An attempt that its finalizer never sends leaves no charge and holds nothing.

use std::time::Duration;

use ck_quota::Store as _;
use tokio::sync::oneshot;

use super::chat_rejection::{configured_quota_runtime, start_owner_chat};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{BODY, OWNER_RESULTS, REPLY, status_line};

const WAIT: Duration = Duration::from_secs(10);

#[tokio::test]
async fn an_attempt_that_is_not_sent_is_not_charged_and_releases_its_request() {
    for (shutdown, status) in [(false, " 503 "), (true, " 503 ")] {
        let upstream = StreamUpstream::start([Reply::json(REPLY)]).await;
        let entries = format!(
            "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n",
            upstream.url()
        );
        let dir = tempfile::tempdir().unwrap();
        let (file, seed, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
        let (ready, selected) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        *rt.before_dispatch.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
        let (mut client, server) = start_owner_chat(&rt, BODY).await;
        tokio::time::timeout(WAIT, selected).await.unwrap().unwrap();
        assert_eq!(rt.control.request_ids().live(), 1);
        if shutdown {
            rt.begin_shutdown();
        } else {
            rt.store.reconcile(Vec::new());
        }
        resume.send(()).unwrap();

        let answer = status_line(&mut client).await;
        assert!(answer.contains(status), "shutdown {shutdown}: {answer}");
        tokio::time::timeout(WAIT, async {
            while rt.control.request_ids().live() != 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the request ID is released");
        assert_eq!(upstream.requests(), 0);
        let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
        assert!(results.is_empty(), "an unsent attempt has no result for its credential");
        server.abort();
        writer.shutdown().await.unwrap();
        let saved = file.load().unwrap().unwrap();
        assert_eq!(
            (saved.revision, saved.records["demo"].remaining),
            (seed.revision, 100),
            "shutdown {shutdown}"
        );
    }
}
