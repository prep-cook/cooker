//! Old-generation usage export behaviours, asserted through the shipped listener: one mock
//! upstream answer, one client request, then the record the management usage queue returns.

use std::time::Duration;

use crate::mock::{Mock, Reply};
use crate::service::Service;
use crate::{CLIENT_KEY, LEGACY_KEY, UPSTREAM_KEY, WAIT, http, mock};
use serde_json::{Value, json};

const MANAGEMENT_KEY: &str = "dummy-par-management";
const CHAT: &str = "/v1/chat/completions";
const MESSAGES: &str = "/v1/messages";
const RESPONSES: &str = "/v1/responses";

pub(super) fn start(family: &str, model: &str, mock: &Mock, extra: &str) -> Service {
    let base = match family {
        "claude" | "gemini" => mock.base_url().trim_end_matches("/v1").to_owned(),
        _ => mock.base_url(),
    };
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{usage: {{usage-statistics-enabled: true{extra}}}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  {family}:\n    - name: up\n      base-url: {base}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: {model}, alias: pub}}]\n",
        )
    });
    service.limit(CLIENT_KEY, 1_000_000_000);
    service.start();
    service
}

pub(super) fn usage_records(service: &Service) -> Vec<Value> {
    let path = "/admin/v0/usage/queue/drain?count=10";
    let Value::Array(records) = managed(service, "POST", path)["records"].take() else {
        panic!("the usage queue is a list")
    };
    records
}

/// The JSON a management request without a body answers with.
pub(super) fn managed(service: &Service, method: &str, path: &str) -> Value {
    let mut connection = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    connection.set_read_timeout(Some(WAIT)).unwrap();
    std::io::Write::write_all(
        &mut connection,
        format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {MANAGEMENT_KEY}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            service.port
        )
        .as_bytes(),
    )
    .unwrap();
    let (head, body) = http::read_message(&mut connection).expect("a management reply");
    let reply = http::parse(head, body);
    assert_eq!(reply.status, 200, "{}", reply.body);
    serde_json::from_str(&reply.body).unwrap()
}

struct Case {
    label: &'static str,
    family: &'static str,
    model: &'static str,
    path: &'static str,
    request: Value,
    reply: Reply,
    /// JSON pointer and expected value; `Null` means the record has no such member.
    expect: Vec<(&'static str, Value)>,
}

/// Every mismatching case is listed, not only the first.
fn check(cases: Vec<Case>) {
    let mut failures = Vec::new();
    for case in cases {
        let mock = Mock::start(vec![case.reply]);
        let service = start(case.family, case.model, &mock, "");
        let reply = http::post_to(
            service.port,
            case.path,
            Some(CLIENT_KEY),
            &[],
            &case.request.to_string(),
        );
        if reply.status != 200 {
            failures.push(format!("{}: status {} {}", case.label, reply.status, reply.body));
            continue;
        }
        let mut records = usage_records(&service);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while records.is_empty() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            records = usage_records(&service);
        }
        let Some(record) = records.first() else {
            failures.push(format!("{}: no usage record", case.label));
            continue;
        };
        for (pointer, want) in case.expect {
            let got = record.pointer(pointer);
            if got != (!want.is_null()).then_some(&want) {
                failures.push(format!("{}: {pointer} = {got:?}, want {want}", case.label));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

pub(super) fn sse(events: &[Value]) -> Reply {
    Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: None,
        truncate: false,
    }
}

pub(super) fn ask(stream: bool) -> Value {
    json!({"model":"pub","max_tokens":10,"stream":stream,"messages":[{"role":"user","content":"hi"}]})
}

fn claude(label: &'static str, reply: Reply, stream: bool, expect: Vec<(&'static str, Value)>) -> Case {
    Case {
        label,
        family: "claude",
        model: "claude-sonnet-4-5-20250929",
        path: MESSAGES,
        request: ask(stream),
        reply,
        expect,
    }
}

fn message(usage: Value) -> Reply {
    Reply::Json(
        200,
        json!({"id":"msg","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929",
            "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","stop_sequence":null,"usage":usage})
        .to_string(),
    )
}

fn message_stream(start: Value, delta: Value) -> Reply {
    sse(&[
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":null,"stop_sequence":null,"usage":start}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":delta}),
        json!({"type":"message_stop"}),
    ])
}

#[test]
fn anthropic_billing_dimensions_reach_the_record() {
    let tools = json!({"web_search_requests":2,"web_fetch_requests":4});
    let merged = |label, start: Value, delta: Value, tier: Value, dimensions: Value| {
        let expect = vec![("/response_service_tier", tier), ("/dimensions", dimensions)];
        claude(label, message_stream(start, delta), true, expect)
    };
    check(vec![
        claude(
            "buffered",
            message(
                json!({"input_tokens":5,"output_tokens":2,"service_tier":"standard","speed":"fast","inference_geo":"us","server_tool_use":{"web_search_requests":2,"web_fetch_requests":0}}),
            ),
            false,
            vec![
                ("/response_service_tier", json!("standard")),
                (
                    "/dimensions",
                    json!({"speed":"fast","inference_geo":"us","web_search_requests":2,"web_fetch_requests":0}),
                ),
            ],
        ),
        claude(
            "malformed stays absent",
            message(
                json!({"input_tokens":5,"output_tokens":2,"server_tool_use":{"web_search_requests":-1,"web_fetch_requests":1.5},"speed":42,"service_tier":7}),
            ),
            false,
            vec![
                ("/tokens/input_tokens", json!(5)),
                ("/tokens/output_tokens", json!(2)),
                ("/dimensions", Value::Null),
                ("/response_service_tier", Value::Null),
            ],
        ),
        merged(
            "delta replaces tool counters",
            json!({"input_tokens":5,"output_tokens":1,"service_tier":"priority","speed":"fast","server_tool_use":{"web_search_requests":0,"web_fetch_requests":4}}),
            json!({"output_tokens":4,"server_tool_use":{"web_search_requests":3}}),
            json!("priority"),
            json!({"speed":"fast","web_search_requests":3}),
        ),
        merged(
            "dimensions without tokens",
            json!({"input_tokens":0,"output_tokens":0,"service_tier":"priority","speed":"fast"}),
            json!({"output_tokens":4,"server_tool_use":{"web_search_requests":3}}),
            json!("priority"),
            json!({"speed":"fast","web_search_requests":3}),
        ),
        merged(
            "empty delta tool object",
            json!({"input_tokens":5,"output_tokens":1,"server_tool_use":tools}),
            json!({"output_tokens":4,"server_tool_use":{}}),
            Value::Null,
            Value::Null,
        ),
        merged(
            "null delta tool object",
            json!({"input_tokens":5,"output_tokens":1,"server_tool_use":tools}),
            json!({"output_tokens":4,"server_tool_use":null}),
            Value::Null,
            tools.clone(),
        ),
    ]);
}

fn chat_completion(usage: Value) -> Reply {
    Reply::Json(
        200,
        json!({"id":"c","object":"chat.completion","created":1,"model":"up-model",
            "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":usage})
        .to_string(),
    )
}

fn openai(label: &'static str, path: &'static str, reply: Reply, expect: Vec<(&'static str, Value)>) -> Case {
    let request = if path == CHAT {
        ask(false)
    } else {
        json!({"model":"pub","input":"hi"})
    };
    Case {
        label,
        family: "openai-compatibility",
        model: "up-model",
        path,
        request,
        reply,
        expect,
    }
}

#[test]
fn chat_and_compact_usage_details_reach_the_record() {
    let compact = json!({"id":"r","object":"response.compaction","output":[],"usage":{"input_tokens":53,"output_tokens":18,"total_tokens":71,
        "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":7,"cache_write_tokens_details":{"ttl_30m_tokens":3,"ttl_12h_tokens":4}}}});
    check(vec![
        openai(
            "modality and prediction details",
            CHAT,
            chat_completion(json!({"prompt_tokens":10,"completion_tokens":8,"total_tokens":18,
                "prompt_tokens_details":{"cached_tokens":0,"audio_tokens":2,"text_tokens":5},
                "completion_tokens_details":{"reasoning_tokens":1,"audio_tokens":4,"accepted_prediction_tokens":6,"rejected_prediction_tokens":0}})),
            vec![(
                "/dimensions",
                json!({"input_audio_tokens":2,"input_text_tokens":5,"output_audio_tokens":4,"accepted_prediction_tokens":6,"rejected_prediction_tokens":0}),
            )],
        ),
        openai(
            "no details, no dimensions",
            CHAT,
            chat_completion(json!({"prompt_tokens":10,"completion_tokens":8,"total_tokens":18})),
            vec![
                ("/dimensions", Value::Null),
                ("/tokens/cache_creation_30m_tokens", Value::Null),
                ("/tokens/total_tokens", json!(18)),
            ],
        ),
        openai(
            "another provider's fields are not dimensions",
            CHAT,
            chat_completion(
                json!({"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,"speed":"fast","server_tool_use":{"web_search_requests":1}}),
            ),
            vec![("/dimensions", Value::Null)],
        ),
        openai(
            "compact cache write ttls",
            "/v1/responses/compact",
            Reply::Json(200, compact.to_string()),
            vec![
                ("/tokens/cache_creation_tokens", json!(7)),
                ("/tokens/cache_creation_30m_tokens", json!(3)),
                ("/tokens/cache_creation_12h_tokens", json!(4)),
            ],
        ),
    ]);
}

/// A Responses upstream (Codex, xAI, Meta), which streams whatever the client asked.
fn responses(
    label: &'static str,
    family: &'static str,
    model: &'static str,
    stream: bool,
    extra: &Value,
    expect: Vec<(&'static str, Value)>,
) -> Case {
    let mut usage = json!({"input_tokens":12,"input_tokens_details":{"cached_tokens":0},"output_tokens":3,
        "output_tokens_details":{"reasoning_tokens":0},"total_tokens":15});
    usage
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let response = json!({"id":"r","object":"response","created_at":1,"model":model,"status":"completed",
        "output":[{"id":"msg","type":"message","role":"assistant","content":[{"type":"output_text","text":"ok","annotations":[]}]}],"usage":usage});
    Case {
        label,
        family,
        model,
        path: RESPONSES,
        request: json!({"model":"pub","input":"hi","stream":stream}),
        reply: sse(&[json!({"type":"response.completed","sequence_number":0,"response":response})]),
        expect,
    }
}

#[test]
fn responses_billed_units_reach_the_record() {
    let ticks = json!({"cost_in_usd_ticks":158100000,"cost_in_nano_usd":15810000,"num_server_side_tools_used":1,
        "server_side_tool_usage_details":{"x_posts_fetched":7}});
    let billed = json!({"cost_in_usd_ticks":158100000,"cost_in_nano_usd":15810000,"num_server_side_tools_used":1,"x_posts_fetched":7});
    let images = json!({"images_processed":1,"video_frames_processed":0});
    let mut cases = Vec::new();
    for stream in [false, true] {
        cases.push(responses(
            "xai cost ticks",
            "xai",
            "grok-4",
            stream,
            &ticks,
            vec![("/dimensions", billed.clone()), ("/tokens/total_tokens", json!(15))],
        ));
        cases.push(responses(
            "codex rollout budget",
            "codex",
            "gpt-5.5",
            stream,
            &json!({"codex_rollout_budget_units":2.5}),
            vec![("/dimensions", json!({"codex_rollout_budget_units":2.5}))],
        ));
        cases.push(responses(
            "meta segmentation",
            "meta",
            "muse-spark",
            stream,
            &images,
            vec![("/dimensions", images.clone())],
        ));
    }
    cases.push(responses(
        "malformed billed units stay absent",
        "xai",
        "grok-4",
        false,
        &json!({"cost_in_usd_ticks":"12","cost_in_nano_usd":1.5,"server_side_tool_usage_details":null}),
        vec![("/dimensions", Value::Null), ("/tokens/total_tokens", json!(15))],
    ));
    check(cases);
}

#[test]
fn gemini_tool_use_prompt_and_tier_reach_the_record() {
    let answer = |usage: Value| json!({"candidates":[{"content":{"role":"model","parts":[{"text":"a"}]},"finishReason":"STOP","index":0}],"usageMetadata":usage});
    let gemini = |label, stream, reply, expect| Case {
        label,
        family: "gemini",
        model: "gemini-2.5-pro",
        path: CHAT,
        request: ask(stream),
        reply,
        expect,
    };
    check(vec![
        gemini(
            "buffered",
            false,
            Reply::Json(
                200,
                answer(json!({"promptTokenCount":100,"toolUsePromptTokenCount":20,"candidatesTokenCount":10,"thoughtsTokenCount":5,"totalTokenCount":135,"serviceTier":"flex"}))
                    .to_string(),
            ),
            vec![
                ("/tokens/input_tokens", json!(120)),
                ("/tokens/output_tokens", json!(15)),
                ("/tokens/total_tokens", json!(135)),
                ("/response_service_tier", json!("flex")),
            ],
        ),
        gemini(
            "tier before the counts in a stream",
            true,
            sse(&[
                json!({"usageMetadata":{"serviceTier":"priority"}}),
                answer(json!({"promptTokenCount":3,"candidatesTokenCount":1,"totalTokenCount":4})),
            ]),
            vec![
                ("/tokens/total_tokens", json!(4)),
                ("/response_service_tier", json!("priority")),
            ],
        ),
    ]);
}

/// The privileged record keeps the facts of the request and the response that the old
/// generation exported beside the token counts.
#[test]
fn record_keeps_request_and_response_facts() {
    let mock = Mock::start(vec![Reply::Sse {
        events: vec![
            mock::chunk("Hel", false),
            mock::chunk("lo", true),
            mock::usage_chunk(5, 2, 7),
            "[DONE]".into(),
        ],
        hold_before: Some(0),
        truncate: false,
    }]);
    let service = start("openai-compatibility", "up-model", &mock, "");
    let body = json!({"model":"pub","stream":true,"reasoning_effort":"high","service_tier":"priority",
        "messages":[{"role":"system","content":"be brief"},{"role":"user","content":"hi"}]})
    .to_string();
    let port = service.port;
    let client = std::thread::spawn(move || {
        let extra = [("User-Agent", "par-client/1"), ("X-Forwarded-For", "203.0.113.9")];
        http::post_to(port, CHAT, Some(CLIENT_KEY), &extra, &body)
    });
    mock.wait_for_requests(1);
    std::thread::sleep(Duration::from_millis(50));
    mock.release();
    let reply = client.join().unwrap();
    assert_eq!(reply.status, 200, "{}", reply.body);
    let records = usage_records(&service);
    assert_eq!(records.len(), 1);
    let record = &records[0];
    let mut failures = Vec::new();
    for (name, want) in [
        ("user_agent", json!("par-client/1")),
        ("x_forwarded_for", json!("203.0.113.9")),
        ("endpoint", json!("POST /v1/chat/completions")),
        ("provider", json!("openai-compatible-up")),
        ("executor_type", json!("OpenAICompatExecutor")),
        ("auth_type", json!("apikey")),
        ("source", json!(UPSTREAM_KEY)),
        ("public_route", json!("pub")),
        ("model", json!("up-model")),
        ("stream", json!(true)),
        ("generate", json!(true)),
        ("client_ip", json!("127.0.0.1")),
        ("resolved_client_ip", json!("127.0.0.1")),
        ("reasoning_effort", json!("high")),
        ("service_tier", json!("priority")),
    ] {
        if record[name] != want {
            failures.push(format!("{name} differs"));
        }
    }
    if record.get("alias").is_some() {
        failures.push("alias is present".to_owned());
    }
    if record["ttft_ms"].as_i64().unwrap_or(0) < 1 {
        failures.push("ttft_ms differs".to_owned());
    }
    // Chat Completions has no prompt prefix, and only Claude and Codex time the upstream
    // (`claude_record_keeps_upstream_timings_and_prompt_prefix`).
    if record.get("prompt_prefix_hash").is_some() {
        failures.push("prompt_prefix_hash differs".to_owned());
    }
    let timings = &record["timings"];
    if !timings["client_body_received_ms"].is_i64() || timings.get("upstream_headers_ms").is_some() {
        failures.push("timings differs".to_owned());
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn claude_cache_telemetry_setting_adds_the_observation() {
    let mock = Mock::start(vec![message(json!({"input_tokens":5,"output_tokens":2}))]);
    let service = start(
        "claude",
        "claude-sonnet-4-5-20250929",
        &mock,
        ", claude-cache-telemetry: true",
    );
    let reply = http::post_to(service.port, MESSAGES, Some(CLIENT_KEY), &[], &ask(false).to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    let records = usage_records(&service);
    assert_eq!(records.len(), 1);
    assert!(records[0]["claude_cache"].is_object(), "claude_cache differs");
    assert!(records[0]["claude_cache"]["request_start_unix_ms"].is_i64());
    // The observation changes nothing about the charge.
    service.wait_remaining(1_000_000_000 - 7);
}

/// The upstream stages come from the executors that time their exchange, Claude's among
/// them; the prompt prefix from formats that keep the system prompt apart.
#[test]
fn claude_record_keeps_upstream_timings_and_prompt_prefix() {
    let mock = Mock::start(vec![message(json!({"input_tokens":5,"output_tokens":2}))]);
    let service = start("claude", "claude-sonnet-4-5-20250929", &mock, "");
    let mut request = ask(false);
    request["system"] = json!("be brief");
    let reply = http::post_to(service.port, MESSAGES, Some(CLIENT_KEY), &[], &request.to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    let record = &usage_records(&service)[0];
    assert!(record["timings"]["upstream_headers_ms"].is_i64(), "{record}");
    assert!(record["timings"]["client_body_received_ms"].is_i64(), "{record}");
    assert!(record["client_request_bytes"].is_i64(), "{record}");
    assert_eq!(record["prompt_prefix_hash"].as_str().map_or(0, str::len), 16);
    assert!(record.get("claude_cache").is_none(), "off by default: {record}");
}

#[test]
fn a_substituted_upstream_model_is_warned_about() {
    // The mock answers as `up-model` whatever model it was asked for.
    let mock = Mock::start(vec![mock::completion(7)]);
    let service = start("openai-compatibility", "requested-model", &mock, "");
    let reply = http::post_to(service.port, CHAT, Some(CLIENT_KEY), &[], &ask(false).to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(usage_records(&service)[0]["response_model"], "up-model");
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while !service.log().contains("upstream served model") {
        assert!(std::time::Instant::now() < deadline, "{}", service.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A later usage snapshot replaces the earlier one in both the record and the charge.
#[test]
fn the_last_usage_snapshot_is_recorded_and_charged_once() {
    let mock = Mock::start(vec![Reply::Sse {
        events: vec![
            mock::chunk("Hel", false),
            mock::usage_chunk(10, 5, 15),
            mock::chunk("lo", true),
            mock::usage_chunk(10, 20, 30),
            "[DONE]".into(),
        ],
        hold_before: None,
        truncate: false,
    }]);
    let service = start("openai-compatibility", "up-model", &mock, "");
    let reply = http::post_to(service.port, CHAT, Some(CLIENT_KEY), &[], &ask(true).to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    service.wait_remaining(1_000_000_000 - 30);
    let records = usage_records(&service);
    assert_eq!(records.len(), 1);
    let tokens = &records[0]["tokens"];
    assert_eq!(
        (
            &tokens["input_tokens"],
            &tokens["output_tokens"],
            &tokens["total_tokens"]
        ),
        (&json!(10), &json!(20), &json!(30))
    );
}

/// The privileged export names a configured client key and says it is one of its own.
#[test]
fn a_configured_client_key_is_exported_as_native() {
    let mock = Mock::start(vec![mock::completion(7)]);
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{usage: {{usage-statistics-enabled: true}}}}\naccess: {{api-keys: [{LEGACY_KEY}]}}\napi-keys:\n  openai-compatibility:\n    - name: up\n      base-url: {}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: up-model, alias: pub}}]\n",
            mock.base_url()
        )
    });
    service.start();
    let reply = http::post_to(service.port, CHAT, Some(LEGACY_KEY), &[], &ask(false).to_string());
    assert_eq!(reply.status, 200, "{}", reply.body);
    let records = usage_records(&service);
    assert_eq!(records.len(), 1);
    assert!(records[0]["api_key"] == "key-1", "api_key differs");
    assert!(records[0]["is_native_key"] == true, "is_native_key differs");
    assert!(
        records[0]["access_provider"] == "config-inline",
        "access_provider differs"
    );
}
