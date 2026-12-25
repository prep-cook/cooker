//! End-to-end tests of serving and quota: every test drives a spawned `cooker` child process
//! over HTTP and a local mock upstream (std-only HTTP/1.1).
//!
//! Observable surface these tests fix:
//! - `cooker --config <path>` serves; `cooker quota init --config <path> --ref <ref> --tokens <n>`
//!   creates a record while the service is stopped.
//! - `<quota.directory>/quota.json` is `{"format":1,"revision":N,"records":{"<ref>":{"remaining":R}}}`;
//!   `quota init` writes revision 1, and every settlement advances the revision by one.
//! - One log line per request with `key=value` fields `request_id`, `ref`, `route`, `target`,
//!   `charged`, `live_revision`, `saved_revision`, and `unreported` when no usage came back.
//! - Refusals use the OpenAI error envelope: 429 `insufficient_quota`, 503
//!   `quota_storage_unavailable`, 403 `quota_not_initialized`; 401 keeps the old text.
//! - Test seam: while the file named by `COOKER_TEST_SAVE_GATE` exists, the quota writer does
//!   not start a save (a save already running finishes). This is how a test blocks
//!   persistence without touching the process's internals. Debug builds only: under
//!   `--release` the tests that need it are ignored, and the binary ignores the variable.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::Duration;

#[path = "slice_chat/http.rs"]
mod http;
#[path = "slice_chat/mock.rs"]
mod mock;
#[path = "slice_chat/par_tokens.rs"]
mod par_tokens;
#[path = "slice_chat/par_tokens_state.rs"]
mod par_tokens_state;
#[path = "slice_chat/request_surface.rs"]
mod request_surface;
#[path = "slice_chat/service.rs"]
mod service;

use http::{
    assert_done, assert_error, assert_unauthorized, chat, chat_with_usage, header, post, post_incomplete, request_head,
    request_head_with,
};
use mock::{Mock, Reply, chunk, completion, sse, usage_chunk};
use service::{Service, field, number, running, upstream_body};

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const CLIENT_KEY: &str = "demo-key";
const UNINITIALIZED_KEY: &str = "other-key";
const LEGACY_KEY: &str = "legacy-key";
const UPSTREAM_KEY: &str = "sk-mock-upstream";
const WAIT: Duration = Duration::from_secs(15);

#[test]
fn stream_reaches_client_then_debits_reported_total() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert_eq!(seen[0].auth.as_deref(), Some("Bearer sk-mock-upstream"));
    assert!(
        !seen[0].body.contains(CLIENT_KEY),
        "the client key never reaches the upstream"
    );
    let sent = upstream_body(&seen[0]);
    assert_eq!(sent["model"], "up-model");
    assert_eq!(sent["stream_options"]["include_usage"], true);
    service.wait_remaining(93);
    assert_eq!(service.revision(), 2);
}

#[test]
fn client_without_usage_opt_in_gets_no_usage_chunk_but_is_charged() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    let reply = service.post(CLIENT_KEY, &chat(true));
    assert_done(&reply);
    assert!(
        !reply.body.contains("total_tokens"),
        "no aggregate usage chunk: {}",
        reply.body
    );
    assert_eq!(upstream_body(&mock.seen()[0])["stream_options"]["include_usage"], true);
    service.wait_remaining(93);
}

#[test]
fn client_with_usage_opt_in_gets_the_usage_chunk() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    let reply = service.post(CLIENT_KEY, &chat_with_usage());
    assert_done(&reply);
    assert!(reply.body.contains(r#""total_tokens":7"#), "{}", reply.body);
    service.wait_remaining(93);
    thread::sleep(Duration::from_millis(500));
    assert_eq!((service.remaining(), service.revision()), (93, 2), "charged once");
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]
fn non_stream_uses_a_buffered_upstream_and_debits_usage() {
    let mock = Mock::start(vec![completion(7)]);
    let service = running(&mock, 100);
    service.block_saves();
    let reply = service.post(CLIENT_KEY, &chat(false));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(header(&reply.head, "content-type").is_some_and(|v| v.starts_with("application/json")));
    assert_eq!(reply.json()["choices"][0]["message"]["content"], "Hello");
    let sent = upstream_body(&mock.seen()[0]);
    assert_eq!(sent["stream"], false);
    assert!(sent.get("stream_options").is_none(), "{sent}");
    assert_eq!(
        service.remaining(),
        100,
        "the response did not wait for the blocked save"
    );
    service.allow_saves();
    service.wait_remaining(93);
}

#[test]
fn refusal_does_not_wait_for_the_body() {
    // Exhausted.
    let mock = Mock::start(vec![]);
    let service = running(&mock, 0);
    assert_error(&post_incomplete(service.port, CLIENT_KEY), 429, "insufficient_quota");
    // Not initialized.
    assert_error(
        &post_incomplete(service.port, UNINITIALIZED_KEY),
        403,
        "quota_not_initialized",
    );
    assert!(mock.seen().is_empty());
    drop(service);
    // Persistence faulted.
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    service.make_data_read_only(true);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_probe(503, WAIT);
    assert_error(
        &post_incomplete(service.port, CLIENT_KEY),
        503,
        "quota_storage_unavailable",
    );
    assert_eq!(mock.seen().len(), 1);
}

/// Asks for a stream that runs to its end without its client.
const RESUMABLE: [(&str, &str); 1] = [("X-Ck-Stream-Cursor", "v1.e.0")];

#[test]
fn a_resumable_requests_disconnect_still_settles_once() {
    let mut reply = sse(Some(7));
    if let Reply::Sse { hold_before, .. } = &mut reply {
        *hold_before = Some(1);
    }
    let mock = Mock::start(vec![reply]);
    let mut service = running(&mock, 100);
    {
        let body = chat(true);
        let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream
            .write_all(request_head_with(service.port, Some(CLIENT_KEY), &RESUMABLE, body.len()).as_bytes())
            .unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&seen).contains(r#""content":"Hel""#) {
            let n = stream.read(&mut buf).unwrap();
            assert!(
                n > 0,
                "closed before the first content chunk: {}",
                String::from_utf8_lossy(&seen)
            );
            seen.extend_from_slice(&buf[..n]);
        }
    }
    thread::sleep(Duration::from_millis(200));
    mock.release();
    service.wait_remaining(93);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.revision(), 2, "one debit, one save");
    let lines = service.wait_lines("demo", 1);
    assert_eq!(
        lines
            .iter()
            .filter(|l| field(l, "charged").as_deref() == Some("7"))
            .count(),
        1,
        "{lines:?}"
    );
    // Guards released: nothing of the request keeps the shutdown waiting.
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn zero_balance_is_refused_without_upstream_call() {
    let mock = Mock::start(vec![]);
    let service = running(&mock, 0);
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 429, "insufficient_quota");
    assert!(mock.seen().is_empty());
    let lines = service.wait_lines("demo", 1);
    assert!(!service.log().contains(CLIENT_KEY), "{lines:?}");
}

#[test]
fn invalid_key_and_uninitialized_record_are_refused() {
    let mock = Mock::start(vec![]);
    let service = running(&mock, 100);
    assert_unauthorized(&service.post("wrong-key", &chat(true)), "Invalid API key");
    assert_unauthorized(&post(service.port, None, &chat(true)), "Missing API key");
    assert_error(
        &service.post(UNINITIALIZED_KEY, &chat(true)),
        403,
        "quota_not_initialized",
    );
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
}

#[test]
fn legacy_key_keeps_original_admission() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    assert_done(&service.post(LEGACY_KEY, &chat(true)));
    assert_eq!(mock.seen().len(), 1);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(
        (service.remaining(), service.revision()),
        (100, 1),
        "legacy keys are not limited"
    );
}

#[test]
fn missing_usage_charges_zero_and_is_marked() {
    let mock = Mock::start(vec![sse(None)]);
    let service = running(&mock, 100);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let lines = service.wait_lines("demo", 1);
    assert!(lines[0].contains("unreported"), "{lines:?}");
    assert_eq!(number(&lines[0], "charged"), 0);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.remaining(), 100);
}

#[test]
fn overspend_reaches_zero_then_refuses() {
    let mock = Mock::start(vec![sse(Some(8)), sse(Some(3))]);
    mock.rendezvous(2);
    let service = running(&mock, 5);
    let port = service.port;
    let replies: Vec<_> = (0..2)
        .map(|_| thread::spawn(move || post(port, Some(CLIENT_KEY), &chat(true))))
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    for reply in &replies {
        assert_done(reply);
    }
    service.wait_remaining(0);
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 429, "insufficient_quota");
    assert_eq!(mock.seen().len(), 2);
}

/// Many content chunks, then usage `total` and `[DONE]`. The finalizer's usage reader starts
/// at the stream's first record only after the producer ended, so it lags the client by
/// nearly the whole stream: without the completion gate the client reads `[DONE]` first.
fn long_sse(total: u64) -> Reply {
    let mut events = vec![chunk("Hel", false)];
    events.extend((0..3000).map(|_| chunk("a", false)));
    events.push(chunk("", true));
    events.push(usage_chunk(total, 0, total));
    events.push("[DONE]".into());
    Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    }
}

#[test]
fn the_client_finishes_only_after_the_in_memory_debit() {
    let mock = Mock::start(vec![long_sse(1), sse(Some(1))]);
    let service = running(&mock, 1);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    // The first response ended, so its debit is in memory: the balance is 0 now.
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 429, "insufficient_quota");
    assert_eq!(mock.seen().len(), 1, "the refused request never reached the upstream");
    service.wait_remaining(0);
}

#[test]
fn a_failure_with_usage_answers_only_after_the_in_memory_debit() {
    // Usage-only chunks deliver nothing to a client that did not opt in, so the attempt
    // fails before commitment; its usage is still charged, and its error answers after that.
    let mut events: Vec<String> = (0..3000).map(|_| usage_chunk(1, 0, 1)).collect();
    events.push(usage_chunk(1, 0, 1));
    let mock = Mock::start(vec![
        Reply::Sse {
            events,
            hold_before: None,
            truncate: true,
        },
        sse(Some(1)),
    ]);
    let service = running(&mock, 1);
    let reply = service.post(CLIENT_KEY, &chat(true));
    assert_ne!(reply.status, 200, "{}", reply.body);
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 429, "insufficient_quota");
    assert_eq!(mock.seen().len(), 1, "the refused request never reached the upstream");
    service.wait_remaining(0);
}

#[test]
fn a_truncated_committed_stream_ends_only_after_the_in_memory_debit() {
    // Content commits the stream; usage 1 arrives last, then the connection resets. The
    // client reads the body to its error frame, so its next request must see balance 0.
    let mut events = vec![chunk("Hel", false)];
    events.extend((0..3000).map(|_| chunk("a", false)));
    events.push(usage_chunk(1, 0, 1));
    let mock = Mock::start(vec![
        Reply::Sse {
            events,
            hold_before: Some(1),
            truncate: true,
        },
        sse(Some(1)),
    ]);
    let service = running(&mock, 1);
    let reply = http::post_committed(service.port, "/v1/chat/completions", CLIENT_KEY, &chat(true), || {
        mock.release()
    });
    assert_eq!(reply.status, 200, "committed at the first chunk");
    assert!(!reply.body.contains("[DONE]"));
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(
        last.starts_with(r#"data: {"error""#),
        "ends with an error frame: {last}"
    );
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 429, "insufficient_quota");
    assert_eq!(mock.seen().len(), 1, "the refused request never reached the upstream");
    service.wait_remaining(0);
}

#[test]
fn upstream_failure_is_not_charged_or_retried() {
    let mock = Mock::start(vec![Reply::Json(
        500,
        r#"{"error":{"message":"boom","type":"server_error"}}"#.into(),
    )]);
    let service = running(&mock, 100);
    let reply = service.post(CLIENT_KEY, &chat(true));
    assert_eq!(reply.status, 500, "{}", reply.body);
    assert_eq!(
        reply.json()["error"]["message"],
        "boom",
        "the upstream's error as before"
    );
    thread::sleep(Duration::from_millis(500));
    assert_eq!(mock.seen().len(), 1, "not retried");
    assert_eq!((service.remaining(), service.revision()), (100, 1));
}

#[test]
fn usage_before_truncation_is_charged_once() {
    let mock = Mock::start(vec![Reply::Sse {
        events: vec![chunk("Hel", false), usage_chunk(5, 2, 7)],
        hold_before: Some(1),
        truncate: true,
    }]);
    let service = running(&mock, 100);
    let reply = http::post_committed(service.port, "/v1/chat/completions", CLIENT_KEY, &chat(true), || {
        mock.release()
    });
    assert_eq!(reply.status, 200, "committed at the first chunk: {}", reply.body);
    assert!(!reply.body.contains("[DONE]"), "{}", reply.body);
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(
        last.starts_with(r#"data: {"error""#),
        "ends with an error frame: {}",
        reply.body
    );
    service.wait_remaining(93);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.revision(), 2, "charged once");
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]
fn response_does_not_wait_for_a_blocked_save() {
    let mock = Mock::start(vec![sse(Some(7)), sse(Some(7))]);
    let service = running(&mock, 100);
    service.block_saves();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let lines = service.wait_lines("demo", 2);
    let last = lines.last().unwrap();
    assert!(number(last, "saved_revision") < number(last, "live_revision"), "{last}");
    assert_eq!(service.remaining(), 100, "nothing saved while blocked");
    service.allow_saves();
    service.wait_remaining(86);
    assert_eq!(service.revision(), number(last, "live_revision"));
}

#[test]
fn save_failure_pauses_admission_until_recovered() {
    let mock = Mock::start(vec![sse(Some(7)), sse(Some(7))]);
    let service = running(&mock, 100);
    service.make_data_read_only(true);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_probe(503, WAIT);
    assert_error(&service.post(CLIENT_KEY, &chat(true)), 503, "quota_storage_unavailable");
    service.make_data_read_only(false);
    // The writer retries with a backoff capped at 30 s.
    service.wait_probe(400, Duration::from_secs(40));
    service.wait_remaining(93);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(86);
    assert_eq!(mock.seen().len(), 2);
}

#[test]
fn restart_restores_saved_balance() {
    let mock = Mock::start(vec![sse(Some(7)), sse(Some(7))]);
    let mut service = running(&mock, 100);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(93);
    assert!(service.terminate().success(), "{}", service.log());
    service.start();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(86);
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]
fn crash_before_persistence_restores_the_last_saved_balance() {
    let mock = Mock::start(vec![sse(Some(3)), sse(Some(3)), sse(Some(5))]);
    let mut service = running(&mock, 10);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(7);
    service.block_saves();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let lines = service.wait_lines("demo", 2);
    assert!(
        number(&lines[1], "saved_revision") < number(&lines[1], "live_revision"),
        "{lines:?}"
    );
    service.crash();
    service.allow_saves();
    assert_eq!(service.remaining(), 7);
    service.start();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    // 7 − 5 = 2; a lost-save state of 4 would saturate at 0, a fresh grant would leave 5.
    service.wait_remaining(2);
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "needs the debug save gate")]
fn shutdown_waits_for_the_running_save() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = running(&mock, 100);
    service.block_saves();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.send_term();
    thread::sleep(Duration::from_millis(1500));
    assert!(
        service.running(),
        "shutdown waits for the pending save:\n{}",
        service.log()
    );
    assert_eq!(service.remaining(), 100);
    service.allow_saves();
    assert!(service.wait_exit(WAIT).success(), "{}", service.log());
    assert_eq!((service.remaining(), service.revision()), (93, 2));
}

#[test]
fn secrets_stay_out_of_logs() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let line = service.wait_lines("demo", 1).remove(0);
    assert!(field(&line, "request_id").is_some(), "{line}");
    assert_eq!(field(&line, "route").as_deref(), Some("fast"), "{line}");
    assert_eq!(field(&line, "target").as_deref(), Some("mock/up-model"), "{line}");
    assert_eq!(number(&line, "charged"), 7);
    number(&line, "live_revision");
    number(&line, "saved_revision");
    let log = service.log();
    for secret in [CLIENT_KEY, UPSTREAM_KEY, UNINITIALIZED_KEY, LEGACY_KEY] {
        assert!(!log.contains(secret), "{secret} leaked:\n{log}");
    }
}

/// An upstream entry without `keys` is accepted, and the relay then sends no Authorization at all.
#[test]
fn an_upstream_without_a_key_gets_no_authorization() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let mut service = service::Service::new(&mock);
    let config = std::fs::read_to_string(&service.config).unwrap();
    let keyless = config.replace(
        &format!("      keys:\n        - api-key: {UPSTREAM_KEY}\n"),
        "      keys: []\n",
    );
    assert_ne!(keyless, config);
    std::fs::write(&service.config, keyless).unwrap();
    service.quota_init(100);
    service.start();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].auth, None, "no upstream key, no Authorization");
    service.wait_remaining(93);
}

/// A release binary has no save gate, so the variable the e2e suite sets changes nothing.
#[cfg(not(debug_assertions))]
#[test]
fn a_release_binary_ignores_the_save_gate() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let service = running(&mock, 100);
    service.block_saves();
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(93);
}

/// Shutdown order: a resumable request's client that disconnected leaves no connection for the
/// listener's graceful stop to wait on, yet SIGTERM still waits for that request's service-owned
/// finalizer (TaskTracker) to settle before the quota writer drains, so the debit is saved and
/// the exit is clean.
#[test]
fn shutdown_waits_for_in_flight_settlement() {
    let mut reply = sse(Some(7));
    if let Reply::Sse { hold_before, .. } = &mut reply {
        *hold_before = Some(1);
    }
    let mock = Mock::start(vec![reply]);
    let mut service = running(&mock, 100);
    {
        let body = chat(true);
        let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        stream
            .write_all(request_head_with(service.port, Some(CLIENT_KEY), &RESUMABLE, body.len()).as_bytes())
            .unwrap();
        stream.write_all(body.as_bytes()).unwrap();
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        while !String::from_utf8_lossy(&seen).contains(r#""content":"Hel""#) {
            let n = stream.read(&mut buf).unwrap();
            assert!(n > 0, "closed before the first content chunk");
            seen.extend_from_slice(&buf[..n]);
        }
    }
    thread::sleep(Duration::from_millis(200));
    service.send_term();
    thread::sleep(Duration::from_millis(800));
    assert!(
        service.running(),
        "shutdown waits for the in-flight settlement:\n{}",
        service.log()
    );
    mock.release();
    assert!(service.wait_exit(WAIT).success(), "{}", service.log());
    assert_eq!((service.remaining(), service.revision()), (93, 2));
}
