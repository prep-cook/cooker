use super::*;

fn chunks(items: Vec<Result<&'static [u8], ExecError>>) -> ExecStream {
    futures_util::stream::iter(items.into_iter().map(|r| r.map(Bytes::from_static))).boxed()
}

/// Request logs: every terminated line before restore, then Go's
/// RecordAPIResponseError for the scanner error (`unexpected EOF`) or the restore
/// failure that ends the stream. A line the error cut is not a line.
#[tokio::test]
async fn request_logs_record_lines_then_the_ending_error() {
    let run = |body: ExecStream, reverse: Arc<Reverse>| async move {
        let captured = std::sync::Arc::new(crate::claude::tests::Captured::default());
        let _: Vec<_> = relay(
            body,
            reverse,
            Box::new(|_| {}),
            Default::default(),
            crate::exec::CaptureSink::new(captured.clone()),
        )
        .collect()
        .await;
        std::mem::take(&mut *captured.0.lock().unwrap())
    };
    let broken = chunks(vec![
        Ok(b"event: ping\r\ndata: {}\n\npartial"),
        Err(ExecError::local(502, FailureScope::Transport, "connection reset")),
    ]);
    assert_eq!(
        run(broken, Arc::default()).await,
        [
            "chunk event: ping\n",
            "chunk data: {}\n",
            "chunk \n",
            "error unexpected EOF"
        ]
    );
    // Two declared aliases share the suffix: the restore fails on the alias line.
    let mut reverse = Reverse::new();
    reverse.insert("mcp__srv1__query".into(), "mcp__srv1__query".into());
    reverse.insert("mcp__srv2__query".into(), "mcp__srv2__query".into());
    reverse.insert("mcp__virt__word_other".into(), "other".into());
    let ambiguous = chunks(vec![Ok(
        b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__virt__query\",\"input\":{}}}\n\n",
    )]);
    let events = run(ambiguous, Arc::new(reverse)).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[0].starts_with("chunk data: "), "{events:?}");
    assert!(
        events[1].starts_with("error restore Claude OAuth tool name from streaming response: "),
        "{events:?}"
    );
}

#[tokio::test]
async fn translated_streams_end_on_the_message_stop_line() {
    // Go's translated loop breaks right after the message_stop data line; the
    // native loop waits for the event's blank line. The upstream stays open.
    let input = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n";
    let open = || {
        futures_util::stream::iter([Ok(Bytes::from_static(input))])
            .chain(futures_util::stream::pending())
            .boxed()
    };
    let out: Vec<_> = relay_translated(
        open(),
        Arc::default(),
        Box::new(|_| {}),
        Default::default(),
        Default::default(),
    )
    .map(Result::unwrap)
    .collect()
    .await;
    assert_eq!(
        out[1],
        Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n")
    );
    let mut native = relay(
        open(),
        Arc::default(),
        Box::new(|_| {}),
        Default::default(),
        Default::default(),
    );
    assert!(native.next().await.is_some());
    let waited = tokio::time::timeout(std::time::Duration::from_millis(50), native.next()).await;
    assert!(waited.is_err(), "native output waits for the blank line");
}

#[tokio::test]
async fn crlf_terminal_and_truncation_follow_go() {
    let done = std::sync::Arc::new(std::sync::Mutex::new(None));
    let seen = done.clone();
    let body = chunks(vec![
        Ok(b"event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\r\n\r\nevent: message_st"),
        Ok(b"op\r\ndata: {\"type\":\"message_stop\"}\r\n\r\nevent: ping\r\ndata: {}\r\n\r\n"),
    ]);
    let out: Vec<_> = relay(
        body,
        Arc::default(),
        Box::new(move |id| *seen.lock().unwrap() = Some(id)),
        Default::default(),
        Default::default(),
    )
    .map(Result::unwrap)
    .collect()
    .await;
    assert_eq!(
        out,
        [
            Bytes::from_static(
                b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n"
            ),
            Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
        ]
    );
    assert_eq!(done.lock().unwrap().as_deref(), Some("msg_1"));
}

/// A read error drops the line and the event it cut, `message_stop` included, and ends
/// the body with `unexpected EOF`; only a relay that already finished ignores it.
/// Rows: bytes before the error, translated relay, events relayed, error reported.
#[tokio::test]
async fn a_read_error_drops_the_unterminated_line_and_event() {
    const DELTA: &[u8] = b"event: content_block_delta\ndata: {}\n\n";
    type Row = (&'static [u8], bool, &'static [&'static [u8]], bool);
    let rows: [Row; 6] = [
        (
            b"event: content_block_delta\ndata: {}\n\nevent: x\ndata: {",
            false,
            &[DELTA],
            true,
        ),
        (
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}",
            false,
            &[],
            true,
        ),
        (
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}",
            true,
            &[],
            true,
        ),
        (
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
            false,
            &[],
            true,
        ),
        (
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
            true,
            &[b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n"],
            false,
        ),
        (
            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
            false,
            &[b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"],
            false,
        ),
    ];
    for (input, translated, want, failed) in rows {
        let body = chunks(vec![
            Ok(input),
            Err(ExecError::local(
                502,
                FailureScope::Transport,
                "upstream request failed",
            )),
        ]);
        let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = completed.clone();
        let done: OnComplete = Box::new(move |_| seen.store(true, std::sync::atomic::Ordering::Relaxed));
        let relayed = match translated {
            true => relay_translated(body, Arc::default(), done, None, Default::default()),
            false => relay(body, Arc::default(), done, None, Default::default()),
        };
        let out: Vec<_> = relayed.collect().await;
        let row = String::from_utf8_lossy(input);
        let events: Vec<&[u8]> = out.iter().filter_map(|r| r.as_ref().ok()).map(|b| b.as_ref()).collect();
        assert_eq!(events, want, "{row:?} translated={translated}");
        let errors: Vec<&[u8]> = out
            .iter()
            .filter_map(|r| r.as_ref().err())
            .map(|e| e.body.as_ref())
            .collect();
        let want_errors: &[&[u8]] = if failed { &[b"unexpected EOF"] } else { &[] };
        assert_eq!(errors, want_errors, "{row:?} translated={translated}");
        let finished = completed.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(finished, !failed, "{row:?} translated={translated}: completion");
    }
}

#[tokio::test]
async fn every_upstream_line_is_reported_before_alias_restore() {
    let usage = std::sync::Arc::new(crate::claude::tests::Usage::default());
    let mut reverse = Reverse::new();
    reverse.insert("mcp__poem_real__leisure_fixture_lookup".into(), "fixture_lookup".into());
    let body = chunks(vec![
        Ok(b"event: content_block_start\r\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}\r\n\r\n"),
        Ok(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\nevent: ping\n"),
    ]);
    let out: Vec<_> = relay(
        body,
        Arc::new(reverse),
        Box::new(|_| {}),
        Some(crate::exec::UsageSink::new(usage.clone())),
        Default::default(),
    )
    .map(Result::unwrap)
    .collect()
    .await;
    assert!(String::from_utf8_lossy(&out[0]).contains("\"name\":\"fixture_lookup\""));
    let lines: Vec<String> = usage.0.lock().unwrap().iter().map(|(_, _, l)| l.clone()).collect();
    // Scanner lines (CR dropped), the alias as upstream sent it, up to the terminal
    // event's blank line where the relay stops reading.
    assert_eq!(
        lines,
        [
            "event: content_block_start",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}",
            "",
            "event: message_stop",
            "data: {\"type\":\"message_stop\"}",
            "",
        ]
    );
}

/// How the body is cut into chunks changes nothing, and a `message_stop` payload that is not
/// valid JSON does not complete the stream.
#[tokio::test]
async fn chunk_cuts_change_nothing_and_an_invalid_stop_completes_nothing() {
    const BODY: &[u8] = b"data: {\"type\":\"message_stop\"\n\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\r\n\r\ndata: {\"type\":\"message_stop\"}\n\ndata: {}\n\n";
    for step in [1, 2, 7, BODY.len()] {
        let done = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = done.clone();
        let out: Vec<_> = relay(
            chunks(BODY.chunks(step).map(Ok).collect()),
            Arc::default(),
            Box::new(move |id| *seen.lock().unwrap() = Some(id)),
            Default::default(),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(
            out,
            [
                Bytes::from_static(b"data: {\"type\":\"message_stop\"\n\n"),
                Bytes::from_static(b"data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n"),
                Bytes::from_static(b"data: {\"type\":\"message_stop\"}\n\n"),
            ],
            "chunks of {step}"
        );
        assert_eq!(done.lock().unwrap().as_deref(), Some("m"), "chunks of {step}");
    }
}

/// A large event's buffers leave with it: the relay holds neither while the stream idles.
#[test]
fn a_large_event_takes_its_buffers_with_it() {
    let mut relay = Relay {
        body: chunks(vec![]),
        reverse: Arc::default(),
        line: BytesMut::new(),
        event: BytesMut::new(),
        ready: VecDeque::new(),
        message_id: String::new(),
        completed: false,
        finished: false,
        eager_terminal: false,
        done: None,
        usage: None,
        capture: Default::default(),
    };
    let large = format!("data: {}\n\n", "x".repeat(2 * KEPT_BUFFER));
    relay.chunk(large.as_bytes());
    let event = relay.ready.pop_front().unwrap().unwrap();
    assert_eq!(event, large.as_bytes());
    assert!(event.is_unique(), "the event buffer is still shared with the relay");
    drop(event);
    // A buffer still held would be taken up again by the next bytes.
    relay.chunk(b"data");
    assert!(relay.line.capacity() <= KEPT_BUFFER, "{}", relay.line.capacity());
}

/// A line that needs no restore is handed on where it was read, not as a copy.
#[test]
fn an_unchanged_line_is_not_copied() {
    let mut reverse = Reverse::new();
    reverse.insert("mcp__virt__word_other".into(), "other".into());
    for line in [
        &b"event: content_block_delta"[..],
        b"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}",
        b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}",
        b"",
    ] {
        let restored = restore_line(line, &reverse).unwrap();
        assert!(
            matches!(restored, Cow::Borrowed(same) if std::ptr::eq(same, line)),
            "{}",
            String::from_utf8_lossy(line)
        );
    }
}
