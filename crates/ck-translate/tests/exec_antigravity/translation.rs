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
