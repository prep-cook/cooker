use super::*;

const WANT: &str = r#"{"model":"x"}"#;

fn part(arguments: &str, first: bool, finish: &str) -> String {
    let arguments = serde_json::to_string(arguments).unwrap();
    let head = if first {
        r#""id":"call_1","type":"function","#
    } else {
        ""
    };
    let name = if first { r#""name":"probe","# } else { "" };
    chunk(
        &format!(r#"{{"tool_calls":[{{"index":0,{head}"function":{{{name}"arguments":{arguments}}}}}]}}"#),
        finish,
    )
}

/// The `data:` values a `protocol` client gets for a relay stream of `parts`, usage and `[DONE]`.
async fn answer(protocol: &str, body: &[u8], parts: &[String]) -> Vec<Value> {
    let usage = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":3,\"total_tokens\":8}}\n\n";
    let reply = [parts.concat(), usage.to_owned(), "data: [DONE]\n\n".to_owned()].concat();
    let upstream = StreamUpstream::start([Reply::sse(reply)]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, body, 64).await;
    let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    let out = egress(&streams, protocol, &mut stream, id, BodyMode::Streaming).await;
    out.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

/// A `finish_reason` that arrives while a call's arguments are still open ends nothing: the
/// later parts reach the client, inside the open block, whether or not the reason is repeated.
#[tokio::test]
async fn an_early_finish_reason_keeps_the_tool_call_open() {
    let tool_calls = r#""tool_calls""#;
    for last in [tool_calls, "null"] {
        let parts = [part("{", true, tool_calls), part(r#""model":"x"}"#, false, last)];
        let events = answer("anthropic", ANTHROPIC, &parts).await;
        let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        let arguments: String = events
            .iter()
            .filter_map(|e| e["delta"]["partial_json"].as_str())
            .collect();
        assert_eq!(arguments, WANT, "{last}: {events:?}");
        let stop = kinds.iter().position(|&k| k == "content_block_stop").unwrap();
        assert!(!kinds[stop..].contains(&"content_block_delta"), "{kinds:?}");
        let delta = events.iter().find(|e| e["type"] == "message_delta").unwrap();
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        assert_eq!(delta["usage"]["output_tokens"], 3);
        assert_eq!(kinds.last(), Some(&"message_stop"));
    }
}

/// Arguments that never become JSON end the answer at `[DONE]`; a truncating reason ends it at
/// once. The usage between the reason and `[DONE]` tells the two apart.
#[tokio::test]
async fn unfinished_arguments_end_with_the_stream() {
    let usage = r#"data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"up-model","choices":[],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}"#;
    for (finish_reason, held) in [("tool_calls", true), ("length", false)] {
        let cut = part("{", true, &format!("\"{finish_reason}\""));
        let upstream = StreamUpstream::start([Reply::sse(format!("{cut}{usage}\n\ndata: [DONE]\n\n"))]).await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        let (started, id, _request) = run(&streams, &exchange, "chat", Operation::Generate, CHAT, 64).await;
        let (outcome, published, _stream) = finish(&streams, started.unwrap(), id).await;
        outcome.unwrap();
        let records = records(&published);
        let at = |text: &str| -> Vec<usize> {
            let found = records.iter().enumerate().filter(|(_, record)| record.contains(text));
            found.map(|(position, _)| position).collect()
        };
        let finishes = at(&format!(r#""finish_reason":"{finish_reason}""#));
        let usages = at(r#""total_tokens":8"#);
        assert_eq!((finishes.len(), usages.is_empty()), (1, false), "{records:?}");
        assert_eq!(finishes[0] > usages[0], held, "{finish_reason}: {records:?}");
    }
}

/// A call whose first part has a name and no `arguments`, or empty ones, stays open like one with
/// unfinished arguments, and ends at `[DONE]` with an empty input when none ever arrive.
#[tokio::test]
async fn a_call_named_before_its_arguments_stays_open() {
    let named = chunk(
        r#"{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"probe"}}]}"#,
        r#""tool_calls""#,
    );
    for (parts, want) in [
        (vec![named.clone(), part(WANT, false, "null")], WANT),
        (vec![named], ""),
        (vec![part("", true, r#""tool_calls""#)], ""),
    ] {
        let events = answer("anthropic", ANTHROPIC, &parts).await;
        let arguments: String = events
            .iter()
            .filter_map(|e| e["delta"]["partial_json"].as_str())
            .collect();
        assert_eq!(arguments, want, "{events:?}");
        let start = events.iter().find(|e| e["type"] == "content_block_start").unwrap();
        assert_eq!(start["content_block"]["input"], json!({}));
        assert!(events.iter().any(|e| e["type"] == "content_block_stop"), "{events:?}");
        let delta = events.iter().find(|e| e["type"] == "message_delta").unwrap();
        assert_eq!(delta["delta"]["stop_reason"], "tool_use");
        assert_eq!(events.last().unwrap()["type"], "message_stop");
    }
}
