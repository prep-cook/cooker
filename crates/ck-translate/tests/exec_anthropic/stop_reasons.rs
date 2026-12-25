use super::*;

/// A full context window is a truncated answer to another protocol's client; a Messages client
/// reads the upstream's own reason.
#[tokio::test]
async fn a_full_context_window_is_a_length_stop() {
    let sse = SSE.replace("end_turn", "model_context_window_exceeded");
    let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
    let fixture = Fixture::new(&upstream, SONNET);
    let body = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (started, id, _request) = fixture.anthropic(body, Operation::Generate).await;
    let mut started = started.unwrap();
    started.producer.await.unwrap().unwrap();
    let stream = &mut started.stream;
    let native = fixture.egress(id, stream, BodyMode::Streaming).await;
    let native = String::from_utf8(native).unwrap();
    assert!(
        native.contains(r#""stop_reason":"model_context_window_exceeded""#),
        "{native}"
    );
    let mut chat = ck_translate::chat::egress::Egress::new(
        stream,
        identity(Direction::Response),
        Operation::Generate,
        BodyMode::Streaming,
        true,
        |_| {},
    )
    .unwrap();
    let mut out = Vec::new();
    fixture.deliver(id, stream, &mut chat, &mut out).await;
    let out = String::from_utf8(out).unwrap();
    assert!(out.contains(r#""finish_reason":"length""#), "{out}");
}
