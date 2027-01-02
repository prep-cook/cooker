use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::chat_rejection::{assert_seven_tokens_are_saved, configured_quota_runtime};
use super::stream_upstream::{Reply, StreamUpstream};
use super::{OWNER_RESULTS, Runtime, Selected};

const RESPONSES: &str = "/v1/responses";
const MODEL: &str = "gemini-2.5-pro";
const SUMMARY: &str = "A concise summary of the history.";

fn answer() -> Value {
    json!({"candidates":[{"content":{"role":"model","parts":[{"text":SUMMARY}]},"finishReason":"STOP"}],
        "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":2,"totalTokenCount":7}})
}

fn trigger(stream: bool) -> Value {
    json!({"model":MODEL,"stream":stream,"input":[{"role":"user","content":"history"},
        {"type":"compaction_trigger"}]})
}

fn gemini(upstream: &StreamUpstream) -> String {
    format!(
        "api-keys:\n  gemini:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}]}}\n",
        upstream.url()
    )
}

async fn post(rt: &Arc<Runtime>, path: &str, body: Value) -> (StatusCode, String) {
    let request = Request::post(path)
        .header("authorization", "Bearer demo-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::router(rt.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn trigger_returns_a_compaction_and_charges_once() {
    let mut answer = answer();
    answer["usageMetadata"] = json!({"promptTokenCount":5,"candidatesTokenCount":1,"thoughtsTokenCount":1,
        "cachedContentTokenCount":2,"totalTokenCount":7});
    let upstream = StreamUpstream::start([Reply::json(answer.to_string())]).await;
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        "observability: {{usage: {{usage-statistics-enabled: true}}}}\n{}",
        gemini(&upstream)
    );
    let (counts, writer, rt) = configured_quota_runtime(&dir, &config, "gemini").await;
    rt.usage_queue().configure(true, &rt.config());
    OWNER_RESULTS.with_borrow_mut(|probe| *probe = Some(Vec::new()));
    let (status, body) = post(&rt, RESPONSES, trigger(false)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result["object"], "response.compaction");
    assert_eq!(result["output"].as_array().unwrap().len(), 1);
    assert_eq!(result["output"][0]["type"], "compaction");
    assert_eq!(result["usage"]["input_tokens"], 5);
    assert_eq!(result["usage"]["output_tokens"], 2);
    assert_eq!(result["usage"]["total_tokens"], 7);
    assert_eq!(result["usage"]["input_tokens_details"]["cached_tokens"], 2);
    assert_eq!(result["usage"]["output_tokens_details"]["reasoning_tokens"], 1);
    let sent = upstream.captured();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        assert_summary_request(&sent[0])["contents"].as_array().unwrap().len(),
        2
    );
    rt.tasks.close();
    rt.tasks.wait().await;
    let results = OWNER_RESULTS.with_borrow_mut(|probe| probe.take().unwrap());
    assert!(matches!(&results[..], [(true, Selected::Success)]), "{results:?}");
    let records = rt.usage_queue().pop_oldest(2);
    assert_eq!(records.len(), 1);
    let record: Value = serde_json::from_slice(&records[0]).unwrap();
    assert_eq!(record["tokens"]["total_tokens"], 7);
    assert_eq!(record["failed"], false);
    assert_seven_tokens_are_saved(&counts, writer).await;
}

fn sign_in_antigravity(rt: &Runtime, upstream: &StreamUpstream) {
    let config = rt.config();
    let path = config.auth_dir.join("compaction.json");
    let login = json!({"type":"antigravity","access_token":"fake-access","project_id":"p",
        "expired":"2099-01-01T00:00:00Z","base_url":upstream.url(),"prefix":"summary"});
    let credential = ck_provider::credentials::from_file(&config.auth_dir, &path, login.to_string().as_bytes())
        .unwrap()
        .unwrap();
    assert!(rt.store().add_runtime(credential));
}

fn output_limit_cases(model: &str) -> [(&'static str, Value, Option<u64>, &'static str, &'static str); 6] {
    let messages = json!([{"role":"user","content":"hello"}]);
    let gemini = json!([{"role":"user","parts":[{"text":"hello"}]}]);
    [
        (
            "/v1/chat/completions",
            json!({"model":model,"messages":messages,"max_tokens":60}),
            Some(60),
            "/choices/0/finish_reason",
            "length",
        ),
        (
            "/v1/chat/completions",
            json!({"model":model,"messages":messages,"max_completion_tokens":100000}),
            Some(65536),
            "/choices/0/finish_reason",
            "length",
        ),
        (
            "/v1/messages",
            json!({"model":model,"messages":messages,"max_tokens":60}),
            Some(60),
            "/stop_reason",
            "max_tokens",
        ),
        (
            RESPONSES,
            json!({"model":model,"input":"hello","max_output_tokens":60}),
            Some(60),
            "/incomplete_details/reason",
            "max_output_tokens",
        ),
        (
            "/v1beta/models/summary/gemini-3-flash:generateContent",
            json!({"contents":gemini,"generationConfig":{"maxOutputTokens":60}}),
            Some(60),
            "/candidates/0/finishReason",
            "MAX_TOKENS",
        ),
        (
            "/v1/chat/completions",
            json!({"model":model,"messages":messages}),
            None,
            "/choices/0/finish_reason",
            "stop",
        ),
    ]
}

#[tokio::test]
async fn antigravity_output_limits_reach_gemini_and_report_truncation() {
    let cases = output_limit_cases("summary/gemini-3-flash");
    let upstream = StreamUpstream::start(
        cases
            .iter()
            .map(|(_, _, limit, _, _)| {
                let mut answer = answer();
                if limit.is_some() {
                    answer["candidates"][0]["finishReason"] = json!("MAX_TOKENS");
                }
                Reply::json(json!({"response":answer}).to_string())
            })
            .collect::<Vec<_>>(),
    )
    .await;
    let rt = crate::testing::runtime("access: {api-keys: [demo-key]}").await;
    sign_in_antigravity(&rt, &upstream);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = crate::router(rt);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = wreq::Client::new();
    for (i, (path, request, limit, reason_path, reason)) in cases.into_iter().enumerate() {
        let response = client
            .post(format!("{base}{path}"))
            .header("authorization", "Bearer demo-key")
            .header("content-type", "application/json")
            .body(request.to_string())
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        let sent = upstream.captured();
        assert_eq!(sent.len(), i + 1, "{path}");
        let sent: Value = serde_json::from_slice(&sent[i].body).unwrap();
        assert_eq!(
            sent.pointer("/request/generationConfig/maxOutputTokens")
                .map(|v| v.as_u64().unwrap()),
            limit,
            "{path}: {sent}"
        );
        let body: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            body.pointer(reason_path).and_then(Value::as_str),
            Some(reason),
            "{path}: {body}"
        );
        if path == RESPONSES {
            assert_eq!(body["status"], "incomplete");
        }
    }
    server.abort();
}

#[tokio::test]
async fn antigravity_capsule_replays_on_gemini_and_counts_on_antigravity() {
    let upstream = StreamUpstream::start([
        Reply::json(json!({"response":answer()}).to_string()),
        Reply::json(answer().to_string()),
        Reply::json(r#"{"totalTokens":9}"#),
    ])
    .await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", gemini(&upstream))).await;
    sign_in_antigravity(&rt, &upstream);
    let mut request = trigger(false);
    // Use a model whose summary is a buffered generation on this route.
    request["model"] = json!("summary/gemini-3-flash");
    request["max_output_tokens"] = json!(60);
    let (status, body) = post(&rt, RESPONSES, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let result: Value = serde_json::from_str(&body).unwrap();
    let item = &result["output"][0];
    assert_eq!(item["type"], "compaction");
    let (status, body) = post(
        &rt,
        RESPONSES,
        json!({"model":MODEL,"input":[item,
        {"role":"user","content":"continue"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = post(
        &rt,
        "/v1/responses/input_tokens",
        json!({"model":"summary/gemini-3-flash","input":[item,{"role":"user","content":"continue"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        json!({"object":"response.input_tokens","input_tokens":9})
    );
    let sent = upstream.captured();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].path, "/v1internal:generateContent");
    let summary: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(summary.pointer("/request/generationConfig/maxOutputTokens").is_none());
    let generation: Value = serde_json::from_slice(&sent[1].body).unwrap();
    assert_eq!(
        generation["systemInstruction"]["parts"][0]["text"],
        format!("Context summary from previous turns:\n{SUMMARY}")
    );
    assert_eq!(sent[2].path, "/v1internal:countTokens");
    let count: Value = serde_json::from_slice(&sent[2].body).unwrap();
    assert_eq!(
        count["request"]["systemInstruction"]["parts"][0]["text"],
        format!("Context summary from previous turns:\n{SUMMARY}")
    );
}

fn assert_summary_request(sent: &super::stream_upstream::Captured) -> Value {
    assert_eq!(sent.path, format!("/v1beta/models/{MODEL}:generateContent"));
    let body: Value = serde_json::from_slice(&sent.body).unwrap();
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents[0]["parts"][0]["text"], "history");
    let prompt = &contents.last().unwrap()["parts"][0]["text"];
    assert!(
        prompt
            .as_str()
            .unwrap()
            .starts_with("Please provide a concise and comprehensive summary")
    );
    for key in ["stream", "previous_response_id", "truncation", "metadata"] {
        assert!(body.get(key).is_none(), "{key}: {body}");
    }
    assert!(body["generationConfig"].get("responseSchema").is_none());
    assert!(body["generationConfig"].get("responseMimeType").is_none());
    body
}

fn events(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect()
}

#[tokio::test]
async fn streamed_trigger_replays_in_generation_stream_and_count() {
    let answer = answer().to_string();
    let upstream = StreamUpstream::start([
        Reply::json(answer.clone()),
        Reply::json(answer.clone()),
        Reply::sse(format!("data: {answer}\n\n")),
        Reply::json(r#"{"totalTokens":9}"#),
    ])
    .await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", gemini(&upstream))).await;
    let (status, body) = post(&rt, RESPONSES, trigger(true)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = events(&body);
    assert_eq!(
        events.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(),
        [
            "response.created",
            "response.in_progress",
            "response.output_item.added",
            "response.output_item.done",
            "response.completed",
        ]
    );
    let completed = &events[4]["response"];
    let item = &completed["output"][0];
    assert_eq!(item["type"], "compaction");
    assert_eq!(*item, events[3]["item"]);
    assert_eq!(completed["usage"]["input_tokens"], 5);
    assert_eq!(completed["usage"]["output_tokens"], 2);
    assert_eq!(completed["usage"]["total_tokens"], 7);
    for (path, stream) in [
        (RESPONSES, false),
        (RESPONSES, true),
        ("/v1/responses/input_tokens", false),
    ] {
        let request = json!({"model":MODEL,"stream":stream,"input":[item,{"role":"user","content":"continue"}]});
        let (status, body) = post(&rt, path, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        if path.ends_with("input_tokens") {
            assert_eq!(
                serde_json::from_str::<Value>(&body).unwrap(),
                json!({"object":"response.input_tokens","input_tokens":9})
            );
        }
    }
    let sent = upstream.captured();
    assert_eq!(sent.len(), 4);
    assert_eq!(
        assert_summary_request(&sent[0])["contents"].as_array().unwrap().len(),
        2
    );
    for (captured, method) in sent[1..]
        .iter()
        .zip(["generateContent", "streamGenerateContent?alt=sse", "countTokens"])
    {
        assert_eq!(captured.path, format!("/v1beta/models/{MODEL}:{method}"));
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        let body = body.get("generateContentRequest").unwrap_or(&body);
        assert_eq!(
            body["systemInstruction"]["parts"][0]["text"],
            format!("Context summary from previous turns:\n{SUMMARY}")
        );
        assert_eq!(body["contents"][0]["parts"][0]["text"], "continue");
    }
}

#[tokio::test]
async fn summary_keeps_inert_history_declarations_and_applies_payload_rules() {
    let upstream = StreamUpstream::start([Reply::json(answer().to_string()), Reply::json(answer().to_string())]).await;
    let rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\n{}\
         requests:\n  payload:\n    override:\n      - models: [{{name: {MODEL}, protocol: gemini}}]\n        params:\n          labels.team: fixture\n",
        gemini(&upstream)
    )).await;
    let mut request = trigger(false);
    request["tools"] =
        json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}, {"type":"web_search"}]);
    request["tool_choice"] = json!("required");
    request["input"].as_array_mut().unwrap().insert(
        1,
        json!({"type":"additional_tools",
        "role":"developer","tools":[{"type":"function","name":"added","parameters":{"type":"object"}}]}),
    );
    request["text"] = json!({"format":{"type":"json_object"}});
    request["truncation"] = json!("auto");
    request["metadata"] = json!({"source":"fixture"});
    request["parallel_tool_calls"] = json!(false);
    let (status, body) = post(&rt, RESPONSES, request.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    request["input"].as_array_mut().unwrap().splice(
        2..2,
        [
            json!({"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}"}),
            json!({"type":"function_call_output","call_id":"call_1","output":"found"}),
        ],
    );
    let (status, body) = post(&rt, RESPONSES, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let sent = upstream.captured();
    let without = assert_summary_request(&sent[0]);
    assert_eq!(without["labels"]["team"], "fixture");
    assert!(without.get("tools").is_none());
    assert!(without.get("toolConfig").is_none());
    let with = assert_summary_request(&sent[1]);
    assert_eq!(with["contents"][1]["parts"][0]["functionCall"]["name"], "lookup");
    assert_eq!(with["contents"][2]["parts"][0]["functionResponse"]["name"], "lookup");
    assert_eq!(
        with["tools"],
        json!([{"functionDeclarations":[{"name":"lookup","parametersJsonSchema":{"type":"object"}},
            {"name":"added","parametersJsonSchema":{"type":"object"}}]}])
    );
    assert_eq!(with["toolConfig"], json!({"functionCallingConfig":{"mode":"NONE"}}));
}

#[tokio::test]
async fn incomplete_summaries_never_return_a_capsule() {
    let mut no_text = answer();
    no_text["candidates"][0]["content"]["parts"] = json!([{"text":"private thought","thought":true}]);
    let mut tool = answer();
    tool["candidates"][0]["content"]["parts"]
        .as_array_mut()
        .unwrap()
        .push(json!({"functionCall":{"name":"lookup","args":{}}}));
    let mut stopped = answer();
    stopped["candidates"][0]["finishReason"] = json!("MAX_TOKENS");
    let mut no_finish = answer();
    no_finish["candidates"][0]
        .as_object_mut()
        .unwrap()
        .remove("finishReason");
    let mut blocked = answer();
    blocked["promptFeedback"] = json!({"blockReason":"SAFETY"});
    let upstream =
        StreamUpstream::start([no_text, tool, stopped, no_finish, blocked].map(|v| Reply::json(v.to_string()))).await;
    let rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\nrouting: {{cooldown: {{disable-cooling: true}}}}\n{}",
        gemini(&upstream)
    ))
    .await;
    for i in 0..5 {
        let (status, body) = post(&rt, RESPONSES, trigger(i % 2 == 1)).await;
        assert!(
            status.is_server_error() || body.contains("response.failed"),
            "{i}: {status}: {body}"
        );
        assert!(!body.contains("encrypted_content"), "{i}: {body}");
    }
    assert_eq!(upstream.requests(), 5);
}

#[tokio::test]
async fn unsupported_compaction_requests_are_not_sent() {
    let upstream = StreamUpstream::start([]).await;
    let rt = crate::testing::runtime(&format!("access: {{api-keys: [demo-key]}}\n{}", gemini(&upstream))).await;
    for item in [
        json!({"type":"compaction","encrypted_content":"cpa-ag-compact-v1:AA"}),
        json!({"type":"compaction","encrypted_content":"gAAAA-fixture"}),
        json!({"type":"compaction","encrypted_content":"ck.anthropic-compaction.v1.eyJ0eXBlIjoiY29tcGFjdGlvbiIsImNvbnRlbnQiOiJmaXh0dXJlIn0"}),
        json!({"type":"compaction","encrypted_content":null}),
    ] {
        for (path, stream) in [
            (RESPONSES, false),
            (RESPONSES, true),
            ("/v1/responses/input_tokens", false),
        ] {
            let request = json!({"model":MODEL,"stream":stream,"input":[item,{"role":"user","content":"next"}]});
            let (status, body) = post(&rt, path, request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
    }
    for request in [json!({"model":MODEL,"input":"history"}), trigger(false)] {
        let (status, body) = post(&rt, "/v1/responses/compact", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    assert_eq!(upstream.requests(), 0);
}

#[tokio::test]
async fn payload_rules_cannot_bring_back_summary_tools() {
    let upstream = StreamUpstream::start([]).await;
    for params in [
        "tools: [{functionDeclarations: [{name: injected}]}]",
        "tools: [{googleSearch: {}}]",
        "toolConfig.functionCallingConfig.mode: ANY",
        "tool_config.function_calling_config.mode: ANY",
    ] {
        let rt = crate::testing::runtime(&format!(
            "access: {{api-keys: [demo-key]}}\n{}\
             requests:\n  payload:\n    override:\n      - models: [{{name: {MODEL}, protocol: gemini}}]\n        params: {{{params}}}\n",
            gemini(&upstream)
        )).await;
        let mut history = trigger(false);
        history["tools"] = json!([{"type":"function","name":"lookup","parameters":{"type":"object"}}]);
        history["input"].as_array_mut().unwrap().insert(
            1,
            json!({"type":"function_call","name":"lookup","call_id":"call_1","arguments":"{}"}),
        );
        for request in [trigger(false), history] {
            let (status, body) = post(&rt, RESPONSES, request).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{params}: {body}");
        }
    }
    assert_eq!(upstream.requests(), 0);
}

async fn other_gemini_route(upstream: &StreamUpstream, family: &str) -> Arc<Runtime> {
    crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  {family}:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}], models: [{{name: {MODEL}, alias: compaction-test}}]}}\n",
        upstream.url()
    )).await
}

fn other_route_requests() -> [Value; 2] {
    let mut compact = trigger(false);
    compact["model"] = json!("compaction-test");
    let replay = json!({"model":"compaction-test","input":[
        {"type":"compaction","encrypted_content":"gAAAA-fixture"}, {"role":"user","content":"next"}]});
    [compact, replay]
}

#[tokio::test]
async fn vertex_still_refuses_compaction() {
    let upstream = StreamUpstream::start([]).await;
    let rt = other_gemini_route(&upstream, "vertex").await;
    for request in other_route_requests() {
        for path in [RESPONSES, "/v1/responses/input_tokens"] {
            let (status, body) = post(&rt, path, request.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
        }
    }
    assert_eq!(upstream.requests(), 0);
}

#[tokio::test]
async fn interactions_still_sends_only_user_text_for_compaction_generation() {
    let reply = Reply::json(r#"{"id":"int_1","status":"completed","outputs":[{"type":"text","text":"ok"}]}"#);
    let upstream = StreamUpstream::start([reply.clone(), reply]).await;
    let rt = other_gemini_route(&upstream, "interactions").await;
    for request in other_route_requests() {
        let (status, body) = post(&rt, RESPONSES, request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.contains("encrypted_content"), "{body}");
        let (status, body) = post(&rt, "/v1/responses/input_tokens", request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }
    let sent = upstream.captured();
    assert_eq!(sent.len(), 2);
    for (request, text) in sent.iter().zip(["history", "next"]) {
        assert_eq!(request.path, "/v1beta/interactions");
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(body["model"], MODEL);
        assert_eq!(
            body["input"],
            json!([{"type":"user_input","content":[{"type":"text","text":text}]}])
        );
        assert!(body.get("system_instruction").is_none(), "{body}");
    }
}

#[path = "gemini_compaction/relays.rs"]
mod relays;
