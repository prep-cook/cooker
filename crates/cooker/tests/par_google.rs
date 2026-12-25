//! Antigravity, Devin, Gemini Interactions and AI Studio served to Chat, Messages, Gemini and
//! Responses clients by a spawned `cooker` child, buffered and streaming, with loopback
//! upstreams. Credentials arrive as a user's do: an uploaded credential file, a config key, or
//! a browser on the relay.
//!
//! Upstream paths: `antigravity_request.rs` `GENERATE_PATH` / `STREAM_PATH`
//! (Claude models stream upstream whatever the client asked), `devin_wire.rs` `CHAT_PATH`,
//! `gemini.rs` `{base}/v1beta/interactions` (Chat, Responses, Claude and Gemini clients alike),
//! and `aistudio.rs` `endpoint` under `generativelanguage.googleapis.com`.

use std::io::Write;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

#[allow(dead_code)]
#[path = "slice_chat/http.rs"]
mod http;
#[allow(dead_code)]
#[path = "slice_chat/mock.rs"]
mod mock;
#[path = "par_google/request.rs"]
mod request;
#[allow(dead_code)]
#[path = "slice_chat/service.rs"]
mod service;
#[path = "par_google/upstream.rs"]
mod upstream;

use service::Service;
use upstream::{Hit, Hits};

const BIN: &str = env!("CARGO_BIN_EXE_cooker");
const SAVE_GATE_ENV: &str = "COOKER_TEST_SAVE_GATE";
const WAIT: Duration = Duration::from_secs(30);
const CLIENT_KEY: &str = "dummy-control-demo";
const LEGACY_KEY: &str = "dummy-legacy-key";
const UNINITIALIZED_KEY: &str = "dummy-control-other";
const UPSTREAM_KEY: &str = "dummy-upstream-key";
const MANAGEMENT_KEY: &str = "dummy-management-fixture";
const RELAY_KEY: &str = "dummy-relay-key";

const BALANCE: u64 = 1_000_000;
const INPUT: u64 = 11;
const OUTPUT: u64 = 7;
/// The total Antigravity, Interactions and AI Studio report: more than input plus output, so
/// a debit or an answer summed from the parts shows.
const REPORTED: u64 = 23;
const SYSTEM: &str = "Answer in one sentence.";
const USER: &str = "What is the weather in Paris?";
const TEXT: &str = "Checking the weather.";
const TOOL: &str = "get_weather";
const ARGS_CITY: &str = "Paris";

#[derive(Clone, Copy, PartialEq)]
enum Provider {
    Antigravity,
    Devin,
    Interactions,
    AiStudio,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Client {
    Chat,
    Messages,
    Gemini,
    Responses,
}

const CLIENTS: [Client; 4] = [Client::Chat, Client::Messages, Client::Gemini, Client::Responses];

struct Backend {
    service: Service,
    hits: Hits,
}

fn get(port: u16, path: &str, key: &str) -> http::Response {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).unwrap();
    let (head, body) = http::read_message(&mut stream).expect("reply");
    http::parse(head, body)
}

fn upload(service: &Service, name: &str, credential: &Value) {
    let path = format!("/admin/v0/credentials?name={name}");
    let reply = http::post_to(
        service.port,
        &path,
        Some(MANAGEMENT_KEY),
        &[("If-None-Match", "*")],
        &credential.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
}

fn backend(provider: Provider, model: &str) -> Backend {
    let (url, mut hits) = upstream::http_mock();
    let tail = match provider {
        Provider::Interactions => format!(
            "api-keys:\n  interactions:\n    - name: up\n      base-url: {url}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: {model}}}]\n"
        ),
        Provider::AiStudio => format!("oauth: {{providers: {{aistudio: {{relay-keys: [{RELAY_KEY}]}}}}}}\n"),
        _ => String::new(),
    };
    let mut service = Service::with_config(|port, data| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{control-keys: [{{ref: demo, key: {CLIENT_KEY}}}]}}\nquota: {{directory: {}}}\n{tail}",
            data.display(),
        )
    });
    service.quota_init(BALANCE);
    service.start();
    match provider {
        Provider::Antigravity => upload(
            &service,
            "up.json",
            &json!({"type": "antigravity", "access_token": "fake-access", "refresh_token": "fake-refresh",
                "base_url": url, "expired": "2099-01-01T00:00:00Z", "project_id": "p",
                "email": "a@example.invalid"}),
        ),
        Provider::Devin => upload(
            &service,
            "devin.json",
            &json!({"type": "devin", "api_key": "devin-session-token$fixture",
                "session_token": "devin-session-token$fixture", "device_seed": "seed-1", "base_url": url}),
        ),
        Provider::AiStudio => hits = upstream::relay_browser(service.port, RELAY_KEY),
        Provider::Interactions => {}
    }
    if provider == Provider::Devin {
        // The cells use what start-up loads from the stored credential, not the upload's copy.
        assert!(service.terminate().success(), "{}", service.log());
        service.start();
    }
    Backend { service, hits }
}

/// A normal start lists the model for the client key.
fn listed(service: &Service, model: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let reply = get(service.port, "/v1/models", CLIENT_KEY);
        let body: Value = serde_json::from_str(&reply.body).unwrap_or_default();
        let ids = body["data"].as_array().into_iter().flatten();
        let ids: Vec<&str> = ids.filter_map(|m| m["id"].as_str()).collect();
        if ids.contains(&model) {
            return;
        }
        assert!(Instant::now() < deadline, "{model} is not listed: {ids:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn schema() -> Value {
    json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]})
}

fn request(client: Client, model: &str, stream: bool) -> (String, Value) {
    let schema = schema();
    match client {
        Client::Chat => {
            let mut body = json!({"model": model, "stream": stream,
                "messages": [{"role": "system", "content": SYSTEM}, {"role": "user", "content": USER}],
                "tools": [{"type": "function", "function": {"name": TOOL, "parameters": schema}}]});
            if stream {
                body["stream_options"] = json!({"include_usage": true});
            }
            ("/v1/chat/completions".into(), body)
        }
        Client::Messages => (
            "/v1/messages".into(),
            json!({"model": model, "max_tokens": 100, "stream": stream, "system": SYSTEM,
                "messages": [{"role": "user", "content": USER}],
                "tools": [{"name": TOOL, "input_schema": schema}]}),
        ),
        Client::Gemini => {
            let action = if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            };
            let body = json!({"systemInstruction": {"parts": [{"text": SYSTEM}]},
                "contents": [{"role": "user", "parts": [{"text": USER}]}],
                "tools": [{"functionDeclarations": [{"name": TOOL, "parameters": schema}]}]});
            (format!("/v1beta/models/{model}:{action}"), body)
        }
        Client::Responses => (
            "/v1/responses".into(),
            json!({"model": model, "stream": stream, "instructions": SYSTEM,
                "input": [{"role": "user", "content": USER}],
                "tools": [{"type": "function", "name": TOOL, "parameters": schema}]}),
        ),
    }
}

/// What the client was told, in one shape for all four formats. A streamed answer's text and
/// tool call come from its delta events only, so a lone final snapshot yields neither.
#[derive(Default, Debug)]
struct Told {
    text: String,
    tool: String,
    args: String,
    model: String,
    input: u64,
    output: u64,
    total: u64,
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn set(slot: &mut u64, value: &Value) {
    if let Some(n) = value.as_u64() {
        *slot = n;
    }
}

fn read_chat(told: &mut Told, doc: &Value, stream: bool) {
    let message = &doc["choices"][0][if stream { "delta" } else { "message" }];
    told.text += text(&message["content"]);
    for call in message["tool_calls"].as_array().into_iter().flatten() {
        told.tool += text(&call["function"]["name"]);
        told.args += text(&call["function"]["arguments"]);
    }
    told.model += if told.model.is_empty() { text(&doc["model"]) } else { "" };
    set(&mut told.input, &doc["usage"]["prompt_tokens"]);
    set(&mut told.output, &doc["usage"]["completion_tokens"]);
    set(&mut told.total, &doc["usage"]["total_tokens"]);
}

fn read_messages(told: &mut Told, doc: &Value, stream: bool) {
    let message = match doc["type"].as_str() {
        Some("message_start") => &doc["message"],
        _ => doc,
    };
    let blocks = message["content"].as_array().filter(|_| !stream);
    for block in blocks.into_iter().flatten() {
        told.text += text(&block["text"]);
        if block["type"] == "tool_use" {
            told.tool += text(&block["name"]);
            told.args += &block["input"].to_string();
        }
    }
    if doc["content_block"]["type"] == "tool_use" {
        told.tool += text(&doc["content_block"]["name"]);
    }
    told.text += text(&doc["delta"]["text"]);
    told.args += text(&doc["delta"]["partial_json"]);
    told.model += text(&message["model"]);
    for usage in [&message["usage"], &doc["usage"]] {
        if usage["input_tokens"].as_u64().is_some_and(|n| n > 0) {
            set(&mut told.input, &usage["input_tokens"]);
        }
        set(&mut told.output, &usage["output_tokens"]);
    }
    told.total = told.input + told.output;
}

fn read_gemini(told: &mut Told, doc: &Value, stream: bool) {
    let candidate = &doc["candidates"][0];
    // A stream's text must precede the chunk that finishes it; the call may arrive with it.
    let finishing = stream && candidate["finishReason"].is_string();
    for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
        if !finishing {
            told.text += text(&part["text"]);
        }
        let call = &part["functionCall"];
        if call.is_object() {
            told.tool += text(&call["name"]);
            told.args += &call["args"].to_string();
        }
    }
    told.model = match doc["modelVersion"].as_str() {
        Some(model) => model.to_owned(),
        None => std::mem::take(&mut told.model),
    };
    set(&mut told.input, &doc["usageMetadata"]["promptTokenCount"]);
    set(&mut told.output, &doc["usageMetadata"]["candidatesTokenCount"]);
    set(&mut told.total, &doc["usageMetadata"]["totalTokenCount"]);
}

/// Model and usage of a whole response object, buffered or the one `response.completed` carries.
fn read_response_totals(told: &mut Told, response: &Value) {
    told.model += text(&response["model"]);
    set(&mut told.input, &response["usage"]["input_tokens"]);
    set(&mut told.output, &response["usage"]["output_tokens"]);
    set(&mut told.total, &response["usage"]["total_tokens"]);
}

fn read_responses(told: &mut Told, doc: &Value) {
    match doc["type"].as_str() {
        Some("response.output_text.delta") => told.text += text(&doc["delta"]),
        Some("response.output_item.added") if doc["item"]["type"] == "function_call" => {
            told.tool += text(&doc["item"]["name"]);
        }
        Some("response.function_call_arguments.delta") => told.args += text(&doc["delta"]),
        Some("response.completed") => read_response_totals(told, &doc["response"]),
        Some(_) => {}
        None => {
            for item in doc["output"].as_array().into_iter().flatten() {
                for part in item["content"].as_array().into_iter().flatten() {
                    told.text += text(&part["text"]);
                }
                if item["type"] == "function_call" {
                    told.tool += text(&item["name"]);
                    told.args += text(&item["arguments"]);
                }
            }
            read_response_totals(told, doc);
        }
    }
}

fn documents(stream: bool, body: &str) -> Result<Vec<Value>, String> {
    if stream {
        let data = body.lines().filter_map(|line| line.strip_prefix("data:"));
        Ok(data.filter_map(|d| serde_json::from_str(d.trim()).ok()).collect())
    } else {
        let doc = serde_json::from_str(body).map_err(|e| format!("not JSON ({e}): {body}"))?;
        Ok(vec![doc])
    }
}

fn read_answer(client: Client, stream: bool, documents: &[Value]) -> Told {
    let mut told = Told::default();
    for doc in documents {
        match client {
            Client::Chat => read_chat(&mut told, doc, stream),
            Client::Messages => read_messages(&mut told, doc, stream),
            Client::Gemini => read_gemini(&mut told, doc, stream),
            Client::Responses => read_responses(&mut told, doc),
        }
    }
    told
}

fn check_told(told: &Told, model: &str, total: u64) -> Result<(), String> {
    // A streamed Messages tool block opens with an empty input before its deltas.
    let args = told.args.trim_start_matches("{}");
    let args: Value = serde_json::from_str(args).unwrap_or_default();
    let ok = told.text == TEXT
        && told.tool == TOOL
        && args == json!({"city": ARGS_CITY})
        && told.model == model
        && (told.input, told.output, told.total) == (INPUT, OUTPUT, total);
    if ok {
        Ok(())
    } else {
        Err(format!("answer {told:?}, want total {total}"))
    }
}

/// The total the upstream reports; Devin's frames carry only input and output.
fn reported(provider: Provider) -> u64 {
    match provider {
        Provider::Devin => INPUT + OUTPUT,
        _ => REPORTED,
    }
}

fn check_answer(
    provider: Provider,
    client: Client,
    stream: bool,
    model: &str,
    reply: &http::Response,
) -> Result<(), String> {
    // The Messages format has no total of its own.
    let total = match client {
        Client::Messages => INPUT + OUTPUT,
        _ => reported(provider),
    };
    let body = &reply.body;
    let fail = |why: String| format!("{why} from {body}");
    let kind = http::header(&reply.head, "content-type").unwrap_or_default();
    if stream && !kind.starts_with("text/event-stream") {
        return Err(fail(format!("content type {kind:?}")));
    }
    let documents = documents(stream, body)?;
    check_told(&read_answer(client, stream, &documents), model, total).map_err(fail)?;
    if stream && client == Client::Responses {
        // The terminal snapshot holds the whole answer as well.
        let done = documents.iter().find(|d| d["type"] == "response.completed");
        let snapshot = done.map(|d| d["response"].clone()).unwrap_or_default();
        check_told(&read_answer(client, false, &[snapshot]), model, total).map_err(fail)?;
    }
    Ok(())
}

fn usage_records(service: &Service) -> usize {
    let path = "/admin/v0/usage/queue/drain?count=10";
    let reply = http::post_to(service.port, path, Some(MANAGEMENT_KEY), &[], "");
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["records"].as_array().unwrap().len()
}

fn run(provider: Provider, model: &str, client: Client, stream: bool) -> Result<(), String> {
    let backend = backend(provider, model);
    listed(&backend.service, model);
    let (path, body) = request(client, model, stream);
    let revision = backend.service.revision();
    let reply = http::post_to(backend.service.port, &path, Some(CLIENT_KEY), &[], &body.to_string());
    if reply.status != 200 {
        return Err(format!("status {} {}", reply.status, reply.body));
    }
    check_answer(provider, client, stream, model, &reply)?;
    let hits = backend.hits.lock().unwrap().clone();
    let generations: Vec<&Hit> = hits
        .iter()
        .filter(|h| h.path.to_ascii_lowercase().contains("generatecontent") || h.path.contains("interactions"))
        .chain(hits.iter().filter(|h| h.path.ends_with("/GetChatMessage")))
        .collect();
    let [hit] = generations[..] else {
        return Err(format!("{} generation requests", generations.len()));
    };
    request::check(provider, model, client, stream, hit)?;
    let deadline = Instant::now() + WAIT;
    while backend.service.remaining() == BALANCE && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    // Long enough for a second debit or record to land before they are counted.
    std::thread::sleep(Duration::from_millis(200));
    let debit = BALANCE - backend.service.remaining();
    // Each debit advances the saved ledger's revision once.
    let moved = backend.service.revision() - revision;
    let records = usage_records(&backend.service);
    let want = reported(provider);
    if (debit, moved, records) != (want, 1, 1) {
        return Err(format!(
            "debit {debit} in {moved} ledger moves over {records} records, want {want} in 1 over 1"
        ));
    }
    Ok(())
}

/// Every client, buffered and streaming; all mismatches are listed, not only the first.
fn matrix(provider: Provider, model: &str) {
    let mut failures = Vec::new();
    for client in CLIENTS {
        for stream in [false, true] {
            let result = std::panic::catch_unwind(|| run(provider, model, client, stream));
            let result = result.unwrap_or_else(|_| Err("panicked (see output)".into()));
            let verdict = if result.is_ok() { "PASS" } else { "FAIL" };
            println!("CELL {model} {client:?} stream={stream} {verdict}");
            if let Err(why) = result {
                failures.push(format!("{model} {client:?} stream={stream}: {why}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn antigravity_gemini_model_serves_every_client() {
    matrix(Provider::Antigravity, "gemini-3-flash");
}

#[test]
fn antigravity_claude_model_serves_every_client() {
    matrix(Provider::Antigravity, "claude-sonnet-4-6");
}

#[test]
fn devin_serves_every_client() {
    // `registry/devin.rs` namespaces every Devin model under `devin/`
    // and strips the prefix for the upstream model.
    matrix(Provider::Devin, "devin/swe-2");
}

#[test]
fn gemini_interactions_serves_every_client() {
    matrix(Provider::Interactions, "gemini-3-pro");
}

#[test]
fn aistudio_serves_every_client() {
    matrix(Provider::AiStudio, "gemini-2.5-pro");
}

/// The request type Antigravity gets: a lone web search tool is a native search only for a
/// model an Antigravity account offers with search, and an image model without one makes images.
#[test]
fn antigravity_request_type_follows_the_registered_model() {
    let search = json!([{"type": "web_search_20250305", "name": "web_search"}]);
    for (model, client, tools, want) in [
        ("gemini-3-flash", Client::Messages, search.clone(), "web_search"),
        (
            "gemini-3-flash",
            Client::Responses,
            json!([{"type": "web_search"}]),
            "web_search",
        ),
        ("gemini-3-flash", Client::Messages, json!([]), "agent"),
        ("gemini-3.1-flash-image", Client::Messages, json!([]), "image_gen"),
        ("gemini-3.1-flash-image", Client::Messages, search, "web_search"),
    ] {
        let backend = backend(Provider::Antigravity, model);
        listed(&backend.service, model);
        let (path, mut body) = request(client, model, false);
        body["tools"] = tools;
        let reply = http::post_to(backend.service.port, &path, Some(CLIENT_KEY), &[], &body.to_string());
        assert_eq!(reply.status, 200, "{model} {client:?}: {}", reply.body);
        let hits = backend.hits.lock().unwrap();
        let hit = hits.iter().find(|h| h.path.contains("enerateContent")).unwrap();
        let sent: Value = serde_json::from_slice(&hit.body).unwrap();
        assert_eq!(sent["requestType"], want, "{model} {client:?}: {sent}");
    }
}
