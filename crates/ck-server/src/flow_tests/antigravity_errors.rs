use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime};

use serde_json::json;
use tokio::io::AsyncWriteExt as _;

use super::stream_upstream::{Reply, StreamUpstream};
use super::{Runtime, head, serving, status_line};

const MODEL: &str = "gemini-3-flash";
const CONFIG: &str = "routing:
  retry: {request-retry: 0}
  cooldown: {transient-error-cooldown-seconds: 1}";
const NOT_FOUND: &str = r#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;
const ANSWER: &str =
    r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"finishReason":"STOP"}]}}"#;

fn add_account(rt: &Runtime, upstream: &StreamUpstream, priority: i64) -> String {
    let dir = &rt.config().auth_dir;
    let path = dir.join(format!("ag-{priority}.json"));
    let login = json!({"type":"antigravity", "access_token":format!("fake-access-{priority}"), "project_id":"p",
        "expired":"2099-01-01T00:00:00Z", "base_url":upstream.url(), "priority":priority});
    let credential = ck_provider::credentials::from_file(dir, &path, login.to_string().as_bytes())
        .unwrap()
        .unwrap();
    let id = credential.id.clone();
    assert!(rt.store.add_runtime(credential));
    id
}

async fn request(addr: SocketAddr, stream: bool) -> String {
    let body = json!({"model":MODEL, "stream":stream, "messages":[{"role":"user","content":"hi"}]}).to_string();
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    client
        .write_all(format!("{}{body}", head(&body)).as_bytes())
        .await
        .unwrap();
    status_line(&mut client).await
}

fn assert_hold(rt: &Runtime, id: &str, before: Instant, duration: Duration) {
    let wall = SystemTime::now();
    let records = rt
        .control
        .selector()
        .upstream()
        .records(id, "antigravity", before, wall);
    let [record] = records.as_slice() else {
        panic!("expected one hold: {records:?}");
    };
    assert_eq!(record.model, MODEL);
    assert_eq!(record.last_error.as_ref().unwrap().http_status, 404);
    let end = record.next_retry_after.unwrap();
    assert!(
        (wall + duration..=wall + duration + before.elapsed()).contains(&end),
        "{record:?}"
    );
}

async fn assert_recovers(error: Reply, success: Reply, stream: bool) {
    let upstream = StreamUpstream::start([error, success]).await;
    let (rt, addr, server) = serving(CONFIG).await;
    let id = add_account(&rt, &upstream, 0);

    let before = Instant::now();
    let status = request(addr, stream).await;
    assert!(status.contains(" 404 "), "{status}");
    assert_eq!(upstream.requests(), 1);
    let short = Duration::from_secs(1);
    assert_hold(&rt, &id, before, short);

    tokio::time::sleep(short).await;
    let status = request(addr, stream).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!(upstream.requests(), 2);
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn generic_http_not_found_allows_account_recovery() {
    assert_recovers(
        Reply::status(404, "application/json", NOT_FOUND),
        Reply::json(ANSWER),
        false,
    )
    .await;
}

#[tokio::test]
async fn generic_stream_not_found_allows_account_recovery() {
    assert_recovers(
        Reply::sse(format!("data: {NOT_FOUND}\n\n")),
        Reply::sse(format!("data: {ANSWER}\n\n")),
        true,
    )
    .await;
}

#[tokio::test]
async fn generic_stream_not_found_before_output_tries_the_next_account() {
    let first = StreamUpstream::start([Reply::sse(format!("data: {NOT_FOUND}\n\n"))]).await;
    let second = StreamUpstream::start([Reply::sse(format!("data: {ANSWER}\n\n"))]).await;
    let (rt, addr, server) = serving(CONFIG).await;
    add_account(&rt, &first, 10);
    add_account(&rt, &second, 0);

    let status = request(addr, true).await;
    assert!(status.contains(" 200 "), "{status}");
    assert_eq!((first.requests(), second.requests()), (1, 1));
    server.abort();
    rt.finish_shutdown().await.unwrap();
}

#[tokio::test]
async fn model_not_found_keeps_the_long_hold() {
    let with_reason = NOT_FOUND.replace(
        r#""status":"NOT_FOUND""#,
        r#""status":"NOT_FOUND","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"MODEL_DISABLED"}]"#,
    );
    let with_message = NOT_FOUND.replace(
        "Requested entity was not found.",
        "The requested model is not supported.",
    );
    for body in [with_reason, with_message] {
        let upstream = StreamUpstream::start([Reply::status(404, "application/json", body), Reply::json(ANSWER)]).await;
        let (rt, addr, server) = serving(CONFIG).await;
        let id = add_account(&rt, &upstream, 10);

        let before = Instant::now();
        let status = request(addr, false).await;
        assert!(status.contains(" 404 "), "{status}");
        assert_hold(&rt, &id, before, Duration::from_secs(12 * 60 * 60));
        let status = request(addr, false).await;
        assert!(!status.contains(" 200 "), "{status}");
        assert_eq!(upstream.requests(), 1);
        server.abort();
        rt.finish_shutdown().await.unwrap();
    }
}
