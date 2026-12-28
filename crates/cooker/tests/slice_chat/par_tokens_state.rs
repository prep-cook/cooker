//! Responses continuation behaviours through the shipped listener, with a loopback
//! upstream. Expiry and eviction are covered by `ck-server`'s `responses_state` tests.

use std::io::{Read, Write};
use std::net::TcpStream;

use serde_json::{Value, json};

use super::mock::{self, Mock, Reply};
use super::service::Service;
use super::{CLIENT_KEY, UPSTREAM_KEY, WAIT, http};

const RESPONSES: &str = "/v1/responses";
const SIGNATURE: &str = "EqQBCkYIBRgCKkBqZHVtbXlzaWduYXR1cmUxMjM0NTY3ODkwYWJjZGVmEgxkdW1teQ==";

fn start(family: &str, model: &str, mock: &Mock, keys: &str) -> Service {
    let base = match family {
        "claude" => mock.base_url().trim_end_matches("/v1").to_owned(),
        _ => mock.base_url(),
    };
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  {family}:\n    - name: up\n      base-url: {base}\n      keys: {keys}\n      models: [{{name: {model}, alias: pub}}]\n",
        )
    });
    service.limit(CLIENT_KEY, 1_000_000_000);
    service.start();
    service
}

/// A Claude message stream: a signed thinking block when `signature` is given, then `text`.
fn claude(signature: Option<&str>, text: &str) -> Reply {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant",
        "model":"claude-sonnet-4-5-20250929","content":[],"stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":5,"output_tokens":1}}}),
    ];
    let mut index = 0;
    if let Some(signature) = signature {
        events.extend([
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"private-thought"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":signature}}),
            json!({"type":"content_block_stop","index":0}),
        ]);
        index = 1;
    }
    events.extend([
        json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":index}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]);
    Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: None,
        truncate: false,
    }
}

fn post(service: &Service, body: &Value) -> http::Response {
    let mut body = body.clone();
    body["max_output_tokens"] = json!(2048);
    http::post_to(service.port, RESPONSES, Some(CLIENT_KEY), &[], &body.to_string())
}

/// The response objects a reply shows: each streamed event's, or the buffered body itself.
fn responses(reply: &http::Response, stream: bool) -> Vec<Value> {
    if !stream {
        return vec![reply.json()];
    }
    reply
        .body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .filter_map(|mut event| event.as_object_mut().unwrap().remove("response"))
        .collect()
}

/// Continues a signed turn whose second request is first answered 429, so both credentials are
/// tried. Returns the signing request, the continuation's two attempts and the service.
fn continue_on_another_credential(background: bool) -> (Vec<mock::Seen>, Service) {
    let limited = r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow"}}"#;
    let mock = Mock::start(vec![
        claude(Some(SIGNATURE), "signed"),
        Reply::Json(429, limited.into()),
        claude(None, "again"),
    ]);
    let keys = "[{api-key: sk-par-a}, {api-key: sk-par-b}]";
    let service = start("claude", "claude-sonnet-4-5-20250929", &mock, keys);
    let first = post(
        &service,
        &json!({"model":"pub","input":"hi","stream":true,"reasoning":{"effort":"low"}}),
    );
    assert_eq!(first.status, 200, "{}", first.body);
    let id = responses(&first, true)[0]["id"].clone();
    let mut body = json!({"model":"pub","input":"more","previous_response_id":id,"stream":true,
        "reasoning":{"effort":"low"}});
    if background {
        body["background"] = json!(true);
    }
    let second = post(&service, &body);
    assert_eq!(second.status, 200, "background {background}: {}", second.body);
    assert!(second.body.contains("again"), "{}", second.body);
    let seen = mock.seen();
    assert_eq!(seen.len(), 3);
    (seen, service)
}

#[test]
fn another_credential_continues_without_foreign_reasoning() {
    for background in [false, true] {
        let (seen, _service) = continue_on_another_credential(background);
        let (signer, attempts) = (seen[0].auth.as_deref(), &seen[1..]);
        let mut used: Vec<_> = attempts.iter().map(|a| a.auth.as_deref()).collect();
        used.sort_unstable();
        assert_eq!(
            used,
            [Some("Bearer sk-par-a"), Some("Bearer sk-par-b")],
            "background {background}"
        );
        for attempt in attempts {
            assert!(attempt.body.contains("signed"), "{}", attempt.body);
            assert!(!attempt.body.contains("\"background\""), "{}", attempt.body);
        }
        // Only the credential that signed the reasoning receives it.
        for attempt in attempts {
            assert_eq!(
                attempt.body.contains(SIGNATURE),
                attempt.auth.as_deref() == signer,
                "background {background}: signed by {signer:?}, {attempt:?}"
            );
        }
    }
}

#[test]
fn withheld_reasoning_is_logged() {
    let (_, mut service) = continue_on_another_credential(false);
    assert!(service.terminate().success());
    let log = service.log();
    assert_eq!(
        log.matches("reasoning from another account withheld").count(),
        1,
        "{log}"
    );
}

/// The client writes the text in the parentheses after the model name. An entry without a
/// `models` list takes the whole name as the upstream's.
#[test]
fn the_run_log_names_the_models_without_the_clients_suffix() {
    let model = "claude-sonnet-4-5-20250929";
    for (family, models, asked, target) in [
        (
            "openai-compatibility",
            "      models: [{name: up-model, alias: fast}]\n",
            "fast",
            "up-model",
        ),
        ("claude", "", model, model),
    ] {
        let mock = Mock::start(vec![match family {
            "claude" => claude(None, "Hel"),
            _ => mock::sse(Some(7)),
        }]);
        let base = mock.base_url();
        let base = if family == "claude" {
            base.trim_end_matches("/v1")
        } else {
            &base
        };
        let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
            format!(
                "server: {{host: 127.0.0.1, port: {port}}}\naccess: {{api-keys: [{CLIENT_KEY}]}}\napi-keys:\n  {family}:\n    - name: up\n      base-url: {base}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n{models}",
            )
        });
        service.limit(CLIENT_KEY, 1_000);
        service.start();
        let body = json!({"model":format!("{asked}(planted-text)"),"stream":true,"max_tokens":64,
            "messages":[{"role":"user","content":"hi"}]});
        let reply = service.post(CLIENT_KEY, &body.to_string());
        assert_eq!(reply.status, 200, "{}", reply.body);
        assert!(service.terminate().success());
        let log = service.log();
        assert!(!log.contains("planted-text"), "{log}");
        assert!(log.contains(&format!("route={asked} attempt=1")), "{log}");
        assert!(log.contains(&format!("/{target} status=200")), "{log}");
    }
}

/// The earlier version dropped `background` from every rebuilt request, `false` included.
#[test]
fn an_explicit_background_false_is_served() {
    let chat = mock::completion(7);
    let mut failures = Vec::new();
    for (family, script) in [
        ("claude", vec![claude(None, "hello")]),
        ("openai-compatibility", vec![Reply::Json(404, String::new()), chat]),
    ] {
        let mock = Mock::start(script);
        let keys = format!("[{{api-key: {UPSTREAM_KEY}}}]");
        let service = start(family, "claude-sonnet-4-5-20250929", &mock, &keys);
        let reply = post(&service, &json!({"model":"pub","input":"hi","background":false}));
        if reply.status != 200 {
            failures.push(format!("{family}: {} {}", reply.status, reply.body));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn completed_turns_keep_request_fields_and_are_available_for_continuation() {
    let defaults = json!({"instructions":null,"metadata":null,"temperature":1.0,"top_p":1.0});
    let given = json!({"instructions":"Be brief","metadata":{"tag":"one"},"temperature":0.25,"top_p":0.8});
    for (fields, expected) in [(json!({}), &defaults), (given.clone(), &given)] {
        for stream in [false, true] {
            let mock = Mock::start(vec![claude(None, "hello"), claude(None, "more")]);
            let keys = format!("[{{api-key: {UPSTREAM_KEY}}}]");
            let service = start("claude", "claude-sonnet-4-5-20250929", &mock, &keys);
            let mut body = json!({"model":"pub","input":"hi","stream":stream});
            body.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            let reply = post(&service, &body);
            assert_eq!(reply.status, 200, "{}", reply.body);
            let shown = responses(&reply, stream);
            assert!(!shown.is_empty(), "{}", reply.body);
            for response in &shown {
                for (name, value) in expected.as_object().unwrap() {
                    assert_eq!(response.get(name), Some(value), "stream {stream} {name}: {response}");
                }
            }
            let next = post(
                &service,
                &json!({"model":"pub","input":"more","previous_response_id":shown[0]["id"]}),
            );
            assert_eq!(next.status, 200, "{}", next.body);
            let sent: Value = serde_json::from_str(&mock.seen()[1].body).unwrap();
            assert_eq!(sent["messages"].as_array().unwrap().len(), 3, "{sent}");
        }
    }
}

/// Writes one request and reads up to the end of the reply head; the body stays unread.
fn open(service: &Service, request: &str, extra: &str, body: &str) -> (TcpStream, String, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        stream,
        "{request} HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {CLIENT_KEY}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut raw = Vec::new();
    loop {
        if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = raw.split_off(end + 4);
            let head = String::from_utf8(raw).unwrap();
            assert!(head.starts_with("HTTP/1.1 200"), "{head}");
            return (stream, head, rest);
        }
        read_more(&mut stream, &mut raw);
    }
}

fn read_more(stream: &mut TcpStream, raw: &mut Vec<u8>) {
    let mut buffer = [0; 4096];
    let read = stream.read(&mut buffer).unwrap();
    assert!(read > 0, "the reply ended early: {}", String::from_utf8_lossy(raw));
    raw.extend_from_slice(&buffer[..read]);
}

/// Reads until the `response.completed` event has arrived whole and returns its response id.
fn completed_id(stream: &mut TcpStream, mut raw: Vec<u8>) -> String {
    loop {
        let text = String::from_utf8(http::dechunk_partial(&raw)).unwrap();
        let done = text
            .split_inclusive("\n\n")
            .filter(|frame| frame.ends_with("\n\n"))
            .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["type"] == "response.completed");
        if let Some(event) = done {
            return event["response"]["id"].as_str().unwrap().to_owned();
        }
        read_more(stream, &mut raw);
    }
}

/// A live and a resumed reader each continue the turn as soon as they read its completion,
/// with the rest of their reply still unread. This cannot hold publication back, so it only
/// catches completion shown before publication when the continuation wins that race.
#[test]
fn a_turn_shown_completed_is_at_once_continuable() {
    for round in 0..20 {
        let mut held = claude(None, "hello");
        if let Reply::Sse {
            events, hold_before, ..
        } = &mut held
        {
            *hold_before = Some(events.len() - 2); // before `message_delta`
        }
        let mock = Mock::start(vec![held, claude(None, "more"), claude(None, "more")]);
        let keys = format!("[{{api-key: {UPSTREAM_KEY}}}]");
        let service = start("claude", "claude-sonnet-4-5-20250929", &mock, &keys);
        let body = json!({"model":"pub","input":"hi","stream":true,"max_output_tokens":2048}).to_string();
        let (live, head, live_rest) = open(
            &service,
            "POST /v1/responses",
            "Content-Type: application/json\r\nX-Ck-Stream-Cursor: v1.e.0\r\n",
            &body,
        );
        let id = http::header(&head, "x-ck-stream-id").expect("a stream id");
        let extra = format!("x-ck-stream-id: {id}\r\n");
        let (resumed, _, resumed_rest) = open(&service, "GET /v1/streams?after=v1.e.0", &extra, "");
        mock.release();
        std::thread::scope(|scope| {
            for (reader, mut stream, rest) in [("live", live, live_rest), ("resumed", resumed, resumed_rest)] {
                let service = &service;
                scope.spawn(move || {
                    let id = completed_id(&mut stream, rest);
                    let next = post(
                        service,
                        &json!({"model":"pub","input":"more","previous_response_id":id}),
                    );
                    assert_eq!(next.status, 200, "round {round} {reader}: {}", next.body);
                    assert!(next.body.contains("more"), "round {round} {reader}: {}", next.body);
                });
            }
        });
    }
}

#[test]
fn a_history_over_the_metadata_quota_is_refused() {
    let mock = Mock::start((0..12).map(|_| claude(None, "ok")).collect());
    let keys = format!("[{{api-key: {UPSTREAM_KEY}}}]");
    let service = start("claude", "claude-sonnet-4-5-20250929", &mock, &keys);
    let input: Vec<Value> = (0..3000)
        .map(|i| json!({"role":"user","content":format!("m{i}")}))
        .collect();
    let mut body = json!({"model":"pub","input":input});
    for round in 0..12 {
        let reply = post(&service, &body);
        if reply.status != 200 {
            assert_eq!(reply.status, 503, "round {round}: {}", reply.body);
            assert_eq!(
                reply.json()["error"]["code"],
                "stream.storage_exhausted",
                "{}",
                reply.body
            );
            assert!(http::header(&reply.head, "retry-after").is_none(), "{}", reply.head);
            assert!(round > 0, "the first turn fits: {}", reply.body);
            assert_eq!(mock.seen().len(), round, "refused before dispatch");
            return;
        }
        body["previous_response_id"] = reply.json()["id"].clone();
    }
    panic!("the history never outgrew the quota");
}
