use super::*;
use std::time::Duration;

/// `interaction.completed` ends the answer with its usage: a Messages client does not wait for
/// the upstream to close the connection.
#[tokio::test]
async fn a_completed_interaction_ends_the_answer_before_the_upstream_closes() {
    let sse = concat!(
        "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n",
        "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"completed\",",
        "\"usage\":{\"total_input_tokens\":3,\"total_output_tokens\":7}}}\n\n",
    );
    // The whole body arrives at once; the connection then stays open.
    let reply = Reply::sse(sse).throttle(sse.len(), Duration::from_secs(60));
    let upstream = StreamUpstream::start([reply]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/messages");
    let body = br#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let run = exchange_run(&exchange, "anthropic", Operation::Generate, true, body);
    let output = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the answer ends at the completion")
        .unwrap();
    assert!(output.contains(r#""text":"ok""#), "{output}");
    assert!(output.contains(r#""output_tokens":7"#), "{output}");
    assert_eq!(output.matches("event: message_stop").count(), 1, "{output}");
}

const MESSAGES: &str = r#"{"model":"m","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;

/// Every metered attempt is charged once for the usage it reports, whether or not its answer had
/// begun when it failed.
#[tokio::test]
async fn a_failed_completion_reports_its_usage() {
    let step = "data: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"ok\"}}\n\n";
    let failed = "data: {\"event_type\":\"interaction.completed\",\"interaction\":{\"status\":\"failed\",\"usage\":{\"total_input_tokens\":3,\"total_output_tokens\":7}}}\n\n";
    for sse in [format!("{step}{failed}"), failed.to_owned()] {
        let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
        let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
        let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/messages");
        let streams = Streams::new();
        let mut request = streams.request();
        let (started, id) = start_interaction(
            &exchange,
            "anthropic",
            Operation::Generate,
            MESSAGES.as_bytes(),
            &streams,
            &mut request,
            &executors(),
        )
        .await
        .expect("the upstream accepts");
        assert!(started.producer.await.unwrap().is_err());
        let (usage, _) = ck_provider::usage_snapshot::read(started.stream.allocator(), streams.reader(id)).await;
        assert_eq!(usage.attempt().and_then(|usage| usage.total_tokens), Some(10));
    }
}

/// An `error` event, and a completion or body whose interaction failed or was cancelled, fail
/// the attempt with the status the error's code stands for.
#[tokio::test]
async fn every_reported_failure_fails_the_attempt() {
    let stream = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let buffered = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
    let event = |fields: &str| format!("data: {{\"event_type\":{fields}}}\n\n");
    let cases = [
        (event(r#""error","error":{"code":8,"message":"m"}"#), "429"),
        (
            event(r#""interaction.completed","interaction":{"status":"failed","errors":[{"code":8}]}"#),
            "429",
        ),
        (
            event(r#""interaction.completed","interaction":{"status":"failed","error":null,"errors":[{"code":8}]}"#),
            "429",
        ),
        (
            event(r#""interaction.completed","interaction":{"status":"failed","error":{"code":16}}"#),
            "401",
        ),
        (
            event(r#""interaction.completed","interaction":{"status":"failed","errors":[{"code":"server_error"}]}"#),
            "500",
        ),
        (
            event(r#""interaction.completed","interaction":{"status":"cancelled"}"#),
            "500",
        ),
    ];
    let whole = r#"{"id":"int_1","status":"failed","errors":[{"code":8}]}"#;
    let cases = cases
        .map(|(sse, want)| (Reply::sse(sse), stream, want))
        .into_iter()
        .chain([(Reply::json(whole), buffered, "429")]);
    for (case, (reply, body, want)) in cases.enumerate() {
        let (_, output) = chat(reply, "gemini-3-pro-preview", body, |_| {}).await;
        let error = output.expect_err("the failure is not an answer");
        assert!(error.starts_with(&format!("producer: {want} ")), "{case}: {error}");
    }
}

/// `interaction.failed` fails the attempt with the status its native code stands for
/// (`mapInteractionsErrorToGemini`): an HTTP code as it is, an RPC code by its status, else 500.
#[tokio::test]
async fn a_failed_interaction_fails_the_attempt_with_its_code() {
    let stream = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    for (code, want) in [
        ("429", "429"),
        ("700", "500"),
        ("8", "429"),
        ("9", "400"),
        ("16", "401"),
        (r#""6""#, "409"),
        (r#""FAILED_PRECONDITION""#, "400"),
        (r#""invalid_request""#, "400"),
    ] {
        let sse = format!(
            "data: {{\"event_type\":\"interaction.failed\",\"error\":{{\"code\":{code},\"message\":\"m\"}}}}\n\n"
        );
        let (_, output) = chat(Reply::sse(sse), "gemini-3-pro-preview", stream, |_| {}).await;
        let error = output.unwrap_err();
        assert!(error.starts_with(&format!("producer: {want} ")), "{code}: {error}");
    }
}

/// What a streaming `protocol` client gets of an answer that begins and then ends with `failure`.
async fn committed(protocol: &str, failure: &str) -> String {
    let sse = format!(
        "data: {{\"event_type\":\"step.delta\",\"index\":0,\"delta\":{{\"type\":\"text\",\"text\":\"ok\"}}}}\n\ndata: {failure}\n\n"
    );
    let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/messages");
    let (streams, operation) = (Streams::new(), Operation::Generate);
    let mut request = streams.request();
    let body = MESSAGES.as_bytes();
    let (started, id) = start_interaction(
        &exchange,
        protocol,
        operation,
        body,
        &streams,
        &mut request,
        &executors(),
    )
    .await
    .expect("the answer begins");
    let (mut stream, reader) = (started.stream, streams.reader(id));
    let (rid, mode) = (identity(Direction::Response), BodyMode::Streaming);
    if protocol == "chat" {
        let egress = ck_translate::chat::egress::Egress::new(&mut stream, rid, operation, mode, true, |_| {}).unwrap();
        written(egress, stream, reader).await
    } else {
        let egress = ck_translate::anthropic::egress::Egress::new(&mut stream, rid, operation, mode, |_| {}).unwrap();
        written(egress, stream, reader).await
    }
}

async fn written(mut egress: impl ResponseEgress, mut stream: Writer, mut reader: Reader) -> String {
    let mut out = Vec::new();
    while let Some(Read::Record(lease)) = reader.next().await {
        egress
            .advance(&mut stream, lease, |bytes| {
                out.extend_from_slice(&lease_bytes(&bytes));
                Ok(())
            })
            .unwrap();
    }
    String::from_utf8(out).unwrap()
}

/// A failure after the answer began reaches a Messages client with the error type its status
/// stands for.
#[tokio::test]
async fn a_committed_messages_stream_names_the_failure_type() {
    let failure = r#"{"event_type":"interaction.failed","error":{"code":8,"message":"m"}}"#;
    let out = committed("anthropic", failure).await;
    assert!(out.contains(r#""text":"ok""#), "{out}");
    assert!(out.contains(r#""type":"rate_limit_error""#), "{out}");
}

/// A Chat client gets a known native error type as the code, and no other upstream text.
#[tokio::test]
async fn a_committed_chat_stream_names_only_known_error_types() {
    for (native, want) in [
        ("RESOURCE_EXHAUSTED", "RESOURCE_EXHAUSTED"),
        ("private upstream diagnostic", "api_error"),
    ] {
        let failure = format!(r#"{{"event_type":"error","error":{{"code":8,"type":"{native}"}}}}"#);
        let out = committed("chat", &failure).await;
        let error = json!({"message":"Response failed","type":"rate_limit_error","param":null,"code":want});
        assert_eq!(values(&out).last().unwrap()["error"], error, "{out}");
        assert!(!out.contains("private"), "{out}");
    }
}
