//! An upstream stream that has failed by the time its first output is ready.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::middleware::Next;
use tokio::io::AsyncWriteExt as _;
use tokio::sync::Notify;

use super::chat_rejection::{assert_seven_tokens_are_saved, configured_quota_runtime};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{Runtime, head, response_text, two_entries};
use crate::observability::usage_costs::Group;

const WAIT: Duration = Duration::from_secs(10);
const BODY: &str = r#"{"model":"up-model","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
/// One content event that also reports 7 tokens.
const FIRST: &str = "data: {\"id\":\"a\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7}}\n\n";
/// A whole answer without usage.
const WHOLE: &str = "data: {\"id\":\"b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"whole\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

/// A whole answer that reports 11 tokens.
const COUNTED: &str = "data: {\"id\":\"b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"whole\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":6,\"total_tokens\":11}}\n\ndata: [DONE]\n\n";

/// `FIRST`, then the connection closes without the last chunk.
fn cut() -> Reply {
    Reply::sse(format!("{FIRST}{WHOLE}")).cut_after(FIRST.len())
}

async fn settled(rt: &Runtime, first: u64) {
    tokio::time::timeout(WAIT, async {
        while rt.control.quota().standing("key-2").unwrap().used != first {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("the failed attempt settles");
}

/// Sends one request over HTTP. The gateway's handler is not polled from the moment `a` has
/// the request until its released reply has failed and settled.
async fn ask(rt: &Arc<Runtime>, a: &Arc<StreamUpstream>, release: Arc<Notify>, first: u64) -> String {
    let (runtime, upstream) = (rt.clone(), a.clone());
    let app =
        crate::routes::router(rt.clone()).layer(axum::middleware::from_fn(move |request: Request, next: Next| {
            let (rt, a, release) = (runtime.clone(), upstream.clone(), release.clone());
            async move {
                let answer = next.run(request);
                tokio::pin!(answer);
                tokio::select! {
                    _ = &mut answer => panic!("answered before the upstream did"),
                    () = a.received(0) => {}
                }
                release.notify_one();
                settled(&rt, first).await;
                answer.await
            }
        }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
        .await
        .unwrap();
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let head = head(BODY).replace("host: x\r\n", "host: x\r\nauthorization: Bearer demo-key\r\n");
    client.write_all(format!("{head}{BODY}").as_bytes()).await.unwrap();
    let response = response_text(&mut client).await;
    server.abort();
    response
}

/// The failure is known before the first output commits, so the
/// client gets the upstream's error, or the next credential's answer. A broken connection is
/// a 500, a stream that ends too early a 502. The reported usage is
/// charged once in each case.
#[tokio::test]
async fn a_stream_that_failed_before_commitment_is_not_a_200() {
    for (reply, status) in [
        (cut(), 500),
        (Reply::sse(FIRST), 502),
        (cut(), 200),
        (Reply::sse(FIRST), 200),
    ] {
        let failover = status == 200;
        let release = Arc::new(Notify::new());
        let a = Arc::new(StreamUpstream::start([reply.pause_reply(release.clone())]).await);
        let b = StreamUpstream::start([Reply::sse(WHOLE)]).await;
        let mut entries = two_entries(&a.url(), &b.url());
        let mut order = "up-a, up-b";
        if !failover {
            entries.truncate(entries.find("    - {name: up-b").unwrap());
            order = "up-a";
        }
        let dir = tempfile::tempdir().unwrap();
        let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, order).await;
        let response = ask(&rt, &a, release, 7).await;
        assert!(response.starts_with(&format!("HTTP/1.1 {status} ")), "{response}");
        assert!(!response.contains("partial"), "{response}");
        assert_eq!(response.contains("whole"), failover, "{response}");
        assert_eq!((a.requests(), b.requests()), (1, usize::from(failover)));
        assert_seven_tokens_are_saved(&counts, writer).await;
    }
}

/// The failed attempt and the one that answers each count once, with their own provider.
#[tokio::test]
async fn a_request_that_is_tried_again_counts_each_attempt_that_reported_usage() {
    let release = Arc::new(Notify::new());
    let a = Arc::new(StreamUpstream::start([cut().pause_reply(release.clone())]).await);
    let b = StreamUpstream::start([Reply::sse(COUNTED)]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = two_entries(&a.url(), &b.url());
    let (_counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a, up-b").await;
    let response = ask(&rt, &a, release, 7).await;
    assert!(response.contains("whole"), "{response}");
    let report = |group| {
        let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
        let rows = rt.costs.report(days, group).into_iter();
        rows.map(|(value, row)| (value, (row.requests, row.input_tokens, row.output_tokens)))
            .collect::<Vec<_>>()
    };
    let attempts: Vec<_> = report(Group::Provider).into_iter().map(|(_, row)| row).collect();
    assert_eq!(attempts, [(1, 3, 4), (1, 5, 6)]);
    assert_eq!(report(Group::Model), [("up-model".to_owned(), (2, 8, 10))]);
    assert_eq!(report(Group::ClientKey), [("key-2".to_owned(), (2, 8, 10))]);
    writer.shutdown().await.unwrap();
}

#[tokio::test]
async fn usd_failover_counts_the_failed_stream_and_the_answer() {
    let release = Arc::new(Notify::new());
    let a = Arc::new(StreamUpstream::start([cut().pause_reply(release.clone())]).await);
    let b = StreamUpstream::start([Reply::sse(COUNTED)]).await;
    let dir = tempfile::tempdir().unwrap();
    let entries = two_entries(&a.url(), &b.url());
    let (_, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a, up-b").await;
    super::chat_rejection::usd_limit(&rt, "1", "{match: '*', input: 1, output: 2}");
    let response = ask(&rt, &a, release, 11_000).await;
    assert!(response.contains("whole"), "{response}");
    let days = chrono::NaiveDate::MIN..=chrono::NaiveDate::MAX;
    let row = rt.costs.report(days, Group::ClientKey)["key-2"];
    assert_eq!((row.requests, row.cost_nano_usd), (2, 28_000));
    assert_eq!(rt.control.quota().standing("key-2").unwrap().used, row.cost_nano_usd);
    writer.shutdown().await.unwrap();
}
