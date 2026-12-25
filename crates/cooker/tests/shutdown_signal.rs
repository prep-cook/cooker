//! SIGTERM in the real binary logs one stable line and exits 0. The container gate
//! relies on that line to tell a stop from a server that exited on its own. That test uses
//! cloud-deploy standby, so no listener or network starts. The others hold a response open
//! past the time a shutdown gives it, through a real client and a local mock upstream.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;

use http::{chat, request_head};
use mock::{Mock, Reply, chunk, usage_chunk};
use service::Service;

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const CLIENT_KEY: &str = "demo-key";
const UNINITIALIZED_KEY: &str = "other-key";
const LEGACY_KEY: &str = "legacy-key";
const UPSTREAM_KEY: &str = "sk-mock-upstream";
const WAIT: Duration = Duration::from_secs(15);
/// The time a shutdown gives responses in these tests.
const LIMIT: Duration = Duration::from_secs(1);
/// Shorter than [`WAIT`], after which the mock upstream stops holding its reply.
const EXIT: Duration = Duration::from_secs(10);

#[test]
fn sigterm_logs_the_received_signal_and_exits_cleanly() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cooker"))
        .args(["--config", "config.yaml"])
        .current_dir(root)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", root)
        .env("CK_DEPLOY", "cloud")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();
    for line in lines.by_ref() {
        let line = line.unwrap();
        let standing_by = line.contains("standing by for configuration");
        seen.push(line);
        if standing_by {
            break;
        }
    }
    assert!(seen.last().is_some_and(|line| line.contains("standing by")), "{seen:?}");
    // The handler installs right after the standby line is logged.
    std::thread::sleep(Duration::from_millis(300));
    let kill = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    seen.extend(lines.map(Result::unwrap));
    let status = child.wait().unwrap();
    assert!(status.success(), "{status:?} {seen:?}");
    assert_eq!(
        seen.iter()
            .filter(|line| line.contains("shutdown signal received: SIGTERM"))
            .count(),
        1,
        "{seen:?}"
    );
}

fn running(mock: &Mock) -> Service {
    let mut service = Service::new(mock);
    service.drain_limit = Some(LIMIT.as_millis() as u64);
    service.quota_init(100);
    service.start();
    service
}

fn send(service: &Service, stream: bool) -> TcpStream {
    let body = chat(stream);
    let mut client = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    let head = request_head(service.port, Some(CLIENT_KEY), body.len());
    client.write_all(format!("{head}{body}").as_bytes()).unwrap();
    client
}

/// SIGTERM, then a clean exit that did not come before the limit.
fn stop(service: &mut Service) {
    let signalled = Instant::now();
    service.send_term();
    assert!(service.wait_exit(EXIT).success(), "{}", service.log());
    assert!(signalled.elapsed() >= LIMIT, "{:?}", signalled.elapsed());
}

/// The upstream sends one event, which reports 7 tokens, and then nothing. The client stays
/// connected.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug drain limit")]
fn a_stream_that_never_ends_is_cut_and_charged() {
    let mut first: serde_json::Value = serde_json::from_str(&chunk("Hel", false)).unwrap();
    first["usage"] = serde_json::json!({"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7});
    let mock = Mock::start(vec![Reply::Sse {
        events: vec![first.to_string(), "[DONE]".into()],
        hold_before: Some(1),
        truncate: false,
    }]);
    let mut service = running(&mock);
    let mut client = send(&service, true);
    let mut seen = Vec::new();
    while !String::from_utf8_lossy(&seen).contains("Hel") {
        let mut buf = [0; 4096];
        let n = client.read(&mut buf).unwrap();
        assert!(n > 0, "closed before the first event");
        seen.extend_from_slice(&buf[..n]);
    }
    stop(&mut service);
    client.read_to_end(&mut seen).unwrap();
    let seen = String::from_utf8_lossy(&seen);
    assert!(!seen.contains("[DONE]"), "{seen}");
    assert!(
        !seen.ends_with("\r\n0\r\n\r\n"),
        "the body must not look complete: {seen}"
    );
    assert_eq!(service.remaining(), 93, "{}", service.log());
}

/// No response headers for a buffered and for a streamed request, and headers without an
/// event: each client gets the shutdown's error.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug drain limit")]
fn a_request_the_upstream_never_answers_gets_an_error() {
    let mock = Mock::start(vec![
        Reply::HeldJson(200, "{}".into()),
        Reply::HeldJson(200, "{}".into()),
        Reply::Sse {
            events: vec![chunk("Hel", true)],
            hold_before: Some(0),
            truncate: false,
        },
    ]);
    let mut service = running(&mock);
    let mut clients = Vec::new();
    for (i, stream) in [false, true, true].into_iter().enumerate() {
        clients.push(send(&service, stream));
        let sent = Instant::now();
        while mock.seen().len() <= i {
            assert!(sent.elapsed() < WAIT, "request {i} never reached the upstream");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    stop(&mut service);
    for (i, mut client) in clients.into_iter().enumerate() {
        let mut answer = String::new();
        client.read_to_string(&mut answer).unwrap();
        assert!(answer.starts_with("HTTP/1.1 503 "), "{i}: {answer}");
        assert!(answer.contains("stream.shutdown"), "{i}: {answer}");
    }
    assert_eq!(service.remaining(), 100, "{}", service.log());
}

/// The whole answer is there, but the client does not read it and the send buffer is full.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug drain limit")]
fn a_client_that_stopped_reading_does_not_hold_the_exit() {
    let mut events = vec![chunk(&"x".repeat(128 << 10), false); 32];
    events.extend([chunk("", true), usage_chunk(5, 2, 7), "[DONE]".into()]);
    let mock = Mock::start(vec![Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    }]);
    let mut service = running(&mock);
    let _client = send(&service, true);
    service.wait_remaining(93);
    stop(&mut service);
    assert_eq!(service.remaining(), 93, "{}", service.log());
}
