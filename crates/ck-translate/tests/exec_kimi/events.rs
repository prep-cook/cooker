//! Faults in how a Kimi Chat response's events are read.

use super::*;

/// One event, or a buffered answer, above 1 MiB. Each argument stays under the server's 1 MiB
/// record bound.
#[tokio::test]
async fn tool_arguments_over_1_mib_together_pass() {
    let arguments = "~".repeat(600_000);
    let call = |index| {
        format!(
            r#"{{"index":{index},"id":"call_{index}","type":"function","function":{{"name":"f","arguments":"{arguments}"}}}}"#
        )
    };
    let calls = format!(r#""tool_calls":[{},{}]"#, call(0), call(1));
    let sse = [
        chunk(&format!("{{{calls}}}"), "null"),
        chunk("{}", r#""tool_calls""#),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    let buffered = format!(
        r#"{{"id":"c1","object":"chat.completion","created":1,"model":"k2","choices":[{{"index":0,"message":{{"role":"assistant","content":null,{calls}}},"finish_reason":"tool_calls"}}]}}"#
    );
    let buffered_body = br#"{"model":"kimi-k2","messages":[{"role":"user","content":"hi"}]}"#;
    for (reply, body, mode) in [
        (Reply::sse(sse), CHAT, BodyMode::Streaming),
        (Reply::json(buffered), &buffered_body[..], BodyMode::Buffered),
    ] {
        let upstream = StreamUpstream::start([reply]).await;
        let exchange = exchange(&upstream, "kimi-k2");
        let streams = Streams::with_all_limits(2048, 8 << 20, 1 << 20);
        let (started, id, _request) = run(&streams, &exchange, "chat", body, usize::MAX).await;
        let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap_or_else(|error| panic!("{mode:?}: {error:?}"));
        assert_eq!(published.terminal, Some(Terminal::Done));
        let out = egress(&streams, "chat", &mut stream, id, mode).await;
        assert_eq!(out.matches('~').count(), 2 * arguments.len(), "{mode:?}");
    }
}

#[tokio::test]
async fn an_error_event_without_data_after_the_finish_is_an_error() {
    let sse = [
        chunk(r#"{"role":"assistant","content":"hi"}"#, "null"),
        chunk("{}", r#""stop""#),
        "event: error\n\n".to_owned(),
    ]
    .concat();
    let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
    let exchange = exchange(&upstream, "kimi-k2");
    let streams = Streams::new();
    let (started, id, _request) = run(&streams, &exchange, "chat", CHAT, usize::MAX).await;
    let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
    assert!(outcome.is_err(), "{:?}", records(&published));
    assert_eq!(errors(&published), 1);
}

#[tokio::test]
async fn a_read_error_after_usage_keeps_the_counts_without_completing_chat() {
    let reply = Reply::sse(chat_sse(true)).cut_after(chat_sse(false).len());
    let upstream = StreamUpstream::start([reply]).await;
    let exchange = exchange(&upstream, "kimi-k2");
    let streams = Streams::new();
    let (started, id, _request) = run(&streams, &exchange, "chat", CHAT, usize::MAX).await;
    let (outcome, published, _) = finish(&streams, started.unwrap(), id).await;
    assert_eq!(outcome.unwrap_err().scope, FailureScope::Transport);
    assert_eq!(published.terminal, Some(Terminal::UpstreamError));
    assert_eq!(errors(&published), 1);
    let records = records(&published);
    let last = records.iter().rfind(|r| r.starts_with("event: x_ck.usage")).unwrap();
    let data = last.lines().find_map(|l| l.strip_prefix("data: ")).unwrap();
    let event: Value = serde_json::from_str(data).unwrap();
    assert_eq!(event["usage"]["input_tokens"], 3);
    assert_eq!(event["usage"]["output_tokens"], 2);
    assert_eq!(event["usage"]["total_tokens"], 5);
}

/// SGLang reports `reasoning_tokens` beside the totals, without the details object.
#[tokio::test]
async fn top_level_reasoning_tokens_reach_the_usage_record() {
    let nested = r#""completion_tokens_details":{"reasoning_tokens":2}"#;
    let flat = |value: &str| format!(r#""reasoning_tokens":{value}"#);
    let cases = [
        (vec![flat("1")], Some("1")),
        (vec![format!("{},{nested}", flat("1"))], Some("2")),
        (vec![format!("{},{nested}", flat("-1"))], Some("2")),
        (
            vec![format!(r#"{},"completion_tokens_details":null"#, flat("1"))],
            Some("1"),
        ),
        // A later null clears the count.
        (vec![flat("1"), flat("null")], None),
    ];
    for (snapshots, reasoning) in cases {
        let usage = snapshots.iter().map(|usage| format!(
            "data: {{\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"k2\",\"choices\":[],\"usage\":{{\"prompt_tokens\":3,\"completion_tokens\":4,\"total_tokens\":7,{usage}}}}}\n\n"
        )).collect();
        let sse = [chunk("{}", r#""stop""#), usage, "data: [DONE]\n\n".to_owned()].concat();
        let upstream = StreamUpstream::start([Reply::sse(sse)]).await;
        let exchange = exchange(&upstream, "kimi-k2");
        let streams = Streams::new();
        let (started, id, _request) = run(&streams, &exchange, "chat", CHAT, usize::MAX).await;
        let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let records = records(&published);
        let last = records.iter().rfind(|r| r.starts_with("event: x_ck.usage")).unwrap();
        // The canonical counts follow the native value.
        let (_, counts) = last.split_once("},\"final\":").unwrap();
        let reported = counts.split_once("\"reasoning_tokens\":").map(|(_, rest)| &rest[..1]);
        assert_eq!(reported, reasoning, "{last}");
        assert!(last.contains("\"output_tokens\":4,\"total_tokens\":7"), "{last}");
    }
}
