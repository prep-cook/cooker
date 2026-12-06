//! Client delivery over a response stream whose records are already published: the
//! commitment point and the settlement gate, without scheduling races.

use std::path::PathBuf;
use std::time::Duration;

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

struct Fixture {
    store: Store,
    directory: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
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
        match ending {
            Ending::Done => {
                ingress.finish(&mut writer).unwrap();
                writer.finish(Terminal::Done);
            }
            Ending::Failed => {
                ingress.fail(&mut writer, 502, "upstream").unwrap();
                writer.finish(Terminal::UpstreamError);
            }
            Ending::Lost => {
                ingress.flush(&mut writer).unwrap();
                writer.finish(Terminal::ProducerLost);
            }
        }
        let egress =
            ck_translate::chat::egress::Egress::new(&mut handle, identity, Operation::Generate, mode, false, |_| {})
                .unwrap();
        Delivery {
            observation: None,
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

/// Review D2: content and the upstream failure are both published before delivery starts.
/// The first deliverable byte commits (old `Replay::first`); the failure that follows ends
/// the committed body, as it does when it arrives later.
#[tokio::test]
async fn content_published_before_a_failure_still_commits() {
    let fixture = Fixture::new();
    let mut delivery = fixture.delivery(BodyMode::Streaming, CONTENT, Ending::Failed, None);
    let first = delivery.first().await.expect("committed at the first deliverable byte");
    assert!(text(&first).contains(r#""content":"Hel""#), "{}", text(&first));
    let (rest, _) = rest(&mut delivery, &mut Default::default()).await;
    assert!(!rest.contains("[DONE]"), "{rest}");
    assert!(rest.contains(r#"data: {"error""#), "ends with the error frame: {rest}");
}

/// Review D1, streaming: content flows while the attempt is unsettled; `[DONE]` waits for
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

/// Review D1, buffered: the whole body commits at `done`, so it waits for the gate.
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
    let mut delivery = fixture.delivery(BodyMode::Streaming, CONTENT, ending, Some(gate));
    let first = delivery.first().await.expect("committed at the first deliverable byte");
    assert!(text(&first).contains(r#""content":"Hel""#), "{}", text(&first));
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

/// The upstream bytes of `owned` encoded for the Chat destination, and the document back.
fn encoded(owned: OwnedRequest, owner: &mut Writer) -> (Vec<u8>, OwnedRequest) {
    use ck_provider::codec::RequestEgress;
    let capability = codec::chat::request::ChatCapability;
    let fenced = match owned.fence(|view| codec::RequestFence::default().end(view, &capability)) {
        Ok(fenced) => fenced,
        Err(refusal) => panic!("fence refused: {:?}", refusal.0),
    };
    let egress = codec::chat::request::Egress {
        destination: fenced.validated().destination(),
        upstream_stream: true,
    };
    let output = egress.encode(&fenced.validated(), owner).unwrap();
    let mut bytes = Vec::new();
    while bytes.len() < output.len() {
        bytes.extend_from_slice(output.chunk(bytes.len()).unwrap());
    }
    drop(output);
    (bytes, fenced.into_request())
}

/// slice-2-plan §6.3 DataRef replay (task 2.1's verification sentence): one client body fed
/// to the Chat request ingress at different chunk boundaries gives the same canonical request
/// and the same upstream bytes, both from the in-memory document the ingress returns (the
/// first attempt) and from the request stream the request's input `DataRef` names (a later
/// attempt's `rebuild`).
#[test]
fn data_ref_replay_matches_the_in_memory_request() {
    let fixture = Fixture::new();
    let store = &fixture.store;
    let body = r#"{"model":"m","stream":true,"messages":[{"role":"system","content":"be brief"},{"role":"user","content":[{"type":"text","text":"héllo 🚀 \u00e9"}]}],"temperature":0.5,"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"a":{"type":"string"}}}}}]}"#.as_bytes();
    let mut seen: Option<(Vec<u8>, serde_json::Value)> = None;
    for chunk in [1, 3, 7, 64, body.len()] {
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let mut upload = store.create().unwrap();
        let mut ingress = ck_translate::chat::request::Ingress::new(
            &mut upload,
            store,
            identity,
            Operation::Generate,
            body.len() as u64,
        )
        .unwrap();
        for part in body.chunks(chunk) {
            ingress.advance(&mut upload, part).unwrap();
        }
        ingress.finish(&mut upload, &ClientCapability).unwrap();
        let memory = ingress.into_request().unwrap();
        let upload = Upload(upload);
        let mut owner = upload.0.allocator();
        let (from_memory, _) = encoded(memory, &mut owner);
        let stored = rebuild(store, &upload, Operation::Generate).unwrap();
        let (from_store, _) = encoded(stored, &mut owner);
        assert_eq!(
            from_memory, from_store,
            "chunk {chunk}: memory and stored request differ"
        );
        let canonical: serde_json::Value = serde_json::from_slice(&from_store).unwrap();
        assert_eq!(canonical["messages"][1]["content"][0]["text"], "héllo 🚀 é");
        match &seen {
            None => seen = Some((from_store, canonical)),
            Some((bytes, value)) => {
                assert_eq!(&canonical, value, "chunk {chunk}: canonical request differs");
                assert_eq!(&from_store, bytes, "chunk {chunk}: upstream bytes differ");
            }
        }
        drop(owner);
    }
}

#[path = "flow/router/tests.rs"]
mod model_router_tests;
#[path = "../tests/support/stream_upstream.rs"]
pub(super) mod stream_upstream;

/// Design §16 "上游槽位跟随实际执行结束释放": a client that disconnects mid-stream closes only
/// its reader. The attempt's task, which owns the upstream body and the selection `Lease`,
/// keeps reading until the upstream body ends, and only then ends and reports (the new-path
/// form of 546ca49d runtime/state.rs `leases_end_after_the_upstream_body_closes`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_disconnect_keeps_the_upstream_attempt_until_its_body_ends() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let mut events = String::new();
    for i in 0..40 {
        events.push_str(&format!(
            "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"up-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"x{i}\"}}}}]}}\n\n"
        ));
    }
    events.push_str("data: [DONE]\n\n");
    let upstream = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::sse(events).throttle(256, Duration::from_millis(40))
    ])
    .await;
    let rt = crate::testing::runtime(&format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model, alias: fast}}]}}\n",
        upstream.url()
    ))
    .await;
    assert_eq!(rt.tasks.len(), 0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());

    let body = r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(head.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 1024];
    while !seen.windows(5).any(|w| w == b"data:") {
        let n = tokio::time::timeout(Duration::from_secs(10), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "the response ended before its first event");
        seen.extend_from_slice(&buf[..n]);
    }
    drop(client);

    // Well after the disconnect reached the server, the upstream is still sending and the
    // attempt still runs.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        upstream.delivery(0).is_none(),
        "the upstream body was cut at the client's disconnect"
    );
    assert_eq!(rt.tasks.len(), 1, "the attempt ended before its upstream body");

    // The attempt ends only after the upstream's last body chunk (the `[DONE]` event; the
    // chunked terminator may follow the attempt's end).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while !rt.tasks.is_empty() {
        assert!(tokio::time::Instant::now() < deadline, "the attempt never ended");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ended = std::time::Instant::now();
    let delivery = tokio::time::timeout(Duration::from_secs(5), upstream.delivered(0))
        .await
        .unwrap();
    assert!(delivery.complete, "{delivery:?}");
    let last = *delivery.writes.last().unwrap();
    assert!(
        last <= ended,
        "the attempt ended {:?} before the last upstream chunk",
        last - ended
    );
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// One configuration version per request (L2f, design §11): a publication that lands while
/// the request body is still arriving changes later requests only. The new version adds a
/// `load-balancers` route `lb`; the request that was admitted before it keeps routing `lb`
/// under its own snapshot (an unknown model, never sent upstream), and the next request uses
/// the published route.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_during_the_body_read_leaves_the_request_on_its_snapshot() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let reply = r#"{"id":"c","object":"chat.completion","model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(reply)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: mock, base-url: '{}/v1', keys: [{{api-key: sk-up}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let rt = crate::testing::runtime(&entries).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    let body = r#"{"model":"lb","messages":[{"role":"user","content":"hi"}]}"#;
    let request = |body: &str| {
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
            body.len()
        )
    };
    async fn status(client: &mut tokio::net::TcpStream) -> String {
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut response))
            .await
            .unwrap()
            .unwrap();
        String::from_utf8_lossy(&response)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    // The head and half the body: the handler took its snapshot and admitted the request.
    let mut early = tokio::net::TcpStream::connect(addr).await.unwrap();
    early.write_all(request(body).as_bytes()).await.unwrap();
    early.write_all(&body.as_bytes()[..10]).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while rt.control.request_ids().live() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the request was never admitted");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let mut next = Config::parse(&format!(
        "{entries}load-balancers:\n  - name: lb\n    targets: [mock/up-model]\n"
    ))
    .unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
    early.write_all(&body.as_bytes()[10..]).await.unwrap();
    let first = status(&mut early).await;
    assert!(
        !first.contains(" 200 "),
        "the admitted request used the later route: {first}"
    );
    assert_eq!(
        upstream.requests(),
        0,
        "the admitted request reached the later route's target"
    );

    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{body}", request(body)).as_bytes())
        .await
        .unwrap();
    let second = status(&mut later).await;
    assert!(
        second.contains(" 200 "),
        "the published route serves later requests: {second}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// Moved from ck-provider tests/exec_openai_compat.rs with `include_usage`: the client's own
/// `stream_options.include_usage` opt-in, read from its fenced request.
#[test]
fn include_usage_reads_the_client_opt_in() {
    let fixture = Fixture::new();
    let store = &fixture.store;
    for (body, opted_in) in [
        &br#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#[..],
        br#"{"model":"m","stream":true,"stream_options":{"include_usage":true},"messages":[{"role":"user","content":"hi"}]}"#,
    ]
    .into_iter()
    .zip([false, true])
    {
        let identity = Identity {
            request_id: local_id(),
            stream_id: local_id(),
            attempt: 0,
            direction: Direction::Request,
        };
        let mut upload = store.create().unwrap();
        let mut ingress =
            ck_translate::chat::request::Ingress::new(&mut upload, store, identity, Operation::Generate, 1 << 16).unwrap();
        ingress.advance(&mut upload, body).unwrap();
        ingress.finish(&mut upload, &ClientCapability).unwrap();
        let owned = ingress.into_request().unwrap();
        assert_eq!(include_usage(owned.view().document).unwrap(), opted_in);
        upload.finish(Terminal::Gone);
    }
}

/// The live service for the request-version tests below: the runtime over `text` behind
/// a loopback listener.
pub(super) async fn serving(
    text: &str,
) -> (
    Arc<Runtime>,
    std::net::SocketAddr,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let rt = crate::testing::runtime(text).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, crate::routes::router(rt.clone())).into_future());
    (rt, addr, server)
}

const BODY: &str = r#"{"model":"up-model","messages":[{"role":"user","content":"hi"}]}"#;
const REPLY: &str = r#"{"id":"c","object":"chat.completion","model":"up-model","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const BOOM: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

fn head(body: &str) -> String {
    format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
        body.len()
    )
}

async fn response_text(client: &mut tokio::net::TcpStream) -> String {
    use tokio::io::AsyncReadExt as _;
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), client.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8(response).unwrap()
}

/// The status line of the response `client` reads to its end.
async fn status_line(client: &mut tokio::net::TcpStream) -> String {
    response_text(client).await.lines().next().unwrap().to_owned()
}

/// Sends the head and the first bytes of `BODY` and waits until the request is admitted:
/// it took its configuration snapshot.
async fn admitted(rt: &Runtime, addr: std::net::SocketAddr) -> tokio::net::TcpStream {
    admitted_to(rt, addr, "/v1/chat/completions", BODY).await
}

async fn admitted_to(rt: &Runtime, addr: std::net::SocketAddr, path: &str, body: &str) -> tokio::net::TcpStream {
    use tokio::io::AsyncWriteExt as _;
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .write_all(head(body).replacen("/v1/chat/completions", path, 1).as_bytes())
        .await
        .unwrap();
    client.write_all(&body.as_bytes()[..10]).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while rt.control.request_ids().live() == 0 {
        assert!(tokio::time::Instant::now() < deadline, "the request was never admitted");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    client
}

async fn finish(mut client: tokio::net::TcpStream) -> String {
    use tokio::io::AsyncWriteExt as _;
    client.write_all(&BODY.as_bytes()[10..]).await.unwrap();
    status_line(&mut client).await
}

pub(super) fn publish(rt: &Runtime, text: &str) {
    let mut next = Config::parse(text).unwrap();
    next.auth_dir = rt.config().auth_dir.clone();
    assert!(rt.publish_config(next));
}

fn two_entries(a: &str, b: &str) -> String {
    format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{a}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n    - {{name: up-b, base-url: '{b}/v1', keys: [{{api-key: key-b}}], models: [{{name: up-model}}]}}\n"
    )
}

type OwnerFact = (String, u32, serde_json::Value);
type OwnerResults = Vec<(bool, Selected, Option<OwnerFact>)>;

// Only the current-thread Chat rejection fixtures opt in.
thread_local! {
    static OWNER_RESULTS: std::cell::RefCell<Option<OwnerResults>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn observe_result(reported: bool, outcome: &Selected, fact: Option<&ChatRejection>) {
    OWNER_RESULTS.with_borrow_mut(|probe| {
        if let Some(results) = probe {
            let fact = fact.map(|fact| {
                (
                    fact.correlation.clone(),
                    fact.ordinal,
                    serde_json::to_value(fact.rejection).unwrap(),
                )
            });
            results.push((reported, outcome.clone(), fact));
        }
    });
}

#[path = "flow_tests/chat_rejection.rs"]
mod chat_rejection;
#[path = "flow_tests/native_terminal.rs"]
pub(super) mod native_terminal;

#[tokio::test]
async fn chat_rejection_reaches_lease_result_with_its_dispatch_ordinal() {
    use chat_rejection::{
        assert_chat_success, assert_durable_seven_token_debit, charged_chat_reply, configured_quota_runtime,
        start_owner_chat,
    };

    let release = Arc::new(tokio::sync::Notify::new());
    let a = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::status(429, "application/json", BOOM).pause_reply(release.clone())
    ])
    .await;
    let reply = charged_chat_reply();
    let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(reply.clone())]).await;
    let dir = tempfile::tempdir().unwrap();
    let (file, seed, writer, rt) = configured_quota_runtime(&dir, &two_entries(&a.url(), &b.url()), "up-a, up-b").await;
    let (mut client, server) = start_owner_chat(&rt, BODY).await;
    tokio::time::timeout(Duration::from_secs(10), a.received(0))
        .await
        .unwrap();
    assert_eq!(b.requests(), 0);
    release.notify_one();
    assert_chat_success(&mut client, &reply).await;
    assert_eq!((a.requests(), b.requests()), (1, 1));
    assert_durable_seven_token_debit(&file, &seed, writer).await;
    server.abort();

    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(
        matches!(&results[..], [(true, Selected::Failure(failure), _), (true, Selected::Success, None)] if failure.status == 429),
        "{results:?}"
    );
    chat_rejection::assert_owner_429(results[0].2.as_ref());
}

/// How the store changes credential B while attempt A is pending.
#[derive(Clone, Copy, Debug)]
enum Change {
    Removed,
    Disabled,
    Rotated,
}

/// Design §11 (L2f review finding 1): every pick reads the store's current credentials
/// (old `select_ranked` over `inner.creds`, 546ca49d runtime/state.rs:2467-2478). While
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

/// Design §11 (L2f review finding 2): a request selects under the `routing` of the
/// version it was admitted under (old `Lease::policy`). While its body arrives, a
/// publication excludes A, or puts B first; the request is still served by A, and the
/// next request follows the published routing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_changing_the_routing_leaves_the_running_request_on_its_own() {
    use tokio::io::AsyncWriteExt as _;
    for (name, published) in [
        (
            "exclude",
            "  providers:\n    order: [up-a, up-b]\n    exclude: [up-a]\n",
        ),
        ("order", "  providers:\n    order: [up-b, up-a]\n"),
    ] {
        let a = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
        let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
        let entries = two_entries(&a.url(), &b.url());
        let text = format!("{entries}routing:\n  session-affinity: false\n  providers:\n    order: [up-a, up-b]\n");
        let (rt, addr, server) = serving(&text).await;
        let early = admitted(&rt, addr).await;
        publish(
            &rt,
            &format!("{entries}routing:\n  session-affinity: false\n{published}"),
        );
        let status = finish(early).await;
        assert!(status.contains(" 200 "), "{name}: {status}");
        assert_eq!(
            (a.requests(), b.requests()),
            (1, 0),
            "{name}: the admitted request used the later routing"
        );
        let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
        later
            .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
            .await
            .unwrap();
        let status = status_line(&mut later).await;
        assert!(status.contains(" 200 "), "{name}: {status}");
        assert_eq!(
            (a.requests(), b.requests()),
            (1, 1),
            "{name}: the next request follows the published routing"
        );
        server.abort();
        let _ = server.await;
        rt.finish_shutdown().await.unwrap();
    }
}

/// Design §11 (L2f review finding 3): a request resolves its model in the registry of its
/// own configuration. While its body arrives, a publication turns on
/// `force-model-prefix`, which removes the bare name `up-model` (only `edge/up-model`
/// stays); the admitted request still resolves the bare name, the next one does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_publication_changing_the_prefix_mapping_leaves_the_running_request_on_its_registry() {
    use tokio::io::AsyncWriteExt as _;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, prefix: edge, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&entries).await;
    let early = admitted(&rt, addr).await;
    publish(&rt, &format!("{entries}routing:\n  force-model-prefix: true\n"));
    assert!(
        rt.registry().providers("up-model").is_empty(),
        "the published registry hides the bare name"
    );
    let status = finish(early).await;
    assert!(
        status.contains(" 200 "),
        "the admitted request lost its bare model name: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let status = status_line(&mut later).await;
    assert!(
        status.contains(" 400 "),
        "the next request resolves under the published registry: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// A credential added during the upload is live, but does not add a model to the admitted view.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credential_reload_during_upload_does_not_expand_the_admitted_registry() {
    use tokio::io::AsyncWriteExt as _;
    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: up-model}}]}}\n",
        upstream.url()
    );
    let (rt, addr, server) = serving(&entries).await;
    let creds: Vec<_> = rt.store.snapshot().iter().map(|c| c.as_ref().clone()).collect();
    rt.store.reconcile(Vec::new());
    let early = admitted(&rt, addr).await;
    rt.store.reconcile(creds);
    assert!(!rt.registry().providers("up-model").is_empty());
    let status = finish(early).await;
    assert!(
        status.contains(" 400 "),
        "upload picked up a later model registration: {status}"
    );
    assert_eq!(upstream.requests(), 0);
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let status = status_line(&mut later).await;
    assert!(
        status.contains(" 200 "),
        "new admission lost the live registration: {status}"
    );
    assert_eq!(upstream.requests(), 1);
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// Publication affects response-header forwarding for later requests only.
#[tokio::test]
async fn a_publication_changing_header_passthrough_leaves_the_request_on_its_snapshot() {
    use tokio::io::AsyncWriteExt as _;
    let reply = stream_upstream::Reply::json(REPLY).header("x-upstream-probe", "seen");
    let upstream = stream_upstream::StreamUpstream::start([reply.clone(), reply]).await;
    let entries = two_entries(&upstream.url(), &upstream.url());
    let (rt, addr, server) = serving(&entries).await;
    let mut early = admitted(&rt, addr).await;
    publish(&rt, &format!("{entries}requests:\n  passthrough-headers: true\n"));
    early.write_all(&BODY.as_bytes()[10..]).await.unwrap();
    let early = response_text(&mut early).await;
    assert!(early.starts_with("HTTP/1.1 200 "));
    assert!(!early.contains("x-upstream-probe: seen"));
    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    later
        .write_all(format!("{}{BODY}", head(BODY)).as_bytes())
        .await
        .unwrap();
    let later = response_text(&mut later).await;
    assert!(later.starts_with("HTTP/1.1 200 "));
    assert!(later.contains("x-upstream-probe: seen"));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

/// Design §11 (L2f review finding 1, dispatch half): each further model of an alias pool is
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
                .reject_tokens(&c.id, &candidate::token_fingerprint(c));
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_uses_the_routing_snapshot_taken_before_reading_the_body() {
    use tokio::io::AsyncWriteExt as _;
    const MODEL: &str = "claude-sonnet-4-5-20250929";
    const BODY: &str =
        r#"{"model":"claude-sonnet-4-5-20250929","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
    const ANSWER: &str = r#"{"id":"msg_test","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[{"type":"text","text":"old routing"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":3}}"#;
    let a = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(ANSWER)]).await;
    let b = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(ANSWER)]).await;
    let entries = format!(
        "api-keys:\n  claude:\n    - {{name: first, base-url: '{}', keys: [{{api-key: key-a, models: [{{name: {MODEL}}}]}}]}}\n    - {{name: second, base-url: '{}', keys: [{{api-key: key-b, models: [{{name: {MODEL}}}]}}]}}\n",
        a.url(),
        b.url()
    );
    let (rt, addr, server) = serving(&format!(
        "{entries}routing:\n  providers:\n    order: [first, second]\n"
    ))
    .await;
    let mut early = admitted_to(&rt, addr, "/v1/messages", BODY).await;
    publish(&rt, &format!("{entries}routing:\n  providers:\n    exclude: [first]\n"));
    early.write_all(&BODY.as_bytes()[10..]).await.unwrap();
    let status = status_line(&mut early).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!((a.requests(), b.requests()), (1, 0));

    let mut later = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = head(BODY).replacen("/v1/chat/completions", "/v1/messages", 1);
    later.write_all(format!("{head}{BODY}").as_bytes()).await.unwrap();
    let status = status_line(&mut later).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!((a.requests(), b.requests()), (1, 1));
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}

#[test]
fn uncatalogued_selection_compares_values_and_bounds_each_exchange() {
    let mut models = Uncatalogued::default();
    assert_eq!(models.ordinal(&Arc::from("a")), Some(1));
    assert_eq!(models.ordinal(&Arc::from("b")), Some(2));
    assert_eq!(models.ordinal(&Arc::from("a")), Some(1));
    assert_eq!(Uncatalogued::default().ordinal(&Arc::from("b")), Some(1));
    for i in 2..32 {
        assert_eq!(models.ordinal(&Arc::from(i.to_string())), Some(i + 1));
    }
    assert_eq!(models.ordinal(&Arc::from("new")), None);
    let mut bytes = Uncatalogued::default();
    assert_eq!(bytes.ordinal(&Arc::from("a".repeat(65536))), Some(1));
    assert_eq!(bytes.ordinal(&Arc::from("b")), None);
}
