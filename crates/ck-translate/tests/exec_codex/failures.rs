//! Failures before and after the Codex upstream answered: refusals, in-stream failure events,
//! an empty incomplete response and a cut body.

use ck_provider::codec::Operation;
use ck_provider::exec::FailureScope;
use ck_stream::Terminal;

use crate::common::*;
use crate::support::Streams;
use crate::support::upstream::{Reply, StreamUpstream};

fn errors(records: &[String]) -> Vec<&String> {
    records.iter().filter(|r| r.contains("event: x_ck.error")).collect()
}

/// A refusal fails the attempt before commitment with Go's classification: a usage limit is
/// the credential's 429 with its reset as the retry hint, and nothing reaches the stream.
#[tokio::test]
async fn upstream_refusals_fail_the_attempt_before_commitment() {
    let limit = r#"{"error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":60}}"#;
    for (reply, status, scope) in [
        (
            Reply::status(429, "application/json", limit),
            429,
            FailureScope::Credential,
        ),
        (
            Reply::status(400, "application/json", r#"{"error":{"message":"bad"}}"#),
            400,
            FailureScope::Request,
        ),
    ] {
        let upstream = StreamUpstream::start([reply]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, CHAT, 64).await;
        let error = started.err().expect("the attempt fails");
        assert_eq!((error.status, error.scope), (status, scope));
        if status == 429 {
            assert!(error.retry_after.is_some());
        }
        // The attempt's stream ends for the server to discard after its usage reader.
        let mut reader = streams.store.reader(id, 0).unwrap();
        assert!(matches!(
            reader.next().await,
            Some(ck_stream::Read::Terminal(Terminal::UpstreamError))
        ));
        assert_eq!(upstream.requests(), 1);
    }
}

/// An error body that breaks off is a transport failure: its status alone does not blame the
/// credential.
#[tokio::test]
async fn a_cut_error_body_is_a_transport_failure() {
    let reply = Reply::status(401, "application/json", r#"{"error":{"message":"no"}}"#).cut_after(9);
    let upstream = StreamUpstream::start([reply]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, _, _request) = run(&streams, &exchange, "chat", Operation::Generate, CHAT, 64).await;
    let error = started.err().expect("the attempt fails");
    assert_eq!(error.scope, FailureScope::Transport, "{error}");
    assert_ne!(error.status, 401);
}

/// With `stream-bootstrap-buffering` the events before any content wait, so an overload after
/// them ends the attempt with nothing shown. The wait ends at 48 lines or 1 MiB, and the
/// client then sees the overload in its stream.
#[tokio::test]
async fn the_bootstrap_hold_is_bounded() {
    let created = event(
        "response.created",
        r#"{"type":"response.created","response":{"id":"resp_1","object":"response","created_at":1,"status":"in_progress","model":"gpt-5","output":[]}}"#,
    );
    let overload = event(
        "error",
        r#"{"type":"error","error":{"type":"service_unavailable_error","code":"server_is_overloaded","message":"busy","param":null},"sequence_number":2}"#,
    );
    let split = |lines: usize| {
        format!(
            "data: {{\"type\":\"response.in_progress\",\"items\":[\n{}data: ]}}\n\n",
            "data: \n".repeat(lines)
        )
    };
    let padding = |bytes: usize| format!(": {}\n", "p".repeat(bytes));
    for (name, held, shown) in [
        ("nothing between", String::new(), false),
        ("30 comments", ": k\n".repeat(30), false),
        ("60 comments", ": k\n".repeat(60), true),
        ("an event of 30 lines", split(30), false),
        ("an event of 60 lines", split(60), true),
        ("512 KiB", padding(512 << 10), false),
        ("1 MiB", padding(1 << 20), true),
    ] {
        let upstream = StreamUpstream::start([Reply::sse(format!("{created}{held}{overload}"))]).await;
        let (streams, mut exchange) = (Streams::new(), exchange(&upstream));
        exchange.cfg = ck_config::Config::parse("upstream:\n  codex:\n    stream-bootstrap-buffering: true\n").unwrap();
        let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 64).await;
        let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
        assert_eq!(outcome.unwrap_err().status, 502, "{name}");
        let records = records(&published);
        let before_error = records.iter().take_while(|r| !r.contains("event: x_ck.error")).count();
        assert_eq!(before_error > 0, shown, "{name}: {records:?}");
    }
}

/// A failure event after the upstream answered ends the stream with one `error` carrying Go's
/// status, and the attempt fails with Go's scope: an in-stream usage limit is the credential's
/// 429, not a gateway 502. A `response.failed` publishes its usage before the `error`, whatever
/// its member order, and none of its upstream detail.
#[tokio::test]
async fn a_failure_event_fails_with_the_codex_classification() {
    let limit = r#"{"type":"response.failed","sequence_number":4,"response":{"id":"resp_1","status":"failed","error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":60}}}"#;
    let reordered = r#"{"response":{"usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9},"output":[{"id":"msg_1","type":"message","status":"incomplete","role":"assistant","content":[{"type":"output_text","text":"hel","annotations":[]}]}],"error":{"message":"internal https://vendor.invalid/x","type":"usage_limit_reached","resets_in_seconds":60},"status":"failed","model":"gpt-5","id":"resp_1"},"sequence_number":4,"type":"response.failed"}"#;
    // Data the ingress cannot decode never replaces the classification.
    let not_object = r#"{"type":"response.failed","response":"gone","error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":60}}"#;
    let not_json = r#"{"type":"response.failed","response":{"id":"resp_1","error":{"type":"usage_limit_reached","message":"limit","resets_in_seconds":60}},}"#;
    for (failed, usage) in [
        (limit, None),
        (reordered, Some(r#""input_tokens":7"#)),
        (not_object, None),
        (not_json, None),
    ] {
        let body = message_events()
            .split("event: response.output_text.done")
            .next()
            .unwrap()
            .to_owned()
            + &event("response.failed", failed);
        let upstream = StreamUpstream::start([Reply::sse(body)]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 64).await;
        let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
        let error = outcome.unwrap_err();
        assert_eq!((error.status, error.scope), (429, FailureScope::Credential), "{failed}");
        assert_eq!(published.terminal, Some(Terminal::UpstreamError));
        let records = records(&published);
        let errors = errors(&records);
        assert_eq!(errors.len(), 1, "{records:?}");
        assert!(errors[0].contains(r#""status":429"#), "{records:?}");
        assert!(records.iter().any(|r| r.contains("hel")), "{records:?}");
        assert!(!records.iter().any(|r| r.contains("vendor.invalid")), "{records:?}");
        let usage_record = records.iter().position(|r| r.contains("event: x_ck.usage"));
        let error_record = records.iter().position(|r| r.contains("event: x_ck.error")).unwrap();
        match usage {
            Some(count) => {
                let at = usage_record.unwrap_or_else(|| panic!("no usage: {records:?}"));
                assert!(records[at].contains(count), "{records:?}");
                assert!(at < error_record, "{records:?}");
            }
            None => assert_eq!(usage_record, None, "{records:?}"),
        }
    }
}

/// An incomplete terminal retains its wire status, even without output.
#[tokio::test]
async fn c11_empty_incomplete_retains_wire_semantics() {
    let body = event(
        "response.created",
        r#"{"type":"response.created","response":{"id":"resp_1","object":"response","created_at":1,"status":"in_progress","model":"gpt-5","output":[]}}"#,
    ) + &event(
        "response.incomplete",
        r#"{"type":"response.incomplete","response":{"id":"resp_1","object":"response","created_at":1,"status":"incomplete","model":"gpt-5","output":[],"usage":{"input_tokens":3,"output_tokens":0,"total_tokens":3}}}"#,
    );
    let upstream = StreamUpstream::start([Reply::sse(body)]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 64).await;
    let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    let out = egress(
        &streams,
        "responses",
        &mut stream,
        id,
        ck_provider::codec::BodyMode::Streaming,
    )
    .await;
    assert!(out.contains("response.incomplete"), "{out}");
    assert!(!out.contains("response.completed"), "{out}");
    assert_eq!(upstream.captured().len(), 1);
}

/// A body cut after the upstream answered ends the stream with exactly one `error`, after the
/// parts already published.
#[tokio::test]
async fn a_cut_body_ends_with_one_error() {
    let body = sse();
    let cut = body.find(r#""delta":"lo""#).unwrap() + 16;
    for reply in [
        Reply::sse(body.clone()).cut_after(cut),
        Reply::sse(body).cut_after(cut).byte_at_a_time(),
    ] {
        let upstream = StreamUpstream::start([reply]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "anthropic", Operation::Generate, ANTHROPIC, 64).await;
        let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
        assert!(outcome.is_err());
        assert_eq!(published.terminal, Some(Terminal::UpstreamError));
        let records = records(&published);
        assert_eq!(errors(&records).len(), 1, "{records:?}");
        assert!(records.last().unwrap().contains("event: x_ck.error"), "{records:?}");
        assert!(records.iter().any(|r| r.contains("lo")), "{records:?}");
    }
}

/// The outcome, the stream's terminal and its `error` records for one Chat attempt on `body`.
async fn attempt_on(body: Vec<u8>) -> (Result<(), ck_provider::exec::ExecError>, Option<Terminal>, Vec<String>) {
    let upstream = StreamUpstream::start([Reply::sse(body)]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, CHAT, 64).await;
    let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
    (outcome, published.terminal, records(&published))
}

/// Invalid UTF-8 in an upstream event is an upstream failure, never repaired text.
#[tokio::test]
async fn invalid_utf8_fails_instead_of_being_repaired() {
    let text = sse();
    // The `o` of the second delta becomes a byte no UTF-8 text contains.
    let at = text.find(r#""delta":"lo""#).unwrap() + 10;
    let mut body = text.into_bytes();
    body[at] = 0xff;
    let (outcome, terminal, records) = attempt_on(body).await;
    assert!(outcome.is_err(), "{records:?}");
    assert_eq!(terminal, Some(Terminal::UpstreamError));
    assert_eq!(errors(&records).len(), 1, "{records:?}");
    assert!(records.iter().all(|r| !r.contains('\u{fffd}')), "{records:?}");
}

/// A body that ends cleanly without a completion is Go's request-scoped incomplete stream.
#[tokio::test]
async fn a_clean_end_without_completion_is_incomplete() {
    let (outcome, terminal, records) = attempt_on(message_events().into_bytes()).await;
    let error = outcome.unwrap_err();
    assert_eq!((error.status, error.scope), (408, FailureScope::Request));
    assert_eq!(terminal, Some(Terminal::UpstreamError));
    assert_eq!(errors(&records).len(), 1, "{records:?}");
}

/// A completion counts only at the end of its SSE event: one cut before its blank line is
/// incomplete, and a further `data:` line of the same event is not dropped.
#[tokio::test]
async fn a_completion_ends_at_its_event_boundary() {
    let complete = sse();
    let unterminated = complete.strip_suffix('\n').unwrap().to_owned();
    let continued = format!("{}data: more\n\n", complete.strip_suffix('\n').unwrap());
    let (outcome, _, records) = attempt_on(unterminated.into_bytes()).await;
    let error = outcome.unwrap_err();
    assert_eq!((error.status, error.scope), (408, FailureScope::Request), "{records:?}");
    let (outcome, terminal, records) = attempt_on(continued.into_bytes()).await;
    assert!(outcome.is_err(), "{records:?}");
    assert_eq!(terminal, Some(Terminal::UpstreamError));
    assert_eq!(errors(&records).len(), 1, "{records:?}");
}
