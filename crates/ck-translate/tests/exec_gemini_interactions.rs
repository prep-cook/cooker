//! The `gemini-interactions` executor on the contract arm, against the recorded Go executor
//! scenarios its old arm passed (`ck-provider/tests/fixtures/gemini_go.json`, provider
//! `gemini-interactions`): a Chat, Anthropic or Gemini client's request through the
//! Interactions request egress to `{base}/v1beta/interactions`, the upstream answer through
//! the Interactions response ingress and the client's egress. The upstream request is compared
//! by its JSON value and its headers; the client output by meaning (design §3 2026-11-20).
//! A count goes to Gemini's `countTokens`, as at 546ca49d.

mod support;

use ck_provider::codec::event::Direction;
use ck_provider::codec::{BodyMode, Operation, ResponseEgress};
use ck_provider::executors::{Executors, GoogleExecutors};
use ck_provider::gemini::GeminiExecutor;
use ck_provider::gemini_interactions_exec::GeminiInteractions;
use ck_provider::types::{Client, Execute, Request};
use ck_stream::{Read, Reader, ScratchLease, Terminal, Writer};
use serde_json::{Value, json};
use support::upstream::{Reply, StreamUpstream};
use support::{Exchange, Streams, credential, fence, identity};

#[path = "exec_gemini_interactions/responses_tools.rs"]
mod responses_tools;

const LIMIT: u64 = 1 << 20;
const FIXTURE: &str = include_str!("../../ck-provider/tests/fixtures/gemini_go.json");

/// The served client protocols: Interactions clients stay refused (`/v1beta/interactions`
/// answers 501, as at 546ca49d); Responses clients are covered with their codec mode.
const CLIENTS: &[(&str, &str)] = &[
    ("openai", "chat"),
    ("claude", "anthropic"),
    ("gemini", "gemini"),
    ("openai-response", "responses"),
];

fn scenarios() -> Vec<Value> {
    let all: Value = serde_json::from_str(FIXTURE).unwrap();
    all["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["provider"] == "gemini-interactions" && CLIENTS.iter().any(|(go, _)| s["source"] == *go))
        .cloned()
        .collect()
}

fn lease_bytes(lease: &ScratchLease) -> Vec<u8> {
    let mut out = Vec::with_capacity(lease.len());
    while out.len() < lease.len() {
        out.extend_from_slice(lease.chunk(out.len()).unwrap());
    }
    out
}

/// The scenario's upstream reply.
fn reply(upstream: &Value) -> Reply {
    let status = upstream["status"].as_u64().unwrap_or(200) as u16;
    let body = upstream["body"].as_str().unwrap_or("").to_owned();
    let content_type = upstream["headers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|h| h[0] == "Content-Type")
        .and_then(|h| h[1].as_str())
        .unwrap_or("application/json")
        .to_owned();
    Reply::status(status, &content_type, body)
}

/// The JSON values a client output carries: a whole body, or the `data:` payloads of SSE.
fn values(raw: &str) -> Vec<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(raw.trim()) {
        return vec![v];
    }
    raw.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str(d.trim()).ok())
        .collect()
}

/// Client output by meaning: concatenated text, finish and usage, the response id and model.
fn meaning(values: &[Value]) -> Value {
    if let Some(response) = values.iter().rev().find_map(|value| {
        let response = value.get("response").unwrap_or(value);
        (response["object"] == "response" && response["status"] == "completed").then_some(response)
    }) {
        let mut text = String::new();
        for item in response["output"].as_array().into_iter().flatten() {
            for part in item["content"].as_array().into_iter().flatten() {
                text.push_str(part["text"].as_str().unwrap_or(""));
            }
        }
        if text.is_empty() {
            // The legacy streaming egress delivered the text as deltas but emitted an
            // empty output list in its completed event.
            for value in values.iter().filter(|v| v["type"] == "response.output_text.delta") {
                text.push_str(value["delta"].as_str().unwrap_or(""));
            }
        }
        return json!({"text":text,"finish":response["status"],"usage":response["usage"],"id":response["id"],"model":response["model"]});
    }
    let (mut text, mut finish, mut usage, mut id, mut model) =
        (String::new(), Value::Null, Value::Null, Value::Null, Value::Null);
    for v in values {
        // Chat.
        if let Some(choice) = v["choices"].get(0) {
            let part = if choice["message"].is_object() {
                &choice["message"]
            } else {
                &choice["delta"]
            };
            text.push_str(part["content"].as_str().unwrap_or(""));
            if !choice["finish_reason"].is_null() {
                finish = choice["finish_reason"].clone();
            }
        }
        // Anthropic.
        match v["type"].as_str() {
            Some("message_start") => {
                id = v["message"]["id"].clone();
                model = v["message"]["model"].clone();
            }
            Some("content_block_delta") => text.push_str(v["delta"]["text"].as_str().unwrap_or("")),
            Some("message_delta") => {
                finish = v["delta"]["stop_reason"].clone();
                usage = v["usage"].clone();
            }
            _ => {}
        }
        // Gemini.
        if let Some(candidate) = v["candidates"].get(0) {
            for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
                text.push_str(part["text"].as_str().unwrap_or(""));
            }
            if !candidate["finishReason"].is_null() {
                finish = candidate["finishReason"].clone();
            }
            if !v["responseId"].is_null() {
                id = v["responseId"].clone();
            }
            if !v["modelVersion"].is_null() {
                model = v["modelVersion"].clone();
            }
            if let Some(u) = v["usageMetadata"].as_object() {
                let mut u = u.clone();
                // Go added a TEXT breakdown equal to the prompt count; it carries nothing more.
                u.remove("promptTokensDetails");
                usage = Value::Object(u);
            }
        }
        if v["object"].as_str().is_some_and(|o| o.starts_with("chat.completion")) {
            id = v["id"].clone();
            model = v["model"].clone();
            if !v["usage"].is_null() {
                usage = v["usage"].clone();
            }
        }
    }
    json!({"text": text, "finish": finish, "usage": usage, "id": id, "model": model})
}

/// The recorded Go request: its headers (by name) and its JSON body.
fn go_request(raw: &str) -> (Vec<(String, String)>, Value) {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(": "))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
        .collect();
    (headers, serde_json::from_str(body).unwrap())
}

async fn deliver<E: ResponseEgress>(mut egress: E, stream: &mut Writer, mut reader: Reader) -> Result<String, String> {
    let mut out = Vec::new();
    while let Some(read) = reader.next().await {
        match read {
            Read::Record(lease) => egress
                .advance(stream, lease, |bytes| {
                    out.extend_from_slice(&lease_bytes(&bytes));
                    Ok(())
                })
                .map_err(|e| format!("egress: {e}"))?,
            Read::Terminal(Terminal::Done) => egress.finish().map_err(|e| format!("egress finish: {e}"))?,
            Read::Terminal(other) => return Err(format!("terminal {other:?}")),
        }
    }
    Ok(String::from_utf8(out).unwrap())
}

/// One scenario on the contract arm: the request the upstream got and the client output.
async fn run(s: &Value) -> (Vec<support::upstream::Captured>, Result<String, String>) {
    let upstream = StreamUpstream::start([reply(&s["upstream"])]).await;
    // The recorded key and custom header of the config entry Go selected.
    let (recorded, _) = go_request(s["request"].as_str().unwrap());
    let find = |name: &str| recorded.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
    let mut cred = credential("gemini-interactions", &upstream.url(), &find("x-goog-api-key").unwrap());
    if let Some(value) = find("x-static") {
        cred.attributes.insert("header:X-Static".into(), value);
    }
    let protocol = CLIENTS.iter().find(|(go, _)| s["source"] == *go).unwrap().1;
    let route = if protocol == "responses" {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    };
    let exchange = Exchange::new(cred, s["model"].as_str().unwrap(), route);
    let body = s["payload"].as_str().unwrap().as_bytes();
    let output = exchange_run(&exchange, protocol, Operation::Generate, s["op"] == "stream", body).await;
    (upstream.captured(), output)
}

/// One attempt of a `protocol` client's `body` on `exchange`: the client output, or the
/// failure that ended the attempt.
async fn exchange_run(
    exchange: &Exchange,
    protocol: &str,
    operation: Operation,
    stream: bool,
    body: &[u8],
) -> Result<String, String> {
    // Through the selector, as the server dispatches an attempt.
    let executors = Executors {
        claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:1").unwrap(),
        codex: Default::default(),
        devices: Default::default(),
        openai: Default::default(),
        google: GoogleExecutors {
            gemini: GeminiExecutor::with_client(wreq::Client::new()),
            ..Default::default()
        },
    };
    let streams = Streams::new();
    let mut request = streams.request();
    let started = start_interaction(exchange, protocol, operation, body, &streams, &mut request, &executors).await;
    let (started, id) = match started {
        Ok(started) => started,
        Err(e) => {
            return Err(format!("start: {} {}", e.status, String::from_utf8_lossy(&e.body)));
        }
    };
    let mut out_stream = started.stream;
    let reader = streams.reader(id);
    let output = deliver_response(
        protocol,
        operation,
        stream,
        exchange.model.as_str(),
        &mut out_stream,
        reader,
    )
    .await;
    match started.producer.await {
        Ok(Err(error)) => Err(format!(
            "producer: {} {}",
            error.status,
            String::from_utf8_lossy(&error.body)
        )),
        _ => output,
    }
}

async fn start_interaction(
    exchange: &Exchange,
    protocol: &str,
    operation: Operation,
    body: &[u8],
    streams: &Streams,
    request: &mut Writer,
    executors: &Executors,
) -> Result<(ck_provider::pipeline::Started, u64), ck_provider::exec::ExecError> {
    let executor = GeminiInteractions(&executors.google.gemini);
    let response = streams.response(request);
    let id = response.id();
    let (store, ident) = (&streams.store, identity(Direction::Request));
    let attempt = exchange.attempt();
    let model = exchange.model.as_str();
    macro_rules! go {
        ($ingress:expr) => {{
            let mut ingress = $ingress.unwrap();
            let validated = fence(&mut ingress, request, body, body.len(), &executor.capability(&attempt))
                .expect("the destination accepts it");
            assert_eq!(executors.destination(&attempt), Some("interactions"));
            let view = validated.view();
            let validated = executors.refence(&attempt, view).expect("the selector re-fences it");
            // The summary step reads the client's original body, as the server passes it.
            let mut handle = Request::new(
                validated,
                Client {
                    original: body,
                    ..exchange.request_client()
                },
            );
            executors
                .start(&attempt, &mut handle, request, response, streams.readers(id))
                .await
        }};
    }
    let started = match protocol {
        "chat" => go!(ck_translate::chat::request::Ingress::new(
            request, store, ident, operation, LIMIT
        )),
        "anthropic" => go!(ck_translate::anthropic::request::Ingress::new(
            request, store, ident, operation, LIMIT
        )),
        "responses" => go!(ck_translate::responses::request::Ingress::new(
            request, store, ident, operation, LIMIT
        )),
        _ => go!(ck_translate::gemini::request::Ingress::new(
            request, store, ident, operation, model, LIMIT
        )),
    };
    started.map(|started| (started, id))
}

async fn deliver_response(
    protocol: &str,
    operation: Operation,
    stream: bool,
    model: &str,
    out_stream: &mut Writer,
    reader: Reader,
) -> Result<String, String> {
    let mode = if stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let rid = identity(Direction::Response);
    match protocol {
        "chat" => {
            let egress =
                ck_translate::chat::egress::Egress::new(out_stream, rid, operation, mode, true, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
        "anthropic" => {
            let egress =
                ck_translate::anthropic::egress::Egress::new(out_stream, rid, operation, mode, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
        "responses" => {
            let mut egress = support::responses_egress(out_stream, operation, mode).unwrap();
            if !stream {
                // The buffered old Responses pair preferred the attempt model; request
                // logs still see the canonical model the upstream actually served.
                egress.show_model(model);
            }
            deliver(egress, out_stream, reader).await
        }
        _ => {
            let egress = ck_translate::gemini::egress::Egress::new(out_stream, rid, operation, mode, |_| {}).unwrap();
            deliver(egress, out_stream, reader).await
        }
    }
}

#[tokio::test]
async fn public_clients_reach_the_interactions_upstream() {
    let mut ran = 0;
    for s in scenarios() {
        let name = s["name"].as_str().unwrap();
        let (captured, output) = run(&s).await;
        let (headers, want_body) = go_request(s["request"].as_str().unwrap());
        assert_eq!(captured.len(), 1, "{name}: one upstream request");
        let got = &captured[0];
        assert_eq!(got.path, "/v1beta/interactions", "{name}: path");
        let got_body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(got_body, want_body, "{name}: upstream body");
        for header in ["api-revision", "content-type", "x-goog-api-key", "x-static"] {
            let want = headers.iter().find(|(n, _)| n == header).map(|(_, v)| v.as_str());
            assert_eq!(got.header(header), want, "{name}: header {header}");
        }
        let output = output.unwrap_or_else(|e| panic!("{name}: {e}"));
        let go: Vec<Value> = match s["chunks"].as_array() {
            Some(chunks) => chunks.iter().flat_map(|c| values(c.as_str().unwrap())).collect(),
            None => values(s["output"].as_str().unwrap()),
        };
        let mut ours = meaning(&values(&output));
        let go = meaning(&go);
        // Go's Anthropic usage template wrote 0 for unreported counts (docs/INTERNAL-STREAM.md
        // §3.5 keeps them unknown); the reported ones must agree.
        if let (Some(o), Some(g)) = (ours["usage"].as_object_mut(), go["usage"].as_object()) {
            for (k, v) in g {
                if s["source"] == "openai-response" {
                    continue;
                }
                o.entry(k.clone())
                    .or_insert_with(|| if v == &json!(0) { v.clone() } else { Value::Null });
            }
        }
        // Owner decision 2026-11-21 (design §3; e4dec45): the canonical output includes thought tokens, so a Chat client's
        // `completion_tokens` is 22 + 4 = 26 where Go's Chat pair wrote 22 alone. Prompt,
        // total, reasoning and cached counts are equal; the quota debit (total 39) is unchanged.
        let mut go = go;
        if name == "usage_openai_stream_interactions" {
            assert_eq!(go["usage"]["completion_tokens"], json!(22));
            go["usage"]["completion_tokens"] = json!(26);
        }
        if s["source"] == "openai-response" {
            // IDs are issued by the contract boundary; compare semantics (design §3).
            assert!(ours["id"].as_str().is_some_and(|id| !id.is_empty()));
            ours["id"] = Value::Null;
            go["id"] = Value::Null;
        }
        if s["source"] == "openai-response" {
            let uncached = if name == "int_responses_client_stream" { 3 } else { 16 };
            go["usage"]["input_uncached_tokens"] = json!(uncached);
            go["usage"]["input_tokens_details"]["cache_write_tokens"] = json!(0);
            if name == "int_responses_client_stream" {
                assert_eq!(go["usage"]["output_tokens_details"], json!({"reasoning_tokens":0}));
                go["usage"].as_object_mut().unwrap().remove("output_tokens_details");
            }
        }
        if name == "usage_responses_execute_interactions" {
            assert_eq!(go["usage"]["output_tokens"], json!(30));
            go["usage"]["output_tokens"] = json!(35);
            assert_eq!(ours["usage"]["total_tokens"], json!(55));
        }
        assert_eq!(ours, go, "{name}: client output");
        ran += 1;
    }
    assert_eq!(ran, 6, "Chat, Anthropic, Gemini and Responses client scenarios");
}

/// A Chat client's attempt on an Interactions key whose base is the local upstream answering
/// `reply`: the request the upstream got and the client output or failure.
async fn chat(
    reply: Reply,
    model: &str,
    body: &str,
    prepare: impl FnOnce(&mut Exchange),
) -> (Vec<support::upstream::Captured>, Result<String, String>) {
    let upstream = StreamUpstream::start([reply]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let mut exchange = Exchange::new(cred, model, "/v1/chat/completions");
    prepare(&mut exchange);
    let stream = body.contains(r#""stream":true"#);
    let output = exchange_run(&exchange, "chat", Operation::Generate, stream, body.as_bytes()).await;
    (upstream.captured(), output)
}

const HI: &str = r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
const DONE: &str = r#"{"id":"int_1","model":"gemini-3-pro-preview","status":"completed","outputs":[{"type":"text","text":"ok"}],"usage":{"total_input_tokens":3,"total_output_tokens":1,"total_tokens":4}}"#;

fn upload(captured: &[support::upstream::Captured]) -> Value {
    serde_json::from_slice(&captured[0].body).unwrap()
}

/// `int_basic`, `int_client_revision`, `int_config_header_revision_wins`: the default
/// revision, the client's, and the key's configured header over the client's.
#[tokio::test]
async fn the_api_revision_is_the_keys_then_the_clients_then_the_default() {
    let (captured, output) = chat(Reply::json(DONE), "gemini-3-pro-preview", HI, |_| {}).await;
    output.unwrap();
    assert_eq!(captured[0].header("api-revision"), Some("2026-05-20"));
    assert_eq!(captured[0].path, "/v1beta/interactions");
    assert_eq!(captured[0].header("x-goog-api-key"), Some("AIza-fake-int-1"));
    let client = |e: &mut Exchange| {
        e.headers.insert("Api-Revision", "2030-02-02".parse().unwrap());
    };
    let (captured, _) = chat(Reply::json(DONE), "gemini-3-pro-preview", HI, client).await;
    assert_eq!(captured[0].header("api-revision"), Some("2030-02-02"));
    let (captured, _) = chat(Reply::json(DONE), "gemini-3-pro-preview", HI, |e| {
        client(e);
        e.credential
            .attributes
            .insert("header:Api-Revision".into(), "2099-01-01".into());
    })
    .await;
    assert_eq!(captured[0].header("api-revision"), Some("2099-01-01"));
}

/// `int_model_rewritten_to_base`, `int_thinking_level`, `int_thinking_invalid`: the upload
/// names the base model; a level suffix becomes `thinking_level`; an unknown one is dropped.
#[tokio::test]
async fn the_model_suffix_becomes_the_thinking_level() {
    for (model, want) in [
        ("gemini-3-pro-preview(low)", json!({"thinking_level": "low"})),
        ("gemini-3-pro-preview(high)", json!({"thinking_level": "high"})),
        ("gemini-3-pro-preview(warp)", Value::Null),
    ] {
        let (captured, output) = chat(Reply::json(DONE), model, HI, |_| {}).await;
        output.unwrap_or_else(|e| panic!("{model}: {e}"));
        let body = upload(&captured);
        assert_eq!(body["model"], "gemini-3-pro-preview", "{model}");
        assert_eq!(body["generation_config"], want, "{model}");
    }
}

/// `int_payload_rules`: the config's Interactions override applies to the upload.
#[tokio::test]
async fn the_payload_rules_apply_to_the_interactions_upload() {
    let config = "requests:\n  payload:\n    override:\n      - models:\n          - name: gemini-3.1-pro-preview\n            protocol: interactions\n        params:\n          generation_config.seed: 7\n";
    let body = r#"{"model":"m","seed":1,"messages":[{"role":"user","content":"hi"}]}"#;
    let (captured, output) = chat(Reply::json(DONE), "gemini-3.1-pro-preview", body, |e| {
        e.cfg = ck_config::Config::parse(config).unwrap();
    })
    .await;
    output.unwrap();
    assert_eq!(upload(&captured)["generation_config"]["seed"], 7);
}

/// `int_error_status`, `int_stream_error`: a refusal is the attempt's failure with the
/// upstream's status and body (the gzip decoding is `gemini_exec::refused`, shared with
/// the Gemini key).
#[tokio::test]
async fn an_upstream_refusal_fails_the_attempt_with_its_status_and_body() {
    let refusal = r#"{"error":{"code":400,"message":"Invalid revision","status":"INVALID_ARGUMENT"}}"#;
    let (_, output) = chat(
        Reply::status(400, "application/json", refusal),
        "gemini-3-pro-preview",
        HI,
        |_| {},
    )
    .await;
    assert_eq!(output.unwrap_err(), format!("start: 400 {refusal}"));
    let overloaded = r#"{"error":{"code":503,"message":"overloaded"}}"#;
    let reply = Reply::status(503, "application/json", overloaded);
    let stream = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (captured, output) = chat(reply, "gemini-3-pro-preview", stream, |_| {}).await;
    assert_eq!(upload(&captured)["stream"], true);
    assert_eq!(output.unwrap_err(), format!("start: 503 {overloaded}"));
}

/// `int_stream_cr_lines`: CR-terminated SSE lines frame events as LF lines do.
#[tokio::test]
async fn carriage_return_lines_frame_the_stream() {
    let sse = "event: step.delta\r\r\ndata: {\"event_type\":\"step.delta\",\"index\":0,\"delta\":{\"type\":\"text\",\"text\":\"hi\"}}\r\r\n\r\r\ndata: {\"event_type\":\"interaction.completed\",\"interaction\":{\"id\":\"int_1\",\"status\":\"completed\"}}\r\r\n\r\r\nevent: done\r\r\ndata: [DONE]\r\r\n\r\n";
    let stream = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let (_, output) = chat(Reply::sse(sse), "gemini-3-pro-preview", stream, |_| {}).await;
    let output = output.unwrap();
    assert_eq!(meaning(&values(&output))["text"], "hi", "{output}");
}

/// `int_count_uses_count_tokens`: a count goes to Gemini's `countTokens` with the key's
/// headers and no revision, and its total reaches the Gemini client.
#[tokio::test]
async fn a_count_goes_to_gemini_count_tokens() {
    let upstream = StreamUpstream::start([Reply::json(
        r#"{"totalTokens":5,"promptTokensDetails":[{"modality":"TEXT","tokenCount":5}]}"#,
    )])
    .await;
    let mut cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    cred.attributes.insert("header:X-Static".into(), "static-int".into());
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/chat/completions");
    let body = br#"{"contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#;
    let output = exchange_run(&exchange, "gemini", Operation::CountTokens, false, body).await;
    let captured = upstream.captured();
    assert_eq!(captured[0].path, "/v1beta/models/gemini-3-pro-preview:countTokens");
    assert_eq!(captured[0].header("api-revision"), None);
    assert_eq!(captured[0].header("x-static"), Some("static-int"));
    assert_eq!(values(&output.unwrap())[0]["totalTokens"], 5);
    // The recorded count fixture started with a native Interactions body, whose old route
    // sent no Gemini contents. This Gemini client supplies its actual Gemini contents.
    assert_eq!(upload(&captured)["contents"][0]["parts"][0]["text"], "hi");
}

/// The count is fenced against Gemini's schema, where it goes: a user turn whose only part is
/// a file without a URI is Gemini's to judge, which Interactions generation would refuse.
#[tokio::test]
async fn a_count_is_fenced_against_the_gemini_schema() {
    let upstream = StreamUpstream::start([Reply::json(r#"{"totalTokens":1}"#)]).await;
    let cred = credential("gemini-interactions", &upstream.url(), "AIza-fake-int-1");
    let exchange = Exchange::new(cred, "gemini-3-pro-preview", "/v1/chat/completions");
    let body = br#"{"contents":[{"role":"user","parts":[{"fileData":{"mimeType":"image/png","fileUri":""}}]}]}"#;
    let output = exchange_run(&exchange, "gemini", Operation::CountTokens, false, body).await;
    assert_eq!(values(&output.unwrap())[0]["totalTokens"], 1);
    assert_eq!(upstream.captured().len(), 1);
}

/// `interaction.failed` fails the attempt with the status its native code stands for
/// (`mapInteractionsErrorToGemini`): a numeric HTTP code as it is, another number as 500.
#[tokio::test]
async fn a_failed_interaction_fails_the_attempt_with_its_code() {
    let stream = r#"{"model":"m","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    for (code, want) in [("429", "429"), ("700", "500")] {
        let sse = format!(
            "data: {{\"event_type\":\"interaction.failed\",\"error\":{{\"code\":{code},\"message\":\"m\"}}}}\n\n"
        );
        let (_, output) = chat(Reply::sse(sse), "gemini-3-pro-preview", stream, |_| {}).await;
        let error = output.unwrap_err();
        assert!(error.starts_with(&format!("producer: {want} ")), "{code}: {error}");
    }
}
