//! Charging and commitment across failover.

use super::*;

#[test]
fn each_attempt_is_charged_once_across_failover() {
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![sse(Some(7))]));
    let service = serve(&two(ORDER, &a, &b), 100);
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1));
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.wait_remaining(90);
    thread::sleep(Duration::from_millis(500));
    assert_eq!(service.remaining(), 90, "charged exactly once per attempt");
    // The client's completion waits for the committed attempt's debit, not the failed one's:
    // B's long stream takes the balance of 10 to 0 (3 + 7), so a request right after the
    // client read `[DONE]` is refused. B's usage reader starts only after its producer ended,
    // so without the committed attempt's gate the client reads `[DONE]` first.
    let mut events = vec![chunk("Hel", false)];
    events.extend((0..3000).map(|_| chunk("a", false)));
    events.push(chunk("", true));
    events.push(usage_chunk(5, 2, 7));
    events.push("[DONE]".into());
    let long = Reply::Sse {
        events,
        hold_before: None,
        truncate: false,
    };
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![long]));
    let service = serve(&two(ORDER, &a, &b), 10);
    assert_done(&ask(&service, "fast", None, 0));
    assert_error(&ask(&service, "fast", None, 1), 429, "insufficient_quota");
    assert_eq!(
        (a.seen().len(), b.seen().len()),
        (1, 1),
        "the refused request sent nothing"
    );
}

#[test]
fn fallback_after_a_failed_attempt_exhausts_the_balance() {
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![sse(Some(7))]));
    let service = serve(&two(ORDER, &a, &b), 1);
    // The first attempt's 3 takes the balance to 0; the admitted request still finishes.
    assert_done(&ask(&service, "fast", None, 0));
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.wait_remaining(0);
    assert_error(&ask(&service, "fast", None, 1), 429, "insufficient_quota");
    assert_eq!(
        (a.seen().len(), b.seen().len()),
        (1, 1),
        "no upstream saw the refused request"
    );
}

#[test]
fn storage_fault_after_admission_lets_the_fallback_finish() {
    let held = Reply::Sse {
        events: match sse(Some(7)) {
            Reply::Sse { events, .. } => events,
            _ => unreachable!(),
        },
        hold_before: Some(0),
        truncate: false,
    };
    let (a, b) = (Mock::start(vec![usage_then_reset()]), Mock::start(vec![held]));
    let service = serve(&two(ORDER, &a, &b), 100);
    // No fault yet: R1 is admitted; the save of its first attempt's charge then fails.
    service.make_root_read_only(true);
    let port = service.port;
    let r1 = thread::spawn(move || post_with(port, Some(CLIENT_KEY), &[], &body("fast", 0)));
    service.wait_probe(503, WAIT);
    let probe = service.post(CLIENT_KEY, "{");
    assert_error(&probe, 503, "quota_storage_unavailable");
    b.release();
    assert_done(&r1.join().unwrap());
    let lines = attempts(&service, 2);
    assert_eq!(charges(&lines), [3, 7], "{lines:?}");
    service.make_root_read_only(false);
    service.wait_probe(400, Duration::from_secs(40));
    service.wait_saved_remaining(90);
}

#[test]
fn no_failover_after_commitment() {
    let committed = Reply::Sse {
        events: vec![chunk("Hel", false), usage_chunk(1, 2, 3)],
        hold_before: Some(1),
        truncate: true,
    };
    let (a, b) = (Mock::start(vec![committed]), Mock::start(vec![]));
    let service = serve(&two(ORDER, &a, &b), 100);
    let reply = http::post_committed(
        service.port,
        "/v1/chat/completions",
        CLIENT_KEY,
        &body("fast", 0),
        || a.release(),
    );
    assert_eq!(reply.status, 200, "committed at the first chunk: {}", reply.body);
    assert!(!reply.body.contains("[DONE]"), "{}", reply.body);
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(
        last.starts_with(r#"data: {"error""#),
        "ends with an error frame: {last}"
    );
    assert!(b.seen().is_empty(), "no failover after commitment");
    service.wait_remaining(97);
    thread::sleep(Duration::from_millis(500));
    service.wait_lines("demo", 1);
    assert_eq!(service.revision(), 1, "A's usage settled once");
    assert_eq!(service.lines("demo").len(), 1, "one attempt");
}

#[test]
fn exhausted_candidates_answer_like_the_old_service() {
    // Both accounts in a 429 cooldown: the local cooldown answer (`Failure::Cooldown`) in the
    // OpenAI envelope with `Retry-After`. Two providers, so no `provider` member. The body is
    // compared byte for byte, member order included.
    let slow = || Reply::Json(429, SLOW_DOWN.into());
    let (a, b) = (Mock::start(vec![slow()]), Mock::start(vec![slow()]));
    let service = serve(&two("", &a, &b), 1000);
    let first = ask(&service, "fast", None, 0);
    assert_eq!(first.status, 429, "{}", first.body);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "both tried");
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 429, "{}", reply.body);
    assert_eq!(
        header(&reply.head, "retry-after").as_deref(),
        Some("1"),
        "{}",
        reply.head
    );
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"All credentials for model fast are cooling down (last error: rate_limit_error: slow down)","type":"rate_limit_error","param":null,"code":"model_cooldown","reset_seconds":1,"last_upstream_error":"rate_limit_error: slow down","reset_time":"1s","model":"fast"}}"#
    );
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "a local answer");
    // Both cooling after a 5xx (not a quota cooldown): 503 `auth_unavailable`
    // (`unavailable_text`).
    let boom = || Reply::Json(500, BOOM.into());
    let (a, b) = (Mock::start(vec![boom()]), Mock::start(vec![boom()]));
    let routing = "routing:\n  cooldown:\n    transient-error-cooldown-seconds: 1\n";
    let service = serve(&two(routing, &a, &b), 1000);
    let first = ask(&service, "fast", None, 0);
    assert_ne!(first.status, 200, "{}", first.body);
    let reply = ask(&service, "fast", None, 1);
    assert_eq!(reply.status, 503, "{}", reply.body);
    assert!(header(&reply.head, "retry-after").is_some(), "{}", reply.head);
    assert_eq!(
        reply.body,
        r#"{"error":{"message":"auth_unavailable: no auth available (providers=openai-compatible-up-a,openai-compatible-up-b, model=fast; last upstream error: server_error: boom)","type":"server_error","param":null,"code":null}}"#
    );
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "a local answer");
}
