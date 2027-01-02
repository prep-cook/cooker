//! Tests of the shared inference flow, and the loopback service its submodules share.

use std::time::Duration;

use super::*;

#[path = "flow_tests/antigravity_errors.rs"]
mod antigravity_errors;

#[path = "flow/candidates_tests.rs"]
mod candidate_tests;
#[path = "flow_tests/codex_count.rs"]
mod codex_count;
#[path = "flow_tests/continue_media.rs"]
mod continue_media;
#[path = "flow/credits_tests.rs"]
mod credit_tests;
#[path = "flow/router/tests.rs"]
mod model_router_tests;
#[path = "../tests/support/stream_upstream.rs"]
pub(super) mod stream_upstream;

/// The upstream slot is released only when the execution really ends: a client that asked for a
/// resumable stream and disconnects closes only its reader. The attempt's task, which owns the
/// upstream body and the selection `Lease`, keeps reading until the upstream body ends, and only
/// then ends and reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resumable_clients_disconnect_keeps_the_upstream_attempt_until_its_body_ends() {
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
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\nx-ck-stream-cursor: v1.e.0\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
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
#[path = "flow_tests/reasoning_recover.rs"]
mod reasoning_recover;
#[path = "flow_tests/transcription.rs"]
mod transcription;
#[path = "flow_tests/xai_trigger.rs"]
mod xai_trigger;

#[tokio::test]
async fn maker_listings_admit_a_dollar_limited_key() {
    use tokio::io::AsyncWriteExt as _;

    let upstream = stream_upstream::StreamUpstream::start([stream_upstream::Reply::json(REPLY)]).await;
    let (rt, addr, server) = serving(&format!(
        "access: {{api-keys: [{{key: held, limit: {{usd: 1, reset: never}}}}]}}
api-keys:
  openai-compatibility:
    - name: dschat
      base-url: '{}/v1'
      keys: [{{api-key: fixture}}]
      models: [{{name: deepseek-flash}}]
",
        upstream.url()
    ))
    .await;
    let body = BODY.replace("up-model", "deepseek-flash");
    let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = head(&body).replace("host: x\r\n", "host: x\r\nauthorization: Bearer held\r\n");
    client.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
    let reply = response_text(&mut client).await;
    assert!(reply.starts_with("HTTP/1.1 200 "), "{reply}");
    assert_eq!(upstream.requests(), 1);
    assert_eq!(rt.control.quota().standing("key-1").unwrap().used, 1_650);
    server.abort();
}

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

/// The results leases reported on this thread, and whether each was the lease's last.
type OwnerResults = Vec<(bool, Selected)>;

// Only current-thread tests opt in.
thread_local! {
    static OWNER_RESULTS: std::cell::RefCell<Option<OwnerResults>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn observe_result(reported: bool, outcome: &Selected) {
    OWNER_RESULTS.with_borrow_mut(|probe| {
        if let Some(results) = probe {
            results.push((reported, outcome.clone()));
        }
    });
}

#[path = "flow_tests/chat_rejection.rs"]
mod chat_rejection;
#[path = "flow_tests/claude_parameters.rs"]
mod claude_parameters;
#[path = "flow_tests/claude_prefix_drop.rs"]
mod claude_prefix_drop;
#[path = "flow_tests/client_delivery.rs"]
mod client_delivery;
#[path = "flow_tests/client_leaves.rs"]
mod client_leaves;
#[path = "flow_tests/codex_bootstrap.rs"]
mod codex_bootstrap;
#[path = "flow_tests/credential_changes.rs"]
mod credential_changes;
#[path = "flow_tests/departed_upstreams.rs"]
mod departed_upstreams;
#[path = "flow_tests/early_failure.rs"]
mod early_failure;
#[path = "flow_tests/error_events.rs"]
mod error_events;
#[path = "flow_tests/gemini_compaction.rs"]
mod gemini_compaction;
#[path = "flow_tests/gemini_search.rs"]
mod gemini_search;
#[path = "flow_tests/image_prices.rs"]
mod image_prices;
#[path = "flow_tests/key_policy.rs"]
mod key_policy;
#[path = "flow_tests/live_evict.rs"]
mod live_evict;
#[path = "flow_tests/long_context.rs"]
mod long_context;
#[path = "flow_tests/native_terminal.rs"]
mod native_terminal;
#[path = "flow_tests/probe_recheck.rs"]
mod probe_recheck;
#[path = "flow_tests/reasoning_claude.rs"]
mod reasoning_claude;
#[path = "flow_tests/reasoning_effort.rs"]
mod reasoning_effort;
#[path = "flow_tests/refusal.rs"]
mod refusal;
#[path = "flow_tests/request_ingress.rs"]
mod request_ingress;
#[path = "flow_tests/request_snapshot.rs"]
mod request_snapshot;
#[path = "flow_tests/responses_count.rs"]
mod responses_count;
#[path = "flow_tests/resume_asked.rs"]
mod resume_asked;
#[path = "flow_tests/retry_wait.rs"]
mod retry_wait;
#[path = "flow_tests/session_callers.rs"]
mod session_callers;
#[path = "flow_tests/undispatched.rs"]
mod undispatched;
#[path = "flow_tests/websocket_drain.rs"]
mod websocket_drain;
#[path = "flow_tests/xai_count.rs"]
mod xai_count;
#[path = "flow_tests/xai_errors.rs"]
mod xai_errors;
#[path = "flow_tests/xai_names.rs"]
mod xai_names;

#[tokio::test]
async fn a_provider_429_ends_its_lease_before_the_next_credential_serves() {
    use chat_rejection::{
        assert_chat_success, assert_seven_tokens_are_saved, charged_chat_reply, configured_quota_runtime,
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
    let (counts, writer, rt) = configured_quota_runtime(&dir, &two_entries(&a.url(), &b.url()), "up-a, up-b").await;
    let (mut client, server) = start_owner_chat(&rt, BODY).await;
    tokio::time::timeout(Duration::from_secs(10), a.received(0))
        .await
        .unwrap();
    assert_eq!(b.requests(), 0);
    release.notify_one();
    assert_chat_success(&mut client, &reply).await;
    assert_eq!((a.requests(), b.requests()), (1, 1));
    assert_seven_tokens_are_saved(&counts, writer).await;
    server.abort();

    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(
        matches!(&results[..], [(true, Selected::Failure(failure)), (true, Selected::Success)] if failure.status == 429),
        "{results:?}"
    );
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
