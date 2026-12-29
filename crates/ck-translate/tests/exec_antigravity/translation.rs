use super::*;
use serde_json::json;

fn response(parts: &[Value], reason: Option<&str>) -> Value {
    let mut candidate = json!({"content":{"role":"model","parts":parts}});
    let mut root = json!({"responseId":"response-a","modelVersion":"gemini-3-flash"});
    if let Some(reason) = reason {
        candidate["finishReason"] = json!(reason);
        root["usageMetadata"] = json!({"promptTokenCount":7,"candidatesTokenCount":2,"totalTokenCount":9});
    }
    root["candidates"] = json!([candidate]);
    json!({"response":root})
}

fn with_responses(s: &mut Value, streaming: bool, replies: &[Value]) {
    let mut payload: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
    payload["stream"] = json!(streaming);
    s["op"] = json!(if streaming { "stream" } else { "execute" });
    s["payload"] = json!(payload.to_string());
    s["upstream"] = if streaming {
        let body: String = replies.iter().map(|r| format!("data: {r}\n\n")).collect();
        json!({"status":200,"headers":[["content-type","text/event-stream"]],"body":body})
    } else {
        json!({"status":200,"headers":[],"body":replies[0].to_string()})
    };
}

#[tokio::test]
async fn antigravity_stream_refusal_after_text_keeps_its_reason() {
    for name in [
        "openai_stream",
        "claude_stream_gemini_model",
        "responses_stream",
        "gemini_stream",
    ] {
        let streams = Streams::new();
        let mut scenario = scenario(name);
        let text = response(&[json!({"text":"Partial answer"})], None);
        let refusal = json!({"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Invalid input"}});
        with_responses(&mut scenario, true, &[text, refusal]);
        let run = run(&streams, &scenario).await;
        let (outcome, published, _) = produce(&streams, run.started.unwrap()).await;
        let error = outcome.unwrap_err();
        assert_eq!(error.status, 400, "{name}");
        assert_eq!(published.terminal, Some(Terminal::UpstreamError), "{name}");
        let text = published
            .records
            .iter()
            .map(|r| String::from_utf8_lossy(r))
            .collect::<String>();
        assert!(text.contains("Partial answer"), "{name}: {text}");
        let error: Value = published
            .records
            .iter()
            .find_map(|record| {
                let record = std::str::from_utf8(record).unwrap();
                let record = record.strip_prefix("event: x_ck.error\n")?;
                let data = record.lines().find_map(|line| line.strip_prefix("data: ")).unwrap();
                Some(serde_json::from_str(data).unwrap())
            })
            .expect("canonical stream error");
        assert_eq!(
            error["reported_error"]["client"]["message"], "Invalid input",
            "{name}: {error}"
        );
        assert_eq!(error["reported_error"]["client"]["rpc_status"], "INVALID_ARGUMENT");
    }
}

#[tokio::test]
async fn translation_parallel_chat_calls_keep_stream_wide_indices() {
    let streams = Streams::new();
    let mut s = scenario("openai_stream");
    let call = |name: &str| json!({"functionCall":{"name":name,"args":{"q":name}}});
    let frames = [
        response(&[call("first")], None),
        response(&[call("second"), call("third")], None),
    ];
    with_responses(&mut s, true, &frames);
    let run = run(&streams, &s).await;
    let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
    outcome.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    let chat = delivered(&streams, &mut owner, Client::Chat, Operation::Generate, true);
    let chunks: Vec<Value> = chat
        .lines()
        .filter_map(|line| serde_json::from_str(line.strip_prefix("data: ")?).ok())
        .collect();
    let calls: Vec<_> = chunks
        .iter()
        .filter_map(|chunk| chunk["choices"][0]["delta"]["tool_calls"].as_array())
        .flatten()
        .filter(|call| call["function"]["name"].is_string())
        .collect();
    assert_eq!(
        calls
            .iter()
            .map(|call| call["index"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [0, 1, 2]
    );
    assert!(
        chunks
            .iter()
            .any(|chunk| chunk["choices"][0]["finish_reason"] == "tool_calls")
    );
}

#[tokio::test]
async fn translation_chat_finish_keeps_native_reason_and_prioritizes_truncation() {
    for streaming in [true, false] {
        for (reason, normalized) in [
            ("MAX_TOKENS", "length"),
            ("SAFETY", "content_filter"),
            ("RECITATION", "content_filter"),
            ("STOP", "tool_calls"),
        ] {
            let mut s = scenario("openai_stream");
            let args = if reason == "STOP" { json!({}) } else { json!("{") };
            let reply = response(&[json!({"functionCall":{"name":"lookup","args":args}})], Some(reason));
            with_responses(&mut s, streaming, &[reply]);
            let streams = Streams::new();
            let run = run(&streams, &s).await;
            let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
            outcome.unwrap();
            let native = format!(r#""native_finish_reason":"{reason}""#);
            let finish = format!(r#""finish_reason":"{normalized}""#);
            let records = String::from_utf8(published.bytes()).unwrap();
            assert!(
                records
                    .lines()
                    .any(|line| line.contains(&native) && line.contains(&finish)),
                "{records}"
            );
            let client = delivered(&streams, &mut owner, Client::Chat, Operation::Generate, streaming);
            assert!(client.contains(&finish), "{client}");
        }
    }
}

#[tokio::test]
async fn translation_responses_finishes_preserve_partial_output_and_usage() {
    for streaming in [true, false] {
        for (reason, status) in [
            ("BLOCKLIST", "incomplete"),
            ("RECITATION", "incomplete"),
            ("MALFORMED_FUNCTION_CALL", "failed"),
        ] {
            let mut s = scenario("responses_stream");
            let mut reply = response(&[json!({"text":"partial answer"})], Some(reason));
            reply["response"]["candidates"][0]["finishMessage"] = json!("private upstream diagnostic");
            with_responses(&mut s, streaming, &[reply]);
            let streams = Streams::new();
            let run = run(&streams, &s).await;
            let (outcome, published, mut owner) = produce(&streams, run.started.unwrap()).await;
            assert_eq!(outcome.is_err(), status == "failed", "{outcome:?}");
            assert_eq!(usage(&published).unwrap()["total_tokens"], 9);
            let records = String::from_utf8(published.bytes()).unwrap();
            assert!(records.contains("partial answer"), "{records}");
            assert!(!records.contains("private upstream diagnostic"));
            if status == "incomplete" {
                let client = delivered(&streams, &mut owner, Client::Responses, Operation::Generate, streaming);
                assert!(
                    client.contains(r#""status":"incomplete""#) && client.contains(r#""reason":"content_filter""#),
                    "{client}"
                );
            } else {
                assert!(!records.contains("apply_patch"), "{records}");
            }
        }
    }
}

#[tokio::test]
async fn translation_responses_treats_null_settings_as_absent_but_preserves_zero() {
    for value in [Value::Null, json!(0)] {
        let mut s = scenario("responses_stream");
        s["payload"] = json!(
            json!({"model":"gemini-3-flash","input":"test","stream":true,
            "temperature":value,"top_p":value,"max_output_tokens":null,"instructions":null})
            .to_string()
        );
        let streams = Streams::new();
        let run = run(&streams, &s).await;
        assert!(run.started.is_ok());
        let body: Value = serde_json::from_slice(&run.captured[0].body).unwrap();
        let request = &body["request"];
        assert!(request.get("systemInstruction").is_none(), "{request}");
        for key in ["temperature", "topP"] {
            assert_eq!(
                request["generationConfig"].get(key),
                (!value.is_null()).then_some(&value)
            );
        }
    }
}

#[tokio::test]
async fn translation_forwards_chat_and_messages_stop_sequences() {
    for (name, field, stop, expected) in [
        ("openai_stream", "stop", json!("END"), Some(json!(["END"]))),
        (
            "openai_stream",
            "stop",
            json!(["END", "STOP"]),
            Some(json!(["END", "STOP"])),
        ),
        ("openai_stream", "stop", Value::Null, None),
        (
            "claude_stream_gemini_model",
            "stop_sequences",
            json!(["END", "2", "3", "4", "5", "6"]),
            Some(json!(["END", "2", "3", "4", "5", "6"])),
        ),
    ] {
        let mut s = scenario(name);
        let mut payload: Value = serde_json::from_str(s["payload"].as_str().unwrap()).unwrap();
        payload[field] = stop;
        s["payload"] = json!(payload.to_string());
        let streams = Streams::new();
        let run = run(&streams, &s).await;
        assert!(run.started.is_ok());
        let body: Value = serde_json::from_slice(&run.captured[0].body).unwrap();
        assert_eq!(
            body["request"]["generationConfig"].get("stopSequences"),
            expected.as_ref(),
            "{body}"
        );
    }
}

const SERVER_SIGNATURE: &str = "EiIKIAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const SERVER_RESULT_SIGNATURE: &str = "EiIKIAECAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const SERVER_LEADING_SIGNATURE: &str = "EiIKIAEDAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const CALL_SIGNATURE: &str = "EiIKIAEBAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const BYPASS: &str = "skip_thought_signature_validator";

fn responses_tool_scenario(session: &str, stream: bool) -> (Value, Value) {
    let mut s = scenario("gemini_execute_basic");
    s["source"] = json!("openai-response");
    s["headers"] = json!({"Session-Id":session});
    let payload = json!({
        "model":"gemini-3-flash", "stream":stream,
        "input":[{"role":"user","content":"Find the weather"}],
        "tools":[{"type":"function","name":"weather","parameters":{"type":"object"}}]
    });
    s["payload"] = json!(payload.to_string());
    (s, payload)
}

fn response_output(delivered: &str, stream: bool) -> Vec<Value> {
    let response: Value = if stream {
        delivered
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .find_map(|data| {
                let event: Value = serde_json::from_str(data).ok()?;
                (event["type"] == "response.completed").then(|| event["response"].clone())
            })
            .expect("completed response")
    } else {
        serde_json::from_str(delivered).unwrap()
    };
    response["output"].as_array().unwrap().clone()
}

fn sent_call_signature(run: &Run) -> Value {
    let sent: Value = serde_json::from_slice(&run.captured[0].body).unwrap();
    sent["request"]["contents"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .find(|part| part["functionCall"]["name"] == "weather")
        .unwrap_or_else(|| panic!("missing function call: {sent}"))["thoughtSignature"]
        .clone()
}

#[tokio::test]
async fn server_tool_thought_signature_stays_off_buffered_responses_calls() {
    server_tool_thought_signature_round_trip(false).await;
}

#[tokio::test]
async fn server_tool_thought_signature_stays_off_streamed_responses_calls() {
    server_tool_thought_signature_round_trip(true).await;
}

async fn server_tool_thought_signature_round_trip(stream: bool) {
    let streams = Streams::new();
    for signature in [None, Some(CALL_SIGNATURE)] {
        let session = format!("server-tool-signature-{stream}-{}", signature.is_some());
        let (mut s, mut payload) = responses_tool_scenario(&session, stream);
        let server = json!({"toolCall":{"id":"search","toolType":"GOOGLE_SEARCH_WEB","args":{}},"thoughtSignature":SERVER_SIGNATURE});
        let leading = json!({"text":"","thoughtSignature":SERVER_LEADING_SIGNATURE});
        let detached = json!({"text":"","thoughtSignature":SERVER_SIGNATURE});
        let mut call = json!({"functionCall":{"id":"call_weather","name":"weather","args":{}}});
        if let Some(signature) = signature {
            call["thoughtSignature"] = json!(signature);
        }
        let result = json!({"toolResponse":{"id":"search","toolType":"GOOGLE_SEARCH_WEB","response":{}},"thoughtSignature":SERVER_RESULT_SIGNATURE});
        let replies = if stream {
            vec![
                response(&[leading, server], None),
                response(&[detached, call], None),
                response(&[result], Some("STOP")),
            ]
        } else {
            vec![response(&[leading, server, detached, call, result], Some("STOP"))]
        };
        with_responses(&mut s, stream, &replies);
        let run1 = run(&streams, &s).await;
        let (outcome, _, mut owner) = produce(&streams, run1.started.unwrap()).await;
        outcome.unwrap();
        let text = delivered(&streams, &mut owner, run1.client, run1.operation, run1.streaming);
        let output = response_output(&text, stream);
        let session_key = format!("responses:{session}");
        let ledger = ck_provider::cache::replay_get("gemini-3-flash", &session_key).unwrap();
        assert_eq!(ledger.len(), 1, "{session}");
        let item: Value = serde_json::from_slice(&ledger[0]).unwrap();
        assert_eq!(item["type"], "function_call_part");
        assert_eq!(item["thoughtSignature"].as_str(), signature, "{session}");
        let carriers = output.iter().filter(|item| item["type"] == "reasoning").count();
        let call_id = output.iter().find(|item| item["type"] == "function_call").unwrap()["call_id"].clone();
        let mut history = payload["input"].as_array().unwrap().clone();
        history.extend(output);
        history.push(json!({"type":"function_call_output","call_id":call_id,"output":"sunny"}));
        payload["input"] = json!(history);
        s["payload"] = json!(payload.to_string());
        with_responses(&mut s, stream, &[response(&[json!({"text":"Sunny"})], Some("STOP"))]);
        let run2 = run(&streams, &s).await;
        assert_eq!(sent_call_signature(&run2), signature.unwrap_or(BYPASS), "{session}");
        produce(&streams, run2.started.unwrap()).await.0.unwrap();
        assert_eq!(carriers, usize::from(signature.is_some()), "{session}: {text}");
    }
}

#[tokio::test]
async fn mismatched_tool_context_clears_replayed_thought_signature() {
    let streams = Streams::new();
    for stream in [false, true] {
        let session = format!("mismatched-tool-context-{stream}");
        let (mut s, mut payload) = responses_tool_scenario(&session, stream);
        let call =
            json!({"functionCall":{"id":"call_weather","name":"weather","args":{}},"thoughtSignature":CALL_SIGNATURE});
        with_responses(&mut s, stream, &[response(&[call], Some("STOP"))]);
        let first = run(&streams, &s).await;
        produce(&streams, first.started.unwrap()).await.0.unwrap();

        let input = payload["input"].as_array_mut().unwrap();
        input.push(json!({"type":"function_call","call_id":"call_weather","name":"weather","arguments":"{}"}));
        input.push(json!({"type":"function_call_output","call_id":"call_weather","output":"sunny"}));
        s["payload"] = json!(payload.to_string());
        let message = "Tool type of function_call part does not match with tool call context";
        s["upstream"] = json!({"status":400,"body":json!({"error":{"message":message}}).to_string()});
        let refused = run(&streams, &s).await;
        assert_eq!(sent_call_signature(&refused), CALL_SIGNATURE);
        let error = refused.started.err().unwrap();
        assert_eq!(error.status, 400);
        assert!(String::from_utf8_lossy(&error.body).contains(message));

        with_responses(&mut s, stream, &[response(&[json!({"text":"Sunny"})], Some("STOP"))]);
        let clean = run(&streams, &s).await;
        assert_eq!(sent_call_signature(&clean), BYPASS);
        produce(&streams, clean.started.unwrap()).await.0.unwrap();
    }
}

const TEXT_SIGNATURE: &str = "EiIKIAEEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const THOUGHT_SIGNATURE: &str = "EiIKIAEFAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

fn signed_text(text: &str, signature: &str) -> Value {
    json!({"text":text,"thoughtSignature":signature})
}

fn signed_thought(text: &str, signature: &str) -> Value {
    json!({"text":text,"thought":true,"thoughtSignature":signature})
}

fn server_tool() -> Value {
    json!({"toolCall":{"id":"search","toolType":"GOOGLE_SEARCH_WEB","args":{}},"thoughtSignature":SERVER_SIGNATURE})
}

async fn server_tool_neighbors(
    name: &str,
    stream: bool,
    parts: &[Value],
    messages: &[&str],
    expected: &[Value],
    ledger_kind: Option<&str>,
) {
    let session = format!("server-tool-neighbors-{name}-{stream}");
    let (mut s, mut payload) = responses_tool_scenario(&session, stream);
    let streams = Streams::new();
    let replies = if stream {
        parts
            .iter()
            .map(|part| response(std::slice::from_ref(part), None))
            .chain([response(&[], Some("STOP"))])
            .collect::<Vec<_>>()
    } else {
        vec![response(parts, Some("STOP"))]
    };
    let replies: Vec<_> = replies
        .into_iter()
        .map(|mut reply| {
            reply["response"]["responseId"] = json!(session);
            reply
        })
        .collect();
    with_responses(&mut s, stream, &replies);
    let first = run(&streams, &s).await;
    let (outcome, _, mut owner) = produce(&streams, first.started.unwrap()).await;
    outcome.unwrap();
    let rendered = delivered(&streams, &mut owner, first.client, first.operation, stream);
    let output = response_output(&rendered, stream);
    let visible: Vec<_> = output
        .iter()
        .filter(|item| item["type"] == "message")
        .map(|item| item["content"][0]["text"].as_str().unwrap())
        .collect();
    assert_eq!(visible, messages, "{session}: {output:?}");

    let model = "gemini-3-flash";
    let key = format!("responses:{session}");
    let (ledger, snapshot) = ck_provider::cache::replay_get_with_snapshot(model, &key);
    // Check the returned items independently of signature restoration from the replay ledger.
    if ledger.is_some() {
        assert!(ck_provider::cache::replay_delete_if_unchanged(model, &key, &snapshot));
    }
    let history = payload["input"].as_array_mut().unwrap();
    history.extend(output);
    history.push(json!({"role":"user","content":"Continue"}));
    s["payload"] = json!(payload.to_string());
    with_responses(&mut s, stream, &[response(&[json!({"text":"Sunny"})], Some("STOP"))]);
    let second = run(&streams, &s).await;
    let sent: Value = serde_json::from_slice(&second.captured[0].body).unwrap();
    let model_parts: Vec<_> = sent["request"]["contents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|turn| turn["role"] == "model")
        .flat_map(|turn| turn["parts"].as_array().unwrap())
        .cloned()
        .collect();
    assert_eq!(model_parts, expected, "{session}: {sent}");
    produce(&streams, second.started.unwrap()).await.0.unwrap();

    if let Some(kind) = ledger_kind {
        let ledger = ledger.unwrap_or_default();
        assert_eq!(ledger.len(), 1, "{session}");
        let item: Value = serde_json::from_slice(&ledger[0]).unwrap();
        assert_eq!(item["targetKind"], kind, "{session}");
        assert_eq!(item["thoughtSignature"], expected[0]["thoughtSignature"], "{session}");
    }
}

#[tokio::test]
async fn server_tool_preserves_inline_text_signature() {
    let text = signed_text("Hi", TEXT_SIGNATURE);
    for stream in [true, false] {
        server_tool_neighbors(
            "inline",
            stream,
            &[text.clone(), server_tool()],
            &["Hi"],
            std::slice::from_ref(&text),
            Some("text"),
        )
        .await;
    }
}

#[tokio::test]
async fn server_tool_preserves_leading_text_signature() {
    let leading = signed_text("", TEXT_SIGNATURE);
    for stream in [true, false] {
        server_tool_neighbors(
            "leading-text",
            stream,
            &[leading.clone(), json!({"text":"Hi"}), server_tool()],
            &["Hi"],
            &[signed_text("Hi", TEXT_SIGNATURE)],
            Some("text"),
        )
        .await;
    }
}

#[tokio::test]
async fn server_tool_preserves_leading_thought_signature() {
    let leading = signed_text("", THOUGHT_SIGNATURE);
    for stream in [false, true] {
        server_tool_neighbors(
            "leading-thought",
            stream,
            &[leading.clone(), json!({"text":"Plan","thought":true}), server_tool()],
            &[],
            &[signed_thought("Plan", THOUGHT_SIGNATURE)],
            Some("thought"),
        )
        .await;
    }
}

#[tokio::test]
async fn server_tool_splits_messages_before_later_signature() {
    let before = json!({"text":"Before"});
    let after = signed_text("After", TEXT_SIGNATURE);
    for stream in [false, true] {
        server_tool_neighbors(
            "split",
            stream,
            &[before.clone(), server_tool(), after.clone()],
            &["Before", "After"],
            &[before.clone(), after.clone()],
            None,
        )
        .await;
    }
}

#[tokio::test]
async fn server_tool_preserves_empty_signed_thought() {
    let thought = signed_thought("", THOUGHT_SIGNATURE);
    for stream in [true, false] {
        server_tool_neighbors(
            "empty-thought",
            stream,
            &[server_tool(), thought.clone()],
            &[],
            std::slice::from_ref(&thought),
            None,
        )
        .await;
    }
}

#[tokio::test]
async fn server_tool_preserves_empty_thought_signature_in_ledger() {
    let thought = signed_thought("", THOUGHT_SIGNATURE);
    let text = json!({"text":"Plan","thought":true});
    for stream in [true, false] {
        server_tool_neighbors(
            "empty-thought-run",
            stream,
            &[server_tool(), thought.clone(), text.clone()],
            &[],
            &[signed_thought("Plan", THOUGHT_SIGNATURE)],
            Some("thought"),
        )
        .await;
    }
}
