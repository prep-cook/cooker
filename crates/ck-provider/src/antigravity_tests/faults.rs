//! Requests that failed or changed without need, each against a loopback upstream.

use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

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

/// Answers `bad` once and `good` from then on, and counts the requests.
async fn answers_in_turn(bad: String, good: String, served: Arc<AtomicUsize>) -> String {
    let app = axum::Router::new().fallback(move || {
        let reply = if served.fetch_add(1, SeqCst) == 0 {
            bad.clone()
        } else {
            good.clone()
        };
        async move { reply }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// The compaction response a client reads, whole or from the last event of its stream.
async fn compaction_body(reply: ExecResponse, stream: bool) -> Vec<u8> {
    match reply.body {
        ResponseBody::Buffered(body) if !stream => body.to_vec(),
        ResponseBody::Stream(mut body) if stream => {
            let mut done = Bytes::new();
            while let Some(chunk) = body.next().await {
                done = chunk.unwrap();
            }
            assert!(done.starts_with(b"event: response.completed\n"));
            gj::get(&done[b"event: response.completed\ndata: ".len()..], "response")
                .raw()
                .to_vec()
        }
        _ => panic!("unexpected compaction framing"),
    }
}

async fn rejected_compaction(response: Value) {
    let mut response = response;
    let counts = serde_json::json!({"promptTokenCount":8,"candidatesTokenCount":2,"totalTokenCount":10});
    response["usageMetadata"] = counts.clone();
    let finished = serde_json::json!({"response": {"candidates": [{
        "content":{"role":"model","parts":[{"text":"  Keep this summary.  "}]},"finishReason":"STOP"
    }], "usageMetadata":counts}});
    let response = serde_json::json!({"response":response});
    for model in ["gemini-3-flash", "gemini-3-pro-preview"] {
        for stream in [false, true] {
            let served = Arc::new(AtomicUsize::new(0));
            let merged = ag::merges_stream(model);
            let wire = |body: &Value| {
                if merged {
                    format!("data: {body}\n\n")
                } else {
                    body.to_string()
                }
            };
            let base = answers_in_turn(wire(&response), wire(&finished), served.clone()).await;
            let mut s = scenario("compaction_trigger_stream").clone();
            s["model"] = model.into();
            s["attributes"] = serde_json::json!({"base_url":base});
            let credential = credential(&s, "");
            let mut req = request(&s);
            req.stream = stream;
            let usage = req.usage.clone();
            let executor = AntigravityExecutor::default();
            let cfg = Config::default();
            let error = executor
                .execute_reported(&credential, req, &cfg)
                .await
                .err()
                .unwrap_or_else(|| panic!("{model}, stream={stream}: accepted {response}"));
            assert_eq!(error.status, 502);
            assert_eq!(error.body, "Invalid boundary input");
            assert_eq!(error.scope, crate::exec::FailureScope::Request);
            assert!(crate::classify::is_request_invalid(&error));
            assert_eq!(
                crate::classify::compact_class(&error),
                crate::classify::CompactClass::ClientFault
            );
            assert_eq!(served.load(SeqCst), 1);
            let usage = usage.reported().unwrap();
            assert_eq!(
                (usage.input_tokens, usage.output_tokens, usage.total_tokens),
                (Some(8), Some(2), Some(10))
            );

            let mut req = request(&s);
            req.stream = stream;
            let reply = executor.execute_reported(&credential, req, &cfg).await.unwrap();
            assert_eq!(served.load(SeqCst), 2);
            let body = compaction_body(reply, stream).await;
            assert_eq!(compaction::summary_usage(&body), (8, 2, 10));
            assert_eq!(gj::get(&body, "output.0.status").str(), "completed");
            let capsule = gj::get(&body, "output.0.encrypted_content");
            assert_eq!(compaction::unseal(&capsule.str()).unwrap(), "  Keep this summary.  ");
        }
    }
}

#[tokio::test]
async fn compaction_rejects_cut_summary() {
    rejected_compaction(serde_json::json!({"candidates":[{
        "finishReason":"MAX_TOKENS","content":{"parts":[{"text":"cut off"}]}
    }]}))
    .await;
}

#[tokio::test]
async fn compaction_rejects_unfinished_summary() {
    rejected_compaction(serde_json::json!({"candidates":[{"content":{"parts":[{"text":"unfinished"}]}}]})).await;
}

#[tokio::test]
async fn compaction_rejects_blank_summary() {
    rejected_compaction(serde_json::json!({"candidates":[{
        "finishReason":"STOP","content":{"parts":[{"text":" \t\n"}]}
    }]}))
    .await;
}

#[tokio::test]
async fn compaction_rejects_summary_without_text() {
    rejected_compaction(serde_json::json!({"candidates":[{"finishReason":"STOP"}]})).await;
}

#[tokio::test]
async fn compaction_rejects_blocked_summary() {
    rejected_compaction(serde_json::json!({"promptFeedback":{"blockReason":"SAFETY"}})).await;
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
/// counts as present even when the count drops it, and a missing one is set.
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
    // The count drops the client's labels without letting the default put them back.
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
        assert_eq!(
            gj::get(&body, "request.generationConfig.maxOutputTokens").int(),
            9,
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
        serde_json::json!({"response": {"usageMetadata": {"cachedContentTokenCount": 2, "candidatesTokenCount": 4}}}),
    ];
    let after = |count: usize| noted(Format::OpenAI, &events[..count]);
    assert_eq!(after(0), None);
    assert_eq!(after(1), Some([Some(3), None, Some(3)]));
    assert_eq!(after(2), Some([Some(3), Some(3), Some(6)]));
    assert_eq!(after(3), after(2));
    assert_eq!(after(4), Some([Some(3), Some(6), Some(10)]));
    assert_eq!(after(5), after(4));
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

async fn mock_buffered_messages(body: &str) -> (Result<ExecResponse, ExecError>, crate::exec::UsageSink) {
    let mock = Mock::start(&serde_json::json!({"status": 200, "body": body})).await;
    let mut s = scenario("gemini_execute_basic").clone();
    s["attributes"] = serde_json::json!({"base_url": format!("http://{}", mock.addr())});
    s["source"] = "claude".into();
    s["model"] = "claude-sonnet-4-6".into();
    s["payload"] = r#"{"max_tokens":8,"messages":[{"role":"user","content":"hello"}]}"#.into();
    let req = request(&s);
    let usage = req.usage.clone();
    let result = AntigravityExecutor::default()
        .execute_reported(&credential(&s, ""), req, &Config::default())
        .await;
    (result, usage)
}

#[tokio::test]
async fn antigravity_answer_buffered_requires_a_finish_reason() {
    for finished in [false, true] {
        let mut body = "data: {\"response\":{\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"First,\"}]}}]}}\n\n".to_owned();
        if finished {
            body.push_str("data: {\"response\":{\"candidates\":[{\"finishReason\":\"STOP\"}]}}\n\n");
        }
        let (result, _) = mock_buffered_messages(&body).await;
        if finished {
            let ResponseBody::Buffered(answer) = result.unwrap().body else {
                panic!("expected a buffered answer")
            };
            assert_eq!(gj::get(&answer, "content.0.text").bytes().as_ref(), b"First,");
        } else {
            let error = result.err().expect("accepted an unfinished answer");
            assert_eq!(error.status, 502);
            assert_eq!(error.scope, crate::exec::FailureScope::Credential);
        }
    }
}

/// The stream's error reaches a buffered client as it reaches a streaming one, also after a finish.
#[tokio::test]
async fn antigravity_answer_buffered_reports_an_error_event() {
    let finish =
        r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"x"}]},"finishReason":"STOP"}]}}"#;
    for (before, code) in [("", 429), ("", 400), (finish, 503)] {
        let error = format!(r#"{{"error":{{"code":{code},"message":"upstream said no"}}}}"#);
        let (result, _) = mock_buffered_messages(&format!("data: {before}\n\ndata: {error}\n\n")).await;
        let answer = result.err().expect("an error event passed as an answer");
        assert_eq!(answer.status, code);
        assert_eq!(answer.body.as_ref(), error.as_bytes());
    }
}

/// An event may take several lines, and usage may follow the finish in an event of its own.
#[tokio::test]
async fn antigravity_answer_buffered_reads_split_events_and_late_usage() {
    let text = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"First,"}]}}]}}"#;
    let counts = r#""usageMetadata":{"promptTokenCount":8,"candidatesTokenCount":2,"totalTokenCount":10}"#;
    let candidates = r#""candidates":[{"finishReason":"STOP"}]"#;
    let split = format!("data: {{\"response\":\ndata: {{{candidates},{counts}}}}}\n\n");
    let late = format!(
        "data: {{\"traceId\":\"late-usage\",\"response\":{{{candidates}}}}}\n\n\
         data: {{\"traceId\":\"late-usage\",\"response\":{{{counts}}}}}\n\n"
    );
    for end in [split, late] {
        let (result, _) = mock_buffered_messages(&format!("data: {text}\n\n{end}")).await;
        let ResponseBody::Buffered(answer) = result.unwrap().body else {
            panic!("expected a buffered answer")
        };
        assert_eq!(gj::get(&answer, "content.0.text").bytes().as_ref(), b"First,", "{end}");
        assert_eq!(gj::get(&answer, "usage.input_tokens").int(), 8, "{end}");
        assert_eq!(gj::get(&answer, "usage.output_tokens").int(), 2, "{end}");
    }
}

/// Text before a block leaves no unfinished candidate that would hide the block.
#[test]
fn antigravity_answer_merges_a_late_block_without_a_candidate() {
    let text = r#"{"response":{"candidates":[{"content":{"role":"model","parts":[{"text":"First,"}]}}]}}"#;
    let block = r#"{"response":{"promptFeedback":{"blockReason":"SAFETY"}}}"#;
    let merged = crate::antigravity_request::merge_stream(format!("{text}\n{block}\n").as_bytes());
    assert!(!gj::get(&merged, "response.candidates").exists());
    assert_eq!(
        gj::get(&merged, "response.promptFeedback.blockReason").bytes().as_ref(),
        b"SAFETY"
    );
}

#[tokio::test]
async fn antigravity_answer_buffered_accepts_prompt_block() {
    for reason in ["BLOCK_REASON_UNSPECIFIED", "SAFETY"] {
        let body = format!(
            "data: {{\"response\":{{\"promptFeedback\":{{\"blockReason\":\"{reason}\"}}}}}}\n\n\
             data: {{\"response\":{{\"usageMetadata\":{{\"promptTokenCount\":8,\"totalTokenCount\":8}}}}}}\n\n"
        );
        let (result, _) = mock_buffered_messages(&body).await;
        if reason == "BLOCK_REASON_UNSPECIFIED" {
            assert_eq!(result.err().expect("accepted an unfinished answer").status, 502);
        } else {
            let ResponseBody::Buffered(answer) = result.unwrap().body else {
                panic!("expected a buffered answer")
            };
            assert_eq!(gj::get(&answer, "stop_reason").bytes().as_ref(), b"refusal");
            assert!(gj::get(&answer, "content").array().is_empty());
            assert_eq!(gj::get(&answer, "usage.input_tokens").int(), 8);
        }
    }
}

#[tokio::test]
async fn antigravity_answer_incomplete_buffered_notes_reported_usage() {
    let body = concat!(
        "data: {\"response\":{\"usageMetadata\":{\"promptTokenCount\":8,\"toolUsePromptTokenCount\":2}}}\n\n",
        "data: {\"response\":{\"usageMetadata\":{\"candidatesTokenCount\":1,\"totalTokenCount\":11}}}\n\n",
    );
    let (result, usage) = mock_buffered_messages(body).await;
    assert_eq!(result.err().expect("accepted an unfinished answer").status, 502);
    let reported = usage.reported().expect("upstream usage was not noted");
    assert_eq!(reported.input_tokens, Some(10));
    assert_eq!(reported.output_tokens, Some(1));
    assert_eq!(reported.total_tokens, Some(11));
}
