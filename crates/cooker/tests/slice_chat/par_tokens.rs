//! Token counts per provider, the usage record and the charge of the client key, through the shipped
//! listener with a loopback upstream.

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::mock::{Mock, Reply};
use super::service::Service;
use super::{CLIENT_KEY, UPSTREAM_KEY, WAIT, http};

#[path = "par_tokens/antigravity.rs"]
mod antigravity;
#[path = "par_tokens/safety_trailer.rs"]
mod safety_trailer;

const MANAGEMENT_KEY: &str = "dummy-par-management";
const BALANCE: u64 = 1_000_000;
const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";
const RESPONSES: &str = "/v1/responses";
const COMPACT: &str = "/v1/responses/compact";

struct Case {
    label: String,
    family: &'static str,
    model: &'static str,
    path: &'static str,
    stream: bool,
    reply: Reply,
    /// The record's whole `tokens` object; for Interactions, only the counts the upstream reports.
    tokens: Value,
    debit: u64,
    /// Members of the usage the client is told, or null to leave it unchecked.
    told: Value,
}

fn start(family: &str, model: &str, mock: &Mock) -> Service {
    start_with_limit(family, model, mock, false)
}

fn start_with_limit(family: &str, model: &str, mock: &Mock, usd: bool) -> Service {
    let base = match family {
        "claude" | "gemini" | "vertex" | "interactions" => mock.base_url().trim_end_matches("/v1").to_owned(),
        _ => mock.base_url(),
    };
    // Antigravity serves only an uploaded credential, under the catalog's model name.
    let upstreams = if family == "antigravity" {
        String::new()
    } else {
        format!(
            "api-keys:\n  {family}:\n    - name: up\n      base-url: {base}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: {model}, alias: pub}}]\n"
        )
    };
    let (limit, prices) = if usd {
        (
            "usd: 1".to_owned(),
            "model-prices: [{match: '*', input: 1, output: 2}]\n",
        )
    } else {
        (format!("tokens: {BALANCE}"), "")
    };
    let mut service = Service::with_config(|port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{api-keys: [{{key: {CLIENT_KEY}, limit: {{{limit}, reset: never}}}}]}}\n{upstreams}{prices}",
        )
    });
    service.start();
    if family == "antigravity" {
        let credential = json!({"type":"antigravity","access_token":"fake-access","refresh_token":"fake-refresh",
            "base_url":mock.base_url().trim_end_matches("/v1"),"expired":"2099-01-01T00:00:00Z",
            "project_id":"p","email":"a@example.invalid"});
        let upload = http::post_to(
            service.port,
            "/admin/v0/credentials?name=up.json",
            Some(MANAGEMENT_KEY),
            &[("If-None-Match", "*")],
            &credential.to_string(),
        );
        assert_eq!(upload.status, 200, "{}", upload.body);
    }
    service
}

fn usage_records(service: &Service) -> Vec<Value> {
    let mut connection = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    connection.set_read_timeout(Some(WAIT)).unwrap();
    std::io::Write::write_all(
        &mut connection,
        format!(
            "POST /admin/v0/usage/queue/drain?count=10 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            service.port
        )
        .as_bytes(),
    )
    .unwrap();
    let (head, body) = http::read_message(&mut connection).expect("usage queue reply");
    let reply = http::parse(head, body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_value(reply.json()["records"].take()).unwrap()
}

fn request(path: &str, model: &str, stream: bool) -> Value {
    if path == COMPACT {
        return json!({"model":model,"input":"hi"});
    }
    if path == RESPONSES {
        return json!({"model":model,"input":"hi","stream":stream,"max_output_tokens":100});
    }
    let mut body = json!({"model":model,"max_tokens":100,"stream":stream,"messages":[{"role":"user","content":"hi"}]});
    if path == CHAT && stream {
        body["stream_options"] = json!({"include_usage":true});
    }
    body
}

/// Whether the last usage object in the answer holds the members of `case.told`.
fn told(case: &Case, body: &str) -> Result<(), String> {
    let documents = body.lines().filter_map(|line| line.strip_prefix("data:"));
    let usage = documents
        .chain([body])
        .filter_map(|document| serde_json::from_str::<Value>(document.trim()).ok())
        .filter_map(|event| {
            let usage = [&event["usage"], &event["response"]["usage"]];
            usage.into_iter().find(|usage| usage.is_object()).cloned()
        })
        .next_back()
        .unwrap_or_default();
    match case.told.as_object() {
        Some(wanted) if wanted.iter().any(|(name, count)| usage.get(name) != Some(count)) => {
            Err(format!("the client is told {usage}, want {}", case.told))
        }
        _ => Ok(()),
    }
}

fn run(case: &Case) -> Result<(), String> {
    // A Responses request to an OpenAI-compatible upstream tries `/responses` first.
    let mut script = Vec::new();
    if case.family == "openai-compatibility" && case.path == RESPONSES {
        script.push(Reply::Json(404, String::new()));
    }
    script.push(case.reply.clone());
    let mock = Mock::start(script);
    let service = start(case.family, case.model, &mock);
    let model = if case.family == "antigravity" {
        case.model
    } else {
        "pub"
    };
    let body = request(case.path, model, case.stream).to_string();
    let reply = http::post_to(service.port, case.path, Some(CLIENT_KEY), &[], &body);
    if reply.status != 200 {
        return Err(format!("status {} {}", reply.status, reply.body));
    }
    let shown = told(case, &reply.body);
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut records = usage_records(&service);
    while records.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        records = usage_records(&service);
    }
    let tokens = records.first().map_or(Value::Null, |r| r["tokens"].clone());
    let mut debit = BALANCE - service.remaining();
    while debit != case.debit && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
        debit = BALANCE - service.remaining();
    }
    let counted = if case.family == "interactions" {
        let mut wanted = case.tokens.as_object().unwrap().iter();
        wanted.all(|(name, count)| tokens.get(name) == Some(count))
    } else {
        tokens == case.tokens
    };
    if records.len() != 1 || !counted || debit != case.debit {
        return Err(format!(
            "{} records, tokens {tokens} debit {debit}, want {} debit {}",
            records.len(),
            case.tokens,
            case.debit
        ));
    }
    shown
}

/// Every mismatching case is listed, not only the first.
fn check(cases: Vec<Case>) {
    let failures: Vec<String> = cases
        .iter()
        .filter_map(|case| run(case).err().map(|why| format!("{}: {why}", case.label)))
        .collect();
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn sse(events: &[Value]) -> Reply {
    Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: None,
        truncate: false,
    }
}

fn json_reply(body: Value) -> Reply {
    Reply::Json(200, body.to_string())
}

/// One case for each client route and framing; `reply` picks the upstream answer for it.
fn every_client(
    label: &str,
    family: &'static str,
    model: &'static str,
    reply: impl Fn(&str, bool) -> Reply,
    tokens: &Value,
    debit: u64,
) -> Vec<Case> {
    let mut cases = Vec::new();
    for path in [CHAT, MESSAGES, RESPONSES] {
        for stream in [false, true] {
            cases.push(Case {
                label: format!("{label} {path} stream={stream}"),
                family,
                model,
                path,
                stream,
                reply: reply(path, stream),
                tokens: tokens.clone(),
                debit,
                told: Value::Null,
            });
        }
    }
    cases
}

const CLAUDE: &str = "claude-sonnet-4-5-20250929";

fn claude_reply(native_buffered: bool) -> Reply {
    let usage = json!({"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":30,
        "cache_creation_input_tokens":40,
        "cache_creation":{"ephemeral_5m_input_tokens":25,"ephemeral_1h_input_tokens":15},
        "output_tokens_details":{"thinking_tokens":5}});
    let message = json!({"id":"msg","type":"message","role":"assistant","model":CLAUDE,
        "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","stop_sequence":null,"usage":usage});
    if native_buffered {
        return json_reply(message);
    }
    let mut start = message.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"]["output_tokens"] = json!(1);
    sse(&[
        json!({"type":"message_start","message":start}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},
            "usage":{"output_tokens":20,"output_tokens_details":{"thinking_tokens":5}}}),
        json!({"type":"message_stop"}),
    ])
}

fn chat_reply(usage: &Value, stream: bool) -> Reply {
    if !stream {
        return json_reply(
            json!({"id":"c","object":"chat.completion","created":1,"model":"up-model",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],
            "usage":usage}),
        );
    }
    let chunk = |choices: Value| json!({"id":"c","object":"chat.completion.chunk","created":1,"model":"up-model","choices":choices});
    let mut last = chunk(json!([]));
    last["usage"] = usage.clone();
    let mut reply = sse(&[
        chunk(json!([{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}])),
        chunk(json!([{"index":0,"delta":{},"finish_reason":"stop"}])),
        last,
    ]);
    if let Reply::Sse { events, .. } = &mut reply {
        events.push("[DONE]".into());
    }
    reply
}

fn responses_stream() -> Reply {
    let item = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"hi","annotations":[]}]});
    let response = |status: &str, output: Value, usage: Value| {
        json!({"id":"resp_1","object":"response","created_at":1,"model":"up-model",
            "status":status,"output":output,"usage":usage})
    };
    let usage = json!({"input_tokens":100,"output_tokens":50,"total_tokens":150,
        "input_tokens_details":{"cached_tokens":40,"cache_write_tokens":10,
            "cache_write_tokens_details":{"ttl_30m_tokens":6,"ttl_12h_tokens":4}},
        "output_tokens_details":{"reasoning_tokens":20}});
    sse(&[
        json!({"type":"response.created","sequence_number":0,"response":response("in_progress", json!([]), Value::Null)}),
        json!({"type":"response.output_item.added","sequence_number":1,"output_index":0,
            "item":{"id":"msg_1","type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","sequence_number":2,"output_index":0,"content_index":0,
            "item_id":"msg_1","part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","sequence_number":3,"output_index":0,"content_index":0,
            "item_id":"msg_1","delta":"hi"}),
        json!({"type":"response.output_item.done","sequence_number":4,"output_index":0,"item":item}),
        json!({"type":"response.completed","sequence_number":5,"response":response("completed", json!([item]), usage)}),
    ])
}

fn gemini_body(usage: Option<&Value>) -> Value {
    let mut body = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},"index":0}],
        "modelVersion":"gemini-2.5-pro","responseId":"r"});
    if let Some(usage) = usage {
        body["candidates"][0]["finishReason"] = json!("STOP");
        body["usageMetadata"] = usage.clone();
    }
    body
}

fn gemini_usage(total: bool) -> Value {
    let mut usage = json!({"promptTokenCount":100,"candidatesTokenCount":50,"thoughtsTokenCount":20,
        "cachedContentTokenCount":40,"toolUsePromptTokenCount":7});
    if total {
        usage["totalTokenCount"] = json!(177);
    }
    usage
}

#[test]
fn claude_cache_reads_and_writes_are_counted_once() {
    let tokens = json!({"input_tokens":80,"output_tokens":20,"reasoning_tokens":5,
        "cache_read_tokens":30,"cache_read_tokens_present":true,"cache_creation_tokens":40,
        "cache_creation_5m_tokens":25,"cache_creation_1h_tokens":15,"total_tokens":100});
    let reply = |path: &str, stream: bool| claude_reply(path == MESSAGES && !stream);
    check(every_client("claude", "claude", CLAUDE, reply, &tokens, 100));
}

#[test]
fn openai_chat_and_responses_totals_match() {
    let full = json!({"prompt_tokens":100,"completion_tokens":50,"total_tokens":150,
        "prompt_tokens_details":{"cached_tokens":40,"cache_write_tokens":10},
        "completion_tokens_details":{"reasoning_tokens":20}});
    let counted = json!({"input_tokens":100,"output_tokens":50,"reasoning_tokens":20,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"cache_creation_tokens":10,"total_tokens":150});
    let mut cases = every_client(
        "chat full",
        "openai-compatibility",
        "up-model",
        |_, stream| chat_reply(&full, stream),
        &counted,
        150,
    );
    for (label, usage, total) in [
        (
            "chat without total",
            json!({"prompt_tokens":100,"completion_tokens":50}),
            150,
        ),
        (
            "chat total wins",
            json!({"prompt_tokens":100,"completion_tokens":50,"total_tokens":999}),
            999,
        ),
    ] {
        let tokens =
            json!({"input_tokens":100,"output_tokens":50,"cache_read_tokens_present":false,"total_tokens":total});
        cases.extend(every_client(
            label,
            "openai-compatibility",
            "up-model",
            |_, stream| chat_reply(&usage, stream),
            &tokens,
            total,
        ));
    }
    let mut written = counted.clone();
    written["cache_creation_30m_tokens"] = json!(6);
    written["cache_creation_12h_tokens"] = json!(4);
    for (family, model) in [("codex", "gpt-5.6"), ("xai", "grok-4"), ("meta", "muse-spark-1")] {
        cases.extend(every_client(
            family,
            family,
            model,
            |_, _| responses_stream(),
            &written,
            150,
        ));
    }
    check(cases);
}

#[test]
fn gemini_family_thoughts_and_tool_use_are_counted() {
    let tokens = json!({"input_tokens":107,"output_tokens":70,"reasoning_tokens":20,
        "cache_read_tokens":40,"cache_read_tokens_present":true,"total_tokens":177});
    let mut cases = Vec::new();
    // The debit is the same sum with or without the upstream's `total_tokens`.
    for (label, total) in [("with total", true), ("without total", false)] {
        let usage = gemini_usage(total);
        let reply = |_: &str, stream: bool| {
            if stream {
                sse(&[gemini_body(None), gemini_body(Some(&usage))])
            } else {
                json_reply(gemini_body(Some(&usage)))
            }
        };
        for family in ["gemini", "vertex"] {
            let label = format!("{family} {label}");
            cases.extend(every_client(&label, family, "gemini-2.5-pro", reply, &tokens, 177));
        }
    }
    check(cases);
}

#[test]
fn gemini_partial_usage_replaces_a_stale_total() {
    let mut first = gemini_body(None);
    let mut cases = Vec::new();
    for family in ["gemini", "vertex"] {
        for (label, usage, output, total) in [
            ("count only", json!({"candidatesTokenCount":1000}), Some(1000), 1003),
            ("thoughts only", json!({"thoughtsTokenCount":1000}), Some(1000), 1003),
            ("metadata only", json!({"trafficType":"ON_DEMAND"}), None, 3),
            ("cached only", json!({"cachedContentTokenCount":2}), None, 5),
            ("same count", json!({"promptTokenCount":3}), None, 5),
            (
                "new total",
                json!({"candidatesTokenCount":1000,"totalTokenCount":2000}),
                Some(1000),
                2000,
            ),
        ] {
            let cached = usage.get("cachedContentTokenCount");
            // A total that has to stay may be more than the prompt, so that a sum would differ.
            let before = if output.is_none() { total } else { 3 };
            first["usageMetadata"] = json!({"promptTokenCount":3,"totalTokenCount":before});
            let mut tokens = json!({"input_tokens":3,"total_tokens":total});
            tokens["cache_read_tokens_present"] = json!(cached.is_some());
            if let Some(cached) = cached {
                tokens["cache_read_tokens"] = cached.clone();
            }
            if let Some(output) = output {
                tokens["output_tokens"] = json!(output);
            }
            if let Some(thoughts) = usage.get("thoughtsTokenCount") {
                tokens["reasoning_tokens"] = thoughts.clone();
            }
            cases.push(Case {
                label: format!("{family} {label}"),
                family,
                model: "gemini-2.5-pro",
                path: CHAT,
                stream: true,
                reply: sse(&[first.clone(), gemini_body(Some(&usage))]),
                tokens,
                debit: total,
                told: Value::Null,
            });
        }
    }
    check(cases);
}

/// The other names and places an interaction's usage is read from.
#[test]
fn interactions_usage_is_read_where_the_old_reader_found_it() {
    let own = json!({"total_input_tokens":20,"total_output_tokens":30,"total_tool_use_tokens":6});
    let mixed = json!({"prompt_tokens":20,"completion_tokens":30,"total_tool_use_tokens":6,
        "thoughtsTokenCount":4,"totalTokenCount":60});
    let mut cases = Vec::new();
    for (label, place, usage, output, total) in [
        ("total_usage", "total_usage", own, 30, 56),
        ("gemini names", "usage", mixed, 34, 60),
    ] {
        let mut done = json!({"id":"i1","object":"interaction","model":"gemini-3-pro","status":"completed",
            "steps":[{"type":"model_output","content":[{"type":"text","text":"hi"}]}]});
        done[place] = usage;
        let reply = |_: &str, stream: bool| {
            if !stream {
                return json_reply(done.clone());
            }
            sse(&[
                json!({"event_type":"interaction.created","interaction":{"id":"i1","model":"gemini-3-pro","status":"in_progress"}}),
                json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
                json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"hi"}}),
                json!({"event_type":"step.stop","index":0}),
                json!({"event_type":"interaction.completed","interaction":done}),
            ])
        };
        let mut tokens = json!({"input_tokens":26,"output_tokens":output,"total_tokens":total});
        if output == 34 {
            tokens["reasoning_tokens"] = json!(4);
        }
        cases.extend(every_client(
            label,
            "interactions",
            "gemini-3-pro",
            reply,
            &tokens,
            total,
        ));
    }
    // The earlier version did not serve Responses requests on this family.
    cases.retain(|case| case.path != RESPONSES);
    check(cases);
}

#[test]
fn interactions_tool_use_tokens_are_input() {
    let tokens = json!({"input_tokens":26,"output_tokens":30,"total_tokens":56});
    let mut cases = Vec::new();
    // The accepted names, the preferred ones first.
    let names = [
        ("own names", json!({"total_input_tokens":20,"total_output_tokens":30})),
        ("prompt_tokens", json!({"prompt_tokens":20,"output_tokens":30})),
        ("completion_tokens", json!({"prompt_tokens":20,"completion_tokens":30})),
        (
            "both",
            json!({"prompt_tokens":20,"total_input_tokens":90,"completion_tokens":30,"total_output_tokens":90}),
        ),
    ];
    // Without a total the debit comes from the two counts; one case reports it.
    let totals = [(&names[0], Some(56))].into_iter();
    for ((name, counts), total) in totals.chain(names.iter().map(|names| (names, None))) {
        let label = format!("{name} total={total:?}");
        let mut usage = counts.clone();
        usage["total_tool_use_tokens"] = json!(6);
        if let Some(total) = total {
            usage["total_tokens"] = json!(total);
        }
        let done = json!({"id":"i1","object":"interaction","model":"gemini-3-pro","status":"completed",
            "steps":[{"type":"model_output","content":[{"type":"text","text":"hi"}]}],"usage":usage});
        let reply = |_: &str, stream: bool| {
            if !stream {
                return json_reply(done.clone());
            }
            sse(&[
                json!({"event_type":"interaction.created","interaction":{"id":"i1","model":"gemini-3-pro","status":"in_progress"}}),
                json!({"event_type":"step.start","index":0,"step":{"type":"model_output"}}),
                json!({"event_type":"step.delta","index":0,"delta":{"type":"text","text":"hi"}}),
                json!({"event_type":"step.stop","index":0}),
                json!({"event_type":"interaction.completed","interaction":done}),
            ])
        };
        let mut both = every_client(&label, "interactions", "gemini-3-pro", reply, &tokens, 56);
        // The earlier version did not serve Responses requests on this family.
        both.retain(|case| case.path != RESPONSES);
        for case in &mut both {
            case.told = match case.path {
                CHAT => json!({"prompt_tokens":26,"completion_tokens":30,"total_tokens":56}),
                _ => json!({"input_tokens":26,"output_tokens":30}),
            };
        }
        cases.extend(both);
    }
    check(cases);
}
