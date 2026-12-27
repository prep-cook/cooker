//! A received usage frame still settles if an interrupted write prevents delivery.

use super::*;
use ck_data_control::KeyRecord;
use ck_provider::codex::CodexExecutor;
use ck_provider::exec_session::LiveUpstream;
use tokio::sync::oneshot;

struct Client(Option<oneshot::Receiver<()>>);
impl ClientRead for Client {
    async fn recv(&mut self) -> Option<Frame> {
        self.0.as_mut().expect("read after disconnect").await.unwrap();
        self.0 = None;
        None
    }
}

struct Blocked(Option<oneshot::Sender<()>>);
impl ClientWrite for Blocked {
    async fn send(&mut self, _frame: Frame) -> Result<(), ()> {
        self.0.take().unwrap().send(()).unwrap();
        std::future::pending().await
    }
    async fn refuse(&mut self, _: Refusal) -> Result<(), ()> {
        panic!("unexpected refusal")
    }
}

#[derive(Default)]
struct UpstreamClose(Arc<std::sync::Mutex<Vec<Frame>>>);
impl FrameSink for UpstreamClose {
    async fn send(&mut self, frame: Frame) -> Result<(), ExecError> {
        self.0.lock().unwrap().push(frame);
        Ok(())
    }
}

#[tokio::test]
async fn realtime_disconnect_during_write_settles_buffered_usage() {
    settles_buffered_usage(false).await;
}

#[tokio::test]
async fn realtime_disconnect_during_write_settles_buffered_usage_after_partial_projection() {
    settles_buffered_usage(true).await;
}

async fn fixture() -> (Arc<Runtime>, Credential) {
    let config =
        ck_config::Config::parse("access: {api-keys: [{key: fixture-key, limit: {tokens: 100, reset: never}}]}\n")
            .unwrap();
    let credential = Credential::from_file(
        std::path::Path::new("/fake"),
        std::path::Path::new("/fake/codex.json"),
        serde_json::json!({"type":"codex","access_token":"mock"})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap();
    let executor = CodexExecutor::new()
        .unwrap()
        .with_live_endpoints("http://127.0.0.1:1", "ws://127.0.0.1:1");
    let rt = crate::realtime::fixture::realtime_test_runtime(config, vec![credential.clone()], executor).await;
    (rt, credential)
}

async fn settles_buffered_usage(usage_fits: bool) {
    use futures_util::stream;
    let (rt, credential) = fixture().await;
    let request = Arc::new(rt.control.admit(KeyRecord::Key("key-1")).unwrap());
    let mut session = open(&rt, "rt_pending", &request.id().to_string(), Events::Realtime, None).unwrap();
    let held = session.hold();
    let buffered = r#"{"type":"response.done","response":{"id":"buffered","status":"completed","status_details":{"reason":"rrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrrr","error":{"type":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee","code":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"}},"usage":{"output_tokens":2}}}"#;
    let prior = Frame::Text(Bytes::from(buffered.replace("output_tokens\":2", "output_tokens\":1")));
    fill_before_buffered(&mut session, &held, &prior, usage_fits);
    let buffered = Frame::Text(Bytes::from_static(buffered.as_bytes()));
    let capacity = rt.streams().capacity_frames();
    let mut other = rt.streams().create().unwrap();
    let pin = other
        .begin_scratch((capacity - rt.streams().used_frames()) as usize * ck_stream::FRAME_BYTES)
        .unwrap();
    assert_eq!(rt.streams().used_frames(), capacity);
    let (blocked, writing) = oneshot::channel();
    let (received, disconnect) = oneshot::channel();
    let frames = stream::once(async { Frame::Binary(Bytes::from_static(b"blocked")) })
        .chain(stream::once(async move {
            writing.await.unwrap();
            received.send(()).unwrap();
            buffered
        }))
        .chain(stream::poll_fn(|_| panic!("read past the buffered upstream frame")))
        .boxed();
    let sink = UpstreamClose::default();
    let sent = sink.0.clone();
    let ended = tokio::time::timeout(
        Duration::from_secs(2),
        sessions::run(
            session,
            LiveUpstream { sink, frames },
            Client(Some(disconnect)),
            Blocked(Some(blocked)),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("disconnect must drop the pending write without reading again");
    assert_eq!(ended.end, End::ClientGone);
    assert_eq!(ended.counters, Ok(()));
    assert!(matches!(&sent.lock().unwrap()[..], [Frame::Close(Some(close))] if close.code == 1001));
    drop(pin);
    other.finish(Terminal::Gone);
    assert_eq!(usage_records(&rt, &held).await, 1 + usize::from(usage_fits));
    let unpublished = ended.buffered_usage.is_some();
    let opened = Opened {
        rt: rt.clone(),
        settings: Realtime::default(),
        events: Events::Realtime,
        model: None,
        upstream_model: "gpt-realtime".into(),
        credential: Arc::new(credential),
        call_id: None,
        facts: facts(request),
        hangup: CancellationToken::new(),
    };
    let log = settle_log(opened, ended, held).await;
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 2);
    assert_eq!(unpublished, !usage_fits);
    assert!(log.contains("cause=\"client_gone\""), "{log}");
    assert!(
        log.contains("buffered_projection_failure=Some(StorageExhausted)"),
        "{log}"
    );
    assert_eq!(rt.control.quota().revisions().live, 1);
    assert_eq!(rt.streams().used_frames(), 0);
}

async fn settle_log(opened: Opened, ended: Ended, held: sessions::Held) -> String {
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let settings = opened.settings;
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _scope = tracing::subscriber::set_default(subscriber);
    settle_and_log(
        opened,
        Instant::now(),
        "rt_pending",
        ended,
        Some(held),
        None,
        Transport::Socket(Liveness::default(), settings),
    )
    .await;
    String::from_utf8(log.0.lock().unwrap().clone()).unwrap()
}

async fn usage_records(rt: &Runtime, held: &sessions::Held) -> usize {
    let mut reader = rt.streams().reader(held.stream().id(), 0).unwrap();
    let mut usage = 0;
    loop {
        match reader.next().await {
            Some(ck_stream::Read::Record(lease)) => {
                usage += usize::from(lease.record().kind == ck_provider::codec::event::Kind::Usage as u32);
            }
            Some(ck_stream::Read::Terminal(terminal)) => {
                assert_eq!(terminal, Terminal::ClientDisconnected);
                return usage;
            }
            None => panic!("ended stream has no terminal"),
        }
    }
}

fn facts(request: Arc<RequestContext>) -> Facts {
    Facts {
        clock: Default::default(),
        request,
        caller: Caller {
            principal: String::new(),
            source: "",
            provider: String::new(),
        },
        models: None,
        method: Method::GET,
        endpoint: "/v1/realtime".into(),
        model: "gpt-realtime".into(),
        selection: ("fresh", "codex".into()),
        headers: HeaderMap::new(),
    }
}

fn fill_before_buffered(
    session: &mut sessions::Session<realtime::Session>,
    held: &sessions::Held,
    prior: &Frame,
    usage_fits: bool,
) {
    let offset = || held.stream().committed().offset as usize;
    let first = offset();
    session.upstream(prior).unwrap();
    let records = offset() - first;
    // Leave enough room for the usage record alone in the partial-publication case.
    let room = if usage_fits { records - 256 } else { 256 };
    let fill = Frame::Text(Bytes::from_static(
        br#"{"type":"session.created","session":{"id":"mock"}}"#,
    ));
    while offset() < ck_stream::FRAME_BYTES - room {
        session.upstream(&fill).unwrap();
    }
}
