use super::*;

const RECORDED: &str = include_str!("recorded.sse");

/// The same answer to an unstored request: the reasoning comes encrypted, differently in the
/// closing event of the item and in the final response.
fn encrypted_twice() -> String {
    let mut parts = RECORDED.split(r#""status":"completed","summary":[]"#);
    let mut answer = parts.next().unwrap().to_owned();
    for (index, part) in parts.enumerate() {
        answer += &format!(r#""encrypted_content":"seal-{index}","status":"completed","summary":[]{part}"#);
    }
    assert!(answer.contains("seal-1"));
    answer
}

#[tokio::test]
async fn recorded_meta_stream_reaches_every_client() {
    for (protocol, body) in [
        ("responses", RESPONSES),
        ("chat", CHAT),
        ("anthropic", ANTHROPIC),
        ("gemini", GEMINI),
    ] {
        let upstream = StreamUpstream::start([
            Reply::sse(RECORDED),
            Reply::sse(encrypted_twice()),
            Reply::sse(encrypted_twice()),
        ])
        .await;
        let (streams, exchange) = (Streams::new(), exchange(&upstream));
        for (mode, encrypted) in [
            (BodyMode::Streaming, false),
            (BodyMode::Streaming, true),
            (BodyMode::Buffered, true),
        ] {
            let streaming = mode == BodyMode::Streaming;
            let mut body: Value = serde_json::from_slice(body).unwrap();
            if protocol != "gemini" {
                body["stream"] = json!(streaming);
            }
            let body = serde_json::to_vec(&body).unwrap();
            let (started, id, _request) = run(&streams, &exchange, protocol, Operation::Generate, &body, 7).await;
            let (outcome, published, mut stream) = finish(&streams, started.unwrap(), id).await;
            outcome.unwrap();
            assert_eq!(published.terminal, Some(Terminal::Done), "{protocol}");
            let usage = records(&published)
                .iter()
                .find_map(|raw| raw.strip_prefix("event: x_ck.usage\n").and_then(|raw| data(raw).next()))
                .unwrap();
            assert_usage(
                &usage["usage"],
                ["/input_tokens", "/output_tokens", "/reasoning_tokens"],
                [17, 162, 152],
            );
            let out = egress(&streams, protocol, &mut stream, id, mode).await;
            assert_reply(protocol, streaming, &out);
            // A Responses stream shows the item twice, at its end and in the final response. A
            // Claude client gets it once, as the signature of the thinking block.
            let shown = match (protocol, encrypted) {
                ("responses", true) => 1 + usize::from(streaming),
                ("anthropic", true) => 1,
                _ => 0,
            };
            assert_eq!(out.matches("seal-0").count(), shown, "{protocol}: {out}");
            assert!(!out.contains("seal-1"), "{protocol}: {out}");
        }
    }
}

fn data(raw: &str) -> impl Iterator<Item = Value> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|line| *line != "[DONE]")
        .map(|line| serde_json::from_str(line).unwrap())
}

fn assert_reply(protocol: &str, streaming: bool, out: &str) {
    let mut docs: Vec<Value> = if streaming {
        data(out).collect()
    } else {
        vec![serde_json::from_str(out).unwrap()]
    };
    // Encrypted reasoning may leave an empty block ahead of the text.
    let blocks = match protocol {
        "anthropic" => "/content",
        _ => "/candidates/0/content/parts",
    };
    if let (false, Some(blocks)) = (streaming, docs[0].pointer_mut(blocks)) {
        blocks.as_array_mut().unwrap().retain(|block| block["text"].is_string());
    }
    let (text, stop, terminal) = match (protocol, streaming) {
        ("responses", true) => ("/delta", "/type", "response.completed"),
        ("responses", false) => ("/output/1/content/0/text", "/status", "completed"),
        ("chat", true) => ("/choices/0/delta/content", "/choices/0/finish_reason", "stop"),
        ("chat", false) => ("/choices/0/message/content", "/choices/0/finish_reason", "stop"),
        ("anthropic", true) => ("/delta/text", "/type", "message_stop"),
        ("anthropic", false) => ("/content/0/text", "/stop_reason", "end_turn"),
        ("gemini", _) => (
            "/candidates/0/content/parts/0/text",
            "/candidates/0/finishReason",
            "STOP",
        ),
        _ => unreachable!(),
    };
    let text: String = docs.iter().filter_map(|doc| doc.pointer(text)?.as_str()).collect();
    assert_eq!(text, "pong 42", "{protocol}: {out}");
    assert!(
        docs.iter()
            .any(|doc| doc.pointer(stop).and_then(Value::as_str) == Some(terminal)),
        "{protocol}: {out}"
    );
    assert_client_metadata(protocol, streaming, out, &docs);
}

fn assert_client_metadata(protocol: &str, streaming: bool, out: &str, docs: &[Value]) {
    match protocol {
        "responses" => {
            let snapshots: Vec<_> = if streaming {
                assert!(out.ends_with("data: [DONE]\n\n"));
                docs.iter().filter_map(|doc| doc.get("response")).collect()
            } else {
                docs.iter().collect()
            };
            for response in &snapshots {
                assert_eq!(response["created_at"].as_u64(), Some(1798621902));
            }
            let last = snapshots.last().unwrap();
            assert_eq!(last["completed_at"].as_u64(), Some(1798621902));
            assert_usage(
                &last["usage"],
                [
                    "/input_tokens",
                    "/output_tokens",
                    "/output_tokens_details/reasoning_tokens",
                ],
                [17, 162, 152],
            );
        }
        "chat" => {
            if streaming {
                assert!(out.ends_with("data: [DONE]\n\n"));
            }
            for doc in docs {
                assert_eq!(doc["created"].as_u64(), Some(1798621902));
            }
            assert_usage(
                latest(docs, "usage"),
                [
                    "/prompt_tokens",
                    "/completion_tokens",
                    "/completion_tokens_details/reasoning_tokens",
                ],
                [17, 162, 152],
            );
        }
        "anthropic" => {
            assert_usage(latest(docs, "usage"), ["/input_tokens", "/output_tokens"], [17, 162]);
        }
        "gemini" => {
            // Gemini counts thoughts separately from the candidate's tokens.
            assert_usage(
                latest(docs, "usageMetadata"),
                [
                    "/promptTokenCount",
                    "/candidatesTokenCount",
                    "/thoughtsTokenCount",
                    "/totalTokenCount",
                ],
                [17, 10, 152, 179],
            );
        }
        _ => unreachable!(),
    }
}

fn latest<'a>(docs: &'a [Value], key: &str) -> &'a Value {
    docs.iter()
        .rev()
        .filter_map(|doc| doc.get(key))
        .find(|v| v.is_object())
        .unwrap()
}

fn assert_usage<const N: usize>(usage: &Value, fields: [&str; N], counts: [u64; N]) {
    for (field, count) in fields.into_iter().zip(counts) {
        assert_eq!(
            usage.pointer(field).and_then(Value::as_u64),
            Some(count),
            "{field}: {usage}"
        );
    }
}

#[tokio::test]
async fn recorded_meta_reasoning_is_not_replayed_without_content() {
    let upstream = StreamUpstream::start([Reply::sse(RECORDED), Reply::sse(sse())]).await;
    let (streams, exchange) = (Streams::new(), exchange(&upstream));
    let (started, id, _request) = run(&streams, &exchange, "responses", Operation::Generate, RESPONSES, 7).await;
    let (outcome, _, mut stream) = finish(&streams, started.unwrap(), id).await;
    outcome.unwrap();
    let reply = egress(&streams, "responses", &mut stream, id, BodyMode::Buffered).await;
    let reply: Value = serde_json::from_str(&reply).unwrap();
    let output = reply["output"].as_array().unwrap();
    assert_eq!(output[0]["id"], "rs_recorded:rs_reasoning");
    assert_eq!(output[0]["summary"], json!([]));
    assert!(output[0].get("encrypted_content").is_none());
    let mut input = vec![json!({"role":"user","content":"hi"})];
    input.extend_from_slice(output);
    input.push(json!({"role":"user","content":"Again?"}));
    let body = json!({"model":"client-model","stream":true,"input":input}).to_string();
    let (started, id, _request) = run(
        &streams,
        &exchange,
        "responses",
        Operation::Generate,
        body.as_bytes(),
        7,
    )
    .await;
    finish(&streams, started.unwrap(), id).await.0.unwrap();
    let sent = json_body(&upstream.captured()[1]);
    let input = sent["input"].as_array().unwrap();
    assert_eq!(input.len(), 3, "{input:?}");
    assert_eq!(input[0]["content"], "hi");
    assert_eq!(input[1]["content"][0]["text"], "pong 42");
    assert_eq!(input[2]["content"], "Again?");
}
