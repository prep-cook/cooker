//! Response commitment, canonical events, and Anthropic client egress.

use super::*;

#[tokio::test]
async fn a_one_byte_stream_is_canonical_and_every_egress_reads_it() {
    let upstream = StreamUpstream::start([Reply::sse(SSE).byte_at_a_time()]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let body = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (started, id, _request) = fixture.anthropic(body, Operation::Generate).await;
    let mut started = started.unwrap();
    started.producer.await.unwrap().unwrap();
    let (records, terminal) = events(&fixture.streams, id).await;
    assert_eq!(terminal, Some(Terminal::Done));
    let usage = records
        .iter()
        .rev()
        .find(|(name, _)| name == "x_ck.usage")
        .expect("canonical usage");
    assert_eq!(usage.1["usage"]["final"], true);
    assert_eq!(
        (
            usage.1["usage"]["input_tokens"].as_u64(),
            usage.1["usage"]["output_tokens"].as_u64()
        ),
        (Some(12), Some(5))
    );
    // Anthropic to Anthropic is the upstream stream itself; `message_delta.usage` keeps only
    // MessageDeltaUsage members.
    let native = fixture.egress(id, &mut started.stream, BodyMode::Streaming).await;
    assert_eq!(sse(&String::from_utf8(native).unwrap()), sse(SSE));
}

#[tokio::test]
async fn a_buffered_message_is_canonical_and_every_egress_reads_it() {
    let upstream = StreamUpstream::start([Reply::json(MESSAGE)]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let body = br#"{"model":"m","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#;
    let (started, id, _request) = fixture.anthropic(body, Operation::Generate).await;
    let mut started = started.unwrap();
    started.producer.await.unwrap().unwrap();
    assert_eq!(sent(&upstream).0["stream"], false);
    let native = fixture.egress(id, &mut started.stream, BodyMode::Buffered).await;
    let native: Value = serde_json::from_slice(&native).unwrap();
    assert_eq!(native, serde_json::from_str::<Value>(MESSAGE).unwrap());
}

#[tokio::test]
async fn an_upstream_refusal_fails_the_attempt_before_commitment() {
    let error = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#;
    let upstream = StreamUpstream::start([Reply::status(429, "application/json", error)]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let body = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (started, id, _request) = fixture.anthropic(body, Operation::Generate).await;
    let error = started.err().expect("a 429 is an attempt failure");
    assert_eq!(error.status, 429);
    assert_eq!(upstream.requests(), 1);
    // The pipeline ends the failed attempt's response stream; the server discards it.
    let mut reader = fixture.streams.store.reader(id, 0).unwrap();
    assert!(matches!(
        reader.next().await,
        Some(Read::Terminal(Terminal::UpstreamError))
    ));
}

/// A body cut anywhere before its end fails the attempt with exactly one error: mid-stream,
/// inside the final `message_stop` line, at that line's missing newline, and before the
/// blank line ending its event.
#[tokio::test]
async fn a_body_cut_before_its_end_publishes_exactly_one_error() {
    let cuts = [
        SSE.find("event: message_delta").unwrap(),
        SSE.len() - 4,
        SSE.len() - 2,
        SSE.len() - 1,
    ];
    for cut in cuts {
        let upstream = StreamUpstream::start([Reply::sse(SSE).cut_after(cut)]).await;
        let fixture = Fixture::new(&upstream, SONNET);
        let body = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let (started, id, _request) = fixture.anthropic(body, Operation::Generate).await;
        let outcome = started.unwrap().producer.await.unwrap();
        assert!(outcome.is_err(), "cut at {cut}: a cut body fails the attempt");
        let (records, terminal) = events(&fixture.streams, id).await;
        assert_eq!(terminal, Some(Terminal::UpstreamError), "cut at {cut}");
        assert_eq!(
            records.iter().filter(|(name, _)| name == "x_ck.error").count(),
            1,
            "cut at {cut}: {records:?}"
        );
    }
}

/// An `error` event after the stream started, then a clean end of the body: the attempt fails
/// with the error type's status, the usage already reported stays, no upstream message
/// passes, and an Anthropic client receives the same error type.
#[tokio::test]
async fn a_mid_stream_error_event_fails_the_attempt_with_its_own_type() {
    let started = &SSE[..SSE.find("event: content_block_stop").unwrap()];
    // (upstream error type, attempt status, type an Anthropic client sees)
    let rows = [
        ("overloaded_error", 529, "overloaded_error"),
        ("api_error", 500, "api_error"),
        ("rate_limit_error", 429, "rate_limit_error"),
        ("future_error", 502, "api_error"),
    ];
    for (kind, status, client) in rows {
        let body = format!(
            "{started}event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"upstream detail\"}}}}\n\n"
        );
        let upstream = StreamUpstream::start([Reply::sse(body)]).await;
        let fixture = Fixture::new(&upstream, SONNET);
        let request = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let (started, id, _request) = fixture.anthropic(request, Operation::Generate).await;
        let mut started = started.unwrap();
        let error = started.producer.await.unwrap().expect_err(kind);
        assert_eq!(error.status, status, "{kind}");
        let (records, terminal) = events(&fixture.streams, id).await;
        assert_eq!(terminal, Some(Terminal::UpstreamError), "{kind}");
        let errors: Vec<_> = records.iter().filter(|(name, _)| name == "x_ck.error").collect();
        assert_eq!(errors.len(), 1, "{kind}: {records:?}");
        assert_eq!(errors[0].1["status"], status, "{kind}");
        assert!(!errors[0].1.to_string().contains("upstream detail"), "{kind}");
        let usage = records.iter().rev().find(|(name, _)| name == "x_ck.usage");
        assert_eq!(usage.map(|(_, data)| &data["usage"]["input_tokens"]), Some(&json!(12)));
        let mut egress = anthropic::egress::Egress::new(
            &mut started.stream,
            identity(Direction::Response),
            Operation::Generate,
            BodyMode::Streaming,
            |_| {},
        )
        .unwrap();
        let mut out = Vec::new();
        let mut reader = fixture.streams.reader(id);
        while let Some(Read::Record(lease)) = reader.next().await {
            egress
                .advance(&mut started.stream, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                })
                .unwrap();
        }
        let (name, data) = sse(std::str::from_utf8(&out).unwrap()).pop().unwrap();
        assert_eq!(name, "error", "{kind}");
        assert_eq!(data["error"]["type"], client, "{kind}");
    }
}
