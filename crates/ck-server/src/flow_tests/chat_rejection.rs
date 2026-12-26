use std::sync::Arc;
use std::time::Duration;

use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use super::{
    BOOM, Config, DataControl, OWNER_RESULTS, OwnerFact, REPLY, Runtime, Selected, head, response_text, stream_upstream,
};

use crate::testing::Counts;

const WAIT: Duration = Duration::from_secs(10);

/// A runtime whose client key `demo-key` (`key-2`) has a limit of 100 tokens.
pub(super) async fn configured_quota_runtime(
    dir: &tempfile::TempDir,
    entries: &str,
    providers: &str,
) -> (Arc<Counts>, ck_quota::Writer, Arc<Runtime>) {
    let db = crate::store::credential_store::CredentialDb::initialize(Arc::new(
        crate::testing::config_store(&dir.path().join("cooker.db")).unwrap(),
    ))
    .unwrap();
    let counts = Arc::new(Counts::default());
    let (quota, writer) = ck_quota::start(counts.clone(), Arc::new(ck_quota::TokioClock))
        .await
        .unwrap();
    let mut config = Config::parse(&format!(
        "{entries}access:\n  api-keys: [plain-key, {{key: demo-key, limit: {{tokens: 100, reset: never}}}}]\nrouting:\n  session-affinity: false\n  providers:\n    order: [{providers}]\n"
    ))
    .unwrap();
    config.auth_dir = db.auth_dir();
    let credentials = ck_provider::credentials::from_config(&config);
    let control = Arc::new(DataControl::new(
        Arc::new(config),
        quota,
        ck_data_control::RequestIds::new(16),
    ));
    let streams = ck_stream::Store::open(ck_stream::Config::from_environment().unwrap()).unwrap();
    let rt = Runtime::new(control, streams, credentials, db).unwrap();
    (counts, writer, rt)
}

pub(super) fn charged_chat_reply() -> String {
    REPLY
        .replace(r#""id":"c""#, r#""id":"c","created":1710000000"#)
        .replace(r#""total_tokens":5"#, r#""total_tokens":7"#)
        .replace(r#""completion_tokens":2"#, r#""completion_tokens":4"#)
}

pub(super) async fn start_owner_chat(
    rt: &Arc<Runtime>,
    body: &str,
) -> (tokio::net::TcpStream, tokio::task::JoinHandle<std::io::Result<()>>) {
    assert!(rt.observation.get().is_none());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::observability::api::router(rt, crate::routes::router(Arc::clone(rt)));
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = head(body).replace("host: x\r\n", "host: x\r\nauthorization: Bearer demo-key\r\n");
    client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
    (client, server)
}

pub(super) async fn assert_chat_success(client: &mut tokio::net::TcpStream, reply: &str) {
    let response = response_text(client).await;
    let (headers, body) = response.split_once("\r\n\r\n").unwrap();
    assert!(headers.starts_with("HTTP/1.1 200 "), "{:?}", headers.lines().next());
    let body = if headers.lines().any(|line| line == "transfer-encoding: chunked") {
        let (size, chunk) = body.split_once("\r\n").unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        assert_eq!(&chunk[size..], "\r\n0\r\n\r\n");
        &chunk[..size]
    } else {
        body
    };
    assert!(
        serde_json::from_str::<serde_json::Value>(body).unwrap()
            == serde_json::from_str::<serde_json::Value>(reply).unwrap(),
        "client success body changed"
    );
}

pub(super) async fn assert_seven_tokens_are_saved(counts: &Counts, writer: ck_quota::Writer) {
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 7);
}

pub(super) fn assert_owner_429(fact: Option<&OwnerFact>) {
    let (correlation, ordinal, rejection) =
        fact.expect("missing sent 429 at Lease result owner (retry, wire and durable debit passed)");
    assert_eq!(uuid::Uuid::parse_str(correlation).unwrap().get_version_num(), 7);
    assert_eq!(*ordinal, 1);
    assert_eq!(
        *rejection,
        serde_json::json!({"origin":"provider", "phase":"before_output", "terminal":"rejected", "status":429})
    );
}

#[tokio::test]
async fn chat_alias_retry_notes_provider_429_before_completing_success() {
    let reply = charged_chat_reply();
    let upstream = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::status(429, "application/json", BOOM),
        stream_upstream::Reply::json(reply.clone()),
    ])
    .await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: m1, alias: pool}}, {{name: m2, alias: pool}}]}}\n",
        upstream.url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    let body = r#"{"model":"pool","messages":[{"role":"user","content":"hi"}]}"#;
    let (mut client, server) = start_owner_chat(&rt, body).await;
    assert_chat_success(&mut client, &reply).await;

    assert_eq!(upstream.requests(), 2);
    let captured = upstream.captured();
    assert_eq!(captured.len(), 2);
    let model = |i: usize| {
        serde_json::from_slice::<serde_json::Value>(&captured[i].body).expect("invalid upstream request JSON")["model"]
            .clone()
    };
    let (first, second) = (model(0), model(1));
    assert!(
        (first == "m1" && second == "m2") || (first == "m2" && second == "m1"),
        "upstream bodies did not select both configured pool models"
    );
    assert_seven_tokens_are_saved(&counts, writer).await;
    server.abort();

    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(
        matches!(&results[..], [(false, Selected::Failure(failure), _), (true, Selected::Success, None)] if failure.status == 429),
        "expected nonfinal provider 429 and clean final success at the lease owner"
    );
    assert_owner_429(results[0].2.as_ref());
}

#[tokio::test]
async fn a_refused_attempt_is_settled_before_the_next_dispatch() {
    let release = Arc::new(tokio::sync::Notify::new());
    let reply = charged_chat_reply();
    let upstream = stream_upstream::StreamUpstream::start([
        stream_upstream::Reply::status(429, "application/json", BOOM).pause_reply(release.clone()),
        stream_upstream::Reply::json(reply.clone()),
    ])
    .await;
    let entries = format!(
        "api-keys:\n  openai-compatibility:\n    - {{name: up-a, base-url: '{}/v1', keys: [{{api-key: key-a}}], models: [{{name: m1, alias: pool}}, {{name: m2, alias: pool}}]}}\n",
        upstream.url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (_, writer, rt) = configured_quota_runtime(&dir, &entries, "up-a").await;
    let gate = |field: &std::sync::Mutex<Option<crate::testing::DispatchGate>>| {
        let (ready, held) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        *field.lock().unwrap() = Some(crate::testing::DispatchGate { ready, release });
        (held, resume)
    };
    let body = r#"{"model":"pool","messages":[{"role":"user","content":"hi"}]}"#;
    let (mut client, server) = start_owner_chat(&rt, body).await;
    tokio::time::timeout(WAIT, upstream.received(0)).await.unwrap();
    // The first attempt is past its dispatch: the dispatch gate is for the next one.
    let (settling, settle) = gate(&rt.before_settlement);
    let (mut dispatching, dispatch) = gate(&rt.before_dispatch);
    release.notify_one();
    tokio::time::timeout(WAIT, settling).await.unwrap().unwrap();
    // The runtime has one thread: these yields run every task that is ready.
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(
        dispatching.try_recv().is_err(),
        "the next dispatch began before the settlement"
    );
    settle.send(()).unwrap();
    tokio::time::timeout(WAIT, dispatching).await.unwrap().unwrap();
    dispatch.send(()).unwrap();
    assert_chat_success(&mut client, &reply).await;
    assert_eq!(upstream.requests(), 2);
    server.abort();
    writer.shutdown().await.unwrap();
}
