//! Client delivery: the commitment point and the settlement gate, without scheduling races.

use std::path::PathBuf;

use ck_provider::codec::ResponseIngress;

use super::*;

/// How the producer ended the stream.
#[derive(Clone, Copy)]
enum Ending {
    /// The ingress finished: a `done` record.
    Done,
    /// The upstream failed (`pipeline::cut`): an `error` record.
    Failed,
    /// The producer went away: a terminal without a terminal record.
    Lost,
}

pub(super) struct Fixture {
    pub(super) store: Store,
    directory: PathBuf,
}

impl Fixture {
    pub(super) fn new() -> Fixture {
        let directory = std::env::temp_dir().join(format!("ck-server-flow-{}", uuid::Uuid::new_v4().simple()));
        let store = Store::open(ck_stream::Config::new(directory.clone())).unwrap();
        Fixture { store, directory }
    }

    /// Publishes `body` through the Chat response ingress, then ends the stream as `ending`
    /// says. Returns the client's delivery over it, behind `gate`.
    fn delivery(&self, mode: BodyMode, body: &[u8], ending: Ending, gate: Option<watch::Receiver<bool>>) -> Delivery {
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 1,
            direction: Direction::Response,
        };
        self.delivery_as(mode, body, ending, gate, identity)
    }

    fn delivery_as(
        &self,
        mode: BodyMode,
        body: &[u8],
        ending: Ending,
        gate: Option<watch::Receiver<bool>>,
        identity: Identity,
    ) -> Delivery {
        let (delivery, producer) = self.running(mode, body, gate, identity);
        producer.end(ending);
        delivery
    }

    /// Like [`Fixture::delivery_as`], with the producer still running after `body`.
    fn running(
        &self,
        mode: BodyMode,
        body: &[u8],
        gate: Option<watch::Receiver<bool>>,
        identity: Identity,
    ) -> (Delivery, Producer) {
        let store = &self.store;
        let mut writer = store.create().unwrap();
        let mut handle = writer.allocator();
        let reader = store.egress_reader(writer.id(), 0).unwrap();
        let streams = Arc::new(Streams {
            response: writer.allocator(),
            upload: Arc::new(Upload(store.create().unwrap())),
        });
        let mut ingress =
            codec::chat::response::Ingress::new(&mut writer, store, identity, Operation::Generate, mode, 1 << 20)
                .unwrap();
        ingress.advance(&mut writer, body).unwrap();
        let egress =
            ck_translate::chat::egress::Egress::new(&mut handle, identity, Operation::Generate, mode, false, |_| {})
                .unwrap();
        let delivery = Delivery {
            observation: None,
            uncommitted: Some(Vec::new()),
            handle,
            egress: Egress::Chat(egress),
            reader,
            ended: None,
            gate,
            native: None,
            publication: None,
            router_precommit: false,
            units: None,
            streams,
        };
        (delivery, Producer { ingress, writer })
    }
}

/// The upstream side of a [`Fixture::running`] delivery.
struct Producer {
    ingress: codec::chat::response::Ingress,
    writer: Writer,
}

impl Producer {
    fn end(mut self, ending: Ending) {
        match ending {
            Ending::Done => {
                self.ingress.finish(&mut self.writer).unwrap();
                self.writer.finish(Terminal::Done);
            }
            Ending::Failed => {
                self.ingress.fail(&mut self.writer, 502, "upstream").unwrap();
                self.writer.finish(Terminal::UpstreamError);
            }
            Ending::Lost => {
                self.ingress.flush(&mut self.writer).unwrap();
                self.writer.finish(Terminal::ProducerLost);
            }
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.store.shutdown();
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

fn text(bytes: &[Bytes]) -> String {
    bytes.iter().map(|b| String::from_utf8_lossy(b)).collect()
}

/// The body after the first bytes, to its end: the text and whether it closed cleanly.
async fn rest(delivery: &mut Delivery, pending: &mut std::collections::VecDeque<Bytes>) -> (String, bool) {
    let mut out = String::new();
    while let Some(item) = delivery.next(pending).await {
        match item {
            Ok(bytes) => out.push_str(&String::from_utf8_lossy(&bytes)),
            Err(_) => return (out, false),
        }
    }
    (out, true)
}

const CONTENT: &[u8] = b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n";

/// Old `stream_pipeline` row "a producer failure ready with the first output does not
/// commit": content and the failure are both published before delivery starts.
#[tokio::test]
async fn content_published_before_a_failure_does_not_commit() {
    let fixture = Fixture::new();
    for (ending, expected) in [
        (Ending::Failed, Terminal::UpstreamError),
        (Ending::Lost, Terminal::ProducerLost),
    ] {
        let mut delivery = fixture.delivery(BodyMode::Streaming, CONTENT, ending, None);
        let refused = delivery.first().await.expect_err("a failed attempt committed");
        assert!(
            matches!(refused, Uncommitted::Terminal(terminal) if terminal == expected),
            "{expected:?}"
        );
        assert!(
            delivery.uncommitted.is_some_and(|kinds| !kinds.is_empty()),
            "output the client never got was observed"
        );
    }
}

/// Streaming: content flows while the attempt is unsettled; `[DONE]` waits for
/// the settlement gate.
#[tokio::test]
async fn done_waits_for_the_settlement_gate() {
    let fixture = Fixture::new();
    let mut body = CONTENT.to_vec();
    body.extend_from_slice(b"data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
    let (open, gate) = watch::channel(false);
    let mut delivery = fixture.delivery(BodyMode::Streaming, &body, Ending::Done, Some(gate));
    let first = delivery.first().await.expect("content does not wait for the gate");
    assert!(text(&first).contains(r#""content":"Hel""#), "{}", text(&first));
    let mut pending = std::collections::VecDeque::new();
    let mut seen = String::new();
    // One `next` future is kept across the timeout: dropping it mid-wait would lose the
    // record it holds, which a response body never does.
    loop {
        let next = delivery.next(&mut pending);
        tokio::pin!(next);
        match tokio::time::timeout(Duration::from_millis(200), &mut next).await {
            Ok(Some(Ok(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(other) => panic!(
                "the body ended before settlement: {:?} after {seen}",
                other.map(|r| r.is_ok())
            ),
            Err(_) => {
                assert!(!seen.contains("[DONE]"), "{seen}");
                open.send_replace(true);
                match next.await {
                    Some(Ok(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
                    other => panic!("nothing after settlement: {:?}", other.map(|r| r.is_ok())),
                }
                break;
            }
        }
    }
    let (rest, clean) = rest(&mut delivery, &mut pending).await;
    assert!(clean, "{rest}");
    assert!((seen + &rest).trim_end().ends_with("data: [DONE]"), "{rest}");
}

/// Buffered: the whole body commits at `done`, so it waits for the gate.
#[tokio::test]
async fn a_buffered_body_commits_only_after_the_settlement_gate() {
    let fixture = Fixture::new();
    let body = br#"{"id":"c1","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}"#;
    let (open, gate) = watch::channel(false);
    let mut delivery = fixture.delivery(BodyMode::Buffered, body, Ending::Done, Some(gate));
    let first = delivery.first();
    tokio::pin!(first);
    assert!(
        tokio::time::timeout(Duration::from_millis(200), &mut first)
            .await
            .is_err(),
        "a buffered body committed before settlement"
    );
    open.send_replace(true);
    let first = first.await.expect("committed after settlement");
    assert!(text(&first).contains(r#""content":"Hello""#), "{}", text(&first));
}

/// A resumed cursor can consume the encoded Done, but not before the original attempt's debit.
#[tokio::test]
async fn resume_catch_up_waits_for_the_original_settlement() {
    let fixture = Fixture::new();
    let body = br#"{"id":"c1","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
    let (open, gate) = watch::channel(false);
    let identity = Identity {
        request_id: local_id(),
        stream_id: local_id(),
        attempt: 1,
        direction: Direction::Response,
    };
    let live = fixture.delivery_as(BodyMode::Buffered, body, Ending::Done, Some(gate), identity);
    let retained = resume::Committed {
        protocol: Protocol::Chat,
        framing: resume::Framing::Json,
        identity,
        include_usage: false,
        router_precommit: false,
        turn: None,
        shown: None,
        streams: live.streams.clone(),
        gate: live.gate.clone(),
    };
    let mut delivery = retained.open(&fixture.store, resume::Cursor::Bytes(1)).unwrap();
    let replay = resume::catch_up(&mut delivery);
    tokio::pin!(replay);
    assert!(futures_util::poll!(&mut replay).is_pending());
    open.send_replace(true);
    let suffix = replay.await.ok().expect("cursor is present on the completed stream");
    assert!(text(&suffix).starts_with('"'), "{}", text(&suffix));
}

/// A finalizer that went away without opening the gate releases the client too.
#[tokio::test]
async fn a_dropped_gate_releases_the_client() {
    let fixture = Fixture::new();
    let body = br#"{"id":"c1","object":"chat.completion","created":1,"model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
    let (open, gate) = watch::channel(false);
    let mut delivery = fixture.delivery(BodyMode::Buffered, body, Ending::Done, Some(gate));
    drop(open);
    let first = tokio::time::timeout(Duration::from_secs(5), delivery.first()).await;
    assert!(first.expect("not stuck").is_ok());
}

/// A committed body that ends in an upstream failure: the error frame, the body's last
/// bytes, waits for the settlement gate like `[DONE]` does.
#[tokio::test]
async fn a_failed_ending_waits_for_the_settlement_gate() {
    gated_ending(Ending::Failed).await;
}

/// A committed body whose producer went away closes abnormally only after settlement.
#[tokio::test]
async fn a_lost_producer_ends_the_body_only_after_the_settlement_gate() {
    gated_ending(Ending::Lost).await;
}

async fn gated_ending(ending: Ending) {
    let fixture = Fixture::new();
    let (open, gate) = watch::channel(false);
    let identity = Identity {
        request_id: local_id(),
        stream_id: local_id(),
        attempt: 1,
        direction: Direction::Response,
    };
    let (mut delivery, mut producer) = fixture.running(BodyMode::Streaming, CONTENT, Some(gate), identity);
    producer.ingress.flush(&mut producer.writer).unwrap();
    let first = delivery.first().await.expect("committed at the first deliverable byte");
    assert!(text(&first).contains(r#""content":"Hel""#), "{}", text(&first));
    producer.end(ending);
    let mut pending = std::collections::VecDeque::new();
    let mut seen = String::new();
    loop {
        let next = delivery.next(&mut pending);
        tokio::pin!(next);
        match tokio::time::timeout(Duration::from_millis(200), &mut next).await {
            Ok(Some(Ok(bytes))) => seen.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(other) => panic!(
                "the body ended before settlement: {:?} after {seen:?}",
                other.map(|r| r.is_ok())
            ),
            Err(_) => {
                assert!(!seen.contains(r#""error""#), "{seen}");
                open.send_replace(true);
                if let Some(Ok(bytes)) = next.await {
                    seen.push_str(&String::from_utf8_lossy(&bytes));
                }
                break;
            }
        }
    }
    let (rest, _) = rest(&mut delivery, &mut pending).await;
    assert!(!(seen + &rest).contains("[DONE]"), "{rest}");
}
