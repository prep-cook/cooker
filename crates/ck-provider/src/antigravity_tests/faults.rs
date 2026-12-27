//! Requests that failed or changed without need, each against a loopback upstream.

use super::*;

/// The paths and bodies the upstream received.
type Seen = Arc<std::sync::Mutex<Vec<(String, String)>>>;

/// Runs one request of `source` for `model` against an upstream that answers every post
/// with a short completion and a token count.
async fn run(
    op: &str,
    source: &str,
    model: &str,
    alt: Option<&str>,
    payload: &str,
) -> (Result<(), ExecError>, Vec<(String, String)>) {
    let seen = Seen::default();
    let log = seen.clone();
    let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
        let log = log.clone();
        async move {
            let path = req.uri().path().to_owned();
            let body = axum::body::to_bytes(req.into_body(), usize::MAX).await.unwrap();
            log.lock()
                .unwrap()
                .push((path, String::from_utf8_lossy(&body).into_owned()));
            r#"{"totalTokens":3,"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut s = scenario("gemini_execute_basic").clone();
    s["auth_id"] = Value::String(format!("ag-faults-{op}-{source}"));
    s["attributes"] = serde_json::json!({ "base_url": base });
    s["op"] = op.into();
    s["source"] = source.into();
    s["response"] = Value::Null;
    s["model"] = model.into();
    s["alt"] = alt.map_or(Value::Null, Value::from);
    s["payload"] = payload.into();
    s["original"] = Value::Null;
    let result = AntigravityExecutor::default()
        .execute_reported(&credential(&s, ""), request(&s), &Config::default())
        .await
        .map(drop);
    let seen = seen.lock().unwrap().clone();
    (result, seen)
}

/// A count takes a fragment of a conversation: a tool result without its call is counted,
/// while a generation of the same history is still refused.
#[tokio::test]
async fn a_count_takes_a_tool_result_without_its_call() {
    let payload = r#"{"model":"gemini-3-flash","max_tokens":8,"messages":[{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"42"}]}]}"#;
    let (result, seen) = run("count", "claude", "gemini-3-flash", None, payload).await;
    assert!(result.is_ok(), "{:?}", result.err().map(|e| e.body));
    assert_eq!(seen.len(), 1);
    assert!(seen[0].0.ends_with(":countTokens"));
    assert!(seen[0].1.contains("functionResponse"), "{}", seen[0].1);
    let (result, seen) = run("execute", "claude", "gemini-3-flash", None, payload).await;
    assert_eq!(result.unwrap_err().status, 400);
    assert!(seen.is_empty());
}

/// A native Gemini count keeps a function response whose call is not in the request.
#[tokio::test]
async fn a_native_count_keeps_a_function_response_without_its_call() {
    let payload = r#"{"contents":[{"role":"user","parts":[{"functionResponse":{"id":"c1","name":"lookup","response":{"result":"42"}}}]}]}"#;
    let (result, seen) = run("count", "gemini", "gemini-3-flash", None, payload).await;
    assert!(result.is_ok(), "{:?}", result.err().map(|e| e.body));
    assert!(seen[0].1.contains("functionResponse"), "{}", seen[0].1);
}

/// The summary turn of a compaction is free text, whatever format the caller's answers take.
#[tokio::test]
async fn compaction_drops_the_answer_schema() {
    let payload = r#"{"model":"gemini-3-flash","input":"hello","text":{"format":{"type":"json_schema","name":"a","schema":{"type":"object","properties":{"answer":{"type":"string"}}}}}}"#;
    let (result, seen) = run(
        "execute",
        "openai-response",
        "gemini-3-flash",
        Some(gemini::COMPACT_ALT),
        payload,
    )
    .await;
    assert!(result.is_ok(), "{:?}", result.err().map(|e| e.body));
    let body = &seen[0].1;
    for field in ["responseSchema", "responseJsonSchema", "responseMimeType", "answer"] {
        assert!(!body.contains(field), "{field}: {body}");
    }
}

/// The parameters of each tool declaration the upstream received for a Gemini request
/// declaring `declarations`.
async fn cleaned_parameters(declarations: &str) -> Vec<Value> {
    let payload = format!(
        r#"{{"contents":[{{"role":"user","parts":[{{"text":"hi"}}]}}],"tools":[{{"functionDeclarations":{declarations}}}]}}"#
    );
    let (_, seen) = run("execute", "gemini", "gemini-3-pro-preview", None, &payload).await;
    let body: Value = serde_json::from_str(&seen[0].1).unwrap();
    let declarations = body["request"]["tools"][0]["functionDeclarations"].as_array().unwrap();
    declarations.iter().map(|d| d["parameters"].clone()).collect()
}

/// A tool's own parameter names are not schema keywords.
#[tokio::test]
async fn tool_parameters_named_like_keywords_survive() {
    // One tool per keyword: a sibling property must not hide a rewrite of another.
    let named = |name: &str, schema: Value| serde_json::json!({"type": "object", "properties": {name: schema}, "required": [name]});
    let parameters = [
        named("enum", serde_json::json!({"type": "string"})),
        named("const", serde_json::json!({"type": "string"})),
        named("additionalProperties", Value::Bool(false)),
    ];
    let declarations: Vec<Value> = ["a", "b", "c"]
        .iter()
        .zip(&parameters)
        .map(|(name, parameters)| serde_json::json!({"name": name, "parameters": parameters}))
        .collect();
    assert_eq!(
        cleaned_parameters(&Value::from(declarations).to_string()).await,
        parameters
    );
}

/// An `OBJECT` type in capitals takes the same placeholder as `object`.
#[tokio::test]
async fn an_empty_object_in_capitals_takes_the_placeholder() {
    let cleaned = cleaned_parameters(r#"[{"name":"empty","parameters":{"type":"OBJECT"}}]"#).await;
    assert_eq!(cleaned[0]["required"], serde_json::json!(["reason"]));
}

/// `default` payload rules read the translated original request: a field the client sent
/// counts as present though the envelope or the count drops it, and a missing one is set.
#[tokio::test]
async fn default_payload_rules_read_the_translated_original() {
    let answer = serde_json::json!({
        "status": 200,
        "headers": [["Content-Type", "application/json"]],
        "body": r#"{"totalTokens":3,"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}]}}"#,
    });
    let cfg = Config::parse(
        r#"
requests:
  payload:
    default:
      - models: [{name: "gemini-*"}]
        params: {"generationConfig.maxOutputTokens": 5, "labels.source": "rule", "generationConfig.topK": 7}
"#,
    )
    .unwrap();
    let payload = r#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}],"generationConfig":{"maxOutputTokens":9},"labels":{"source":"client"}}"#;
    // A generation drops the client's `maxOutputTokens`, a count its `labels`.
    for op in ["execute", "count"] {
        let mock = Mock::start(&answer).await;
        let cred = credential(scenario("gemini_execute_basic"), mock.addr());
        let req = request(&serde_json::json!({
            "op": op, "source": "gemini", "model": "gemini-3-flash", "payload": payload,
        }));
        AntigravityExecutor::default()
            .execute_reported(&cred, req, &cfg)
            .await
            .unwrap();
        let wire = mock.request().unwrap();
        let body = wire.split_once("\r\n\r\n").unwrap().1.as_bytes().to_vec();
        assert_ne!(
            gj::get(&body, "request.generationConfig.maxOutputTokens").int(),
            5,
            "{wire}"
        );
        assert_ne!(gj::get(&body, "request.labels.source").str(), "rule", "{wire}");
        assert_eq!(gj::get(&body, "request.generationConfig.topK").int(), 7, "{wire}");
    }
}

/// The input, output and total noted once a stream of `client` brought `events`.
fn noted(client: Format, events: &[Value]) -> Option<[Option<u64>; 3]> {
    let usage = crate::exec::UsageSink::default();
    let mut note = crate::antigravity::stream::note_counts(usage.clone(), client);
    for event in events {
        note(&Ok(Bytes::from(format!("data: {event}"))));
    }
    let reported = usage.reported()?;
    Some([reported.input_tokens, reported.output_tokens, reported.total_tokens])
}

/// Each count of a stream keeps its last report under either name of the usage object, and the
/// upstream's own total goes before the sum.
#[test]
fn stream_counts_keep_the_last_report_of_each() {
    let events = [
        serde_json::json!({"response": {"cpaUsageMetadata": {"promptTokenCount": 3}}}),
        serde_json::json!({"response": {"cpaUsageMetadata": {"candidatesTokenCount": 1, "thoughtsTokenCount": 2}}}),
        serde_json::json!({"response": {"candidates": []}}),
        serde_json::json!({"response": {"usageMetadata": {"candidatesTokenCount": 4, "totalTokenCount": 10}}}),
    ];
    let after = |count: usize| noted(Format::OpenAI, &events[..count]);
    assert_eq!(after(0), None);
    assert_eq!(after(1), Some([Some(3), None, Some(3)]));
    assert_eq!(after(2), Some([Some(3), Some(3), Some(6)]));
    assert_eq!(after(3), after(2));
    assert_eq!(after(4), Some([Some(3), Some(6), Some(10)]));
}

/// What is no whole number from 0 up is a count the upstream did not send.
#[test]
fn a_stream_count_that_is_no_count_is_not_sent() {
    let text = |text: &str| Value::from(text);
    let absent = [
        Value::Null,
        true.into(),
        false.into(),
        (-1).into(),
        (-0.5).into(),
        text("many"),
        text("-1"),
    ];
    for absent in absent {
        let first = serde_json::json!({"response": {"usageMetadata":
            {"promptTokenCount": 3, "candidatesTokenCount": 1, "totalTokenCount": absent}}});
        let later = serde_json::json!({"response": {"usageMetadata":
            {"promptTokenCount": absent, "candidatesTokenCount": 2}}});
        let events = [first, later];
        assert_eq!(
            noted(Format::OpenAI, &events[..1]),
            Some([Some(3), Some(1), Some(4)]),
            "{absent}"
        );
        assert_eq!(
            noted(Format::OpenAI, &events),
            Some([Some(3), Some(2), Some(5)]),
            "{absent}"
        );
    }
}

/// What tools put into the prompt is input, so that input and output make up the total.
#[test]
fn a_stream_counts_tool_use_as_input() {
    let usage = serde_json::json!({"promptTokenCount": 100, "toolUsePromptTokenCount": 20,
        "candidatesTokenCount": 10, "thoughtsTokenCount": 5, "totalTokenCount": 135});
    let event = serde_json::json!({"response": {"usageMetadata": usage}});
    assert_eq!(noted(Format::Gemini, &[event]), Some([Some(120), Some(15), Some(135)]));
}

/// Usage beside no `response` counts for the clients whose translator reads such an event, and
/// never where the event has a `response` as well.
#[test]
fn stream_counts_without_a_response_follow_the_translator() {
    let usage = serde_json::json!({"promptTokenCount": 3, "candidatesTokenCount": 1});
    for name in ["usageMetadata", "cpaUsageMetadata"] {
        let bare = [serde_json::json!({name: usage})];
        let beside = [serde_json::json!({"response": {"candidates": []}, name: usage})];
        for client in [Format::OpenAIResponse, Format::Gemini] {
            assert_eq!(
                noted(client, &bare),
                Some([Some(3), Some(1), Some(4)]),
                "{client:?} {name}"
            );
            assert_eq!(noted(client, &beside), None, "{client:?} {name}");
        }
        for client in [Format::OpenAI, Format::Claude] {
            assert_eq!(noted(client, &bare), None, "{client:?} {name}");
        }
    }
}

/// The header of a rate-limited generation reaches the retry hint and starts the short
/// cooldown, buffered and streamed.
#[tokio::test]
async fn a_rate_limit_keeps_its_retry_after_header() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    let app = axum::Router::new().fallback(move || {
        count.fetch_add(1, SeqCst);
        async {
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                [("retry-after", "77")],
                r#"{"error":{"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"RATE_LIMIT_EXCEEDED"}]}}"#,
            )
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    for (sent, op) in ["execute", "stream"].into_iter().enumerate() {
        let mut s = scenario("gemini_execute_basic").clone();
        s["auth_id"] = Value::String(format!("ag-retry-after-{op}"));
        s["attributes"] = serde_json::json!({ "base_url": base });
        s["op"] = op.into();
        let executor = AntigravityExecutor::default();
        // The second request is stopped by the cooldown the first one started.
        for attempt in ["upstream", "cooldown"] {
            let result = executor
                .execute_reported(&credential(&s, ""), request(&s), &Config::default())
                .await;
            let error = result.err().unwrap_or_else(|| panic!("{op} {attempt}: no error"));
            let hint = error.retry_after.unwrap_or_else(|| panic!("{op} {attempt}: no hint"));
            assert!((76..=77).contains(&hint.as_secs()), "{op} {attempt}: {hint:?}");
            assert_eq!(served.load(SeqCst), sent + 1, "{op} {attempt}");
        }
    }
}
