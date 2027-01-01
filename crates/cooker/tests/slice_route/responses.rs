//! Public Responses lifecycle on the cooker router and one quota settlement path.
use super::*;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::Instant;

const FIRST: &str = r#"{"model":"fast","input":"first"}"#;
const MANAGEMENT_KEY: &str = "dummy-responses-management";
const CHAT: &str = r#"{"id":"upstream-private","model":"model-a","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

fn post(s: &Service, body: &str) -> Response {
    http::post_to(s.port, RESPONSES_PATH, Some(CLIENT_KEY), &[], body)
}

fn resource(s: &Service, method: &str, id: &str, key: &str) -> Response {
    resource_with_header(s, method, id, "Authorization", &format!("Bearer {key}"))
}

fn resource_with_header(s: &Service, method: &str, id: &str, header: &str, value: &str) -> Response {
    request_with_header(s, method, &format!("/v1/responses/{id}"), header, value)
}

fn request_with_header(s: &Service, method: &str, path: &str, header: &str, value: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    write!(stream, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{header}: {value}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", s.port).unwrap();
    let (head, body) = http::read_message(&mut stream).unwrap();
    http::parse(head, body)
}

fn start(mock: &Mock) -> Service {
    start_with(&upstreams(&[up_a(mock)]))
}

fn start_with(upstream: &str) -> Service {
    start_with_responses(upstream, "responses: {native-continuation-exclude: ['*']}\n")
}

fn start_with_responses(upstream: &str, policy: &str) -> Service {
    start_with_response_logs(upstream, policy, false)
}

fn start_with_response_logs(upstream: &str, policy: &str, request_log: bool) -> Service {
    let mut service = Service::with_config_in(std::path::Path::new("/var/tmp"), |port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: {MANAGEMENT_KEY}}}\nobservability: {{logs: {{request-log: {request_log}}}, usage: {{usage-statistics-enabled: true}}}}\naccess:\n  api-keys: [{CLIENT_KEY}, {OTHER_KEY}]\n{policy}{upstream}",
        )
    });
    service.limit(CLIENT_KEY, 100);
    service.limit(OTHER_KEY, 10);
    service.start();
    service
}

#[path = "responses/background_stream.rs"]
mod background_stream;
#[path = "responses/operations.rs"]
mod operations;

#[test]
fn responses_history_is_published_and_deleted_under_its_owner() {
    let mock = Mock::start(vec![Reply::Json(200, NATIVE.into()), Reply::Json(200, NATIVE.into())]);
    let service = start(&mock);
    let first = post(&service, FIRST);
    assert_eq!(first.status, 200, "{}", first.body);
    let first: serde_json::Value = serde_json::from_str(&first.body).unwrap();
    let id = first["id"].as_str().unwrap();
    assert!(id.starts_with("resp_") && id.len() == 37, "{id}");
    assert_eq!(resource(&service, "GET", id, CLIENT_KEY).status, 200);
    assert_eq!(
        resource_with_header(&service, "GET", id, "X-Api-Key", CLIENT_KEY).status,
        200
    );
    for (query, parameter) in [("stream=true", "stream"), ("starting_after=3", "starting_after")] {
        let refused = resource(&service, "GET", &format!("{id}?{query}"), CLIENT_KEY);
        assert_eq!(refused.status, 400, "{query}: {}", refused.body);
        assert_eq!(refused.json()["error"]["param"], parameter, "{query}");
    }
    let buffered = format!("{id}?stream=false");
    assert_eq!(resource(&service, "GET", &buffered, CLIENT_KEY).status, 200);
    assert_eq!(
        resource(&service, "POST", &format!("{id}/cancel"), CLIENT_KEY).status,
        400
    );
    let denied = resource(&service, "GET", id, OTHER_KEY);
    assert_eq!(denied.status, 404);
    assert_eq!(denied.body, resource(&service, "GET", "unknown", CLIENT_KEY).body);
    let next = serde_json::json!({"model":"fast","input":"second","previous_response_id":id}).to_string();
    let foreign = http::post_to(service.port, "/v1/responses", Some(OTHER_KEY), &[], &next);
    assert_eq!(foreign.status, 400);
    assert!(foreign.body.contains("previous_response_not_found"));
    assert_eq!(mock.seen().len(), 1);
    let second = post(&service, &next);
    assert_eq!(second.status, 200);
    assert_eq!(second.json()["previous_response_id"], id);
    let seen = mock.seen();
    assert_eq!(seen.len(), 2);
    let history = upstream_body(&seen[1]);
    let messages = history["input"].to_string();
    for value in ["first", "answer", "second"] {
        assert!(messages.contains(value), "missing {value} in {messages}");
    }
    assert_eq!(resource(&service, "DELETE", id, CLIENT_KEY).status, 200);
    let refused = post(&service, &next);
    assert_eq!(refused.status, 400);
    assert!(refused.body.contains("previous_response_not_found"), "{}", refused.body);
    assert_eq!(mock.seen().len(), 2);
    service.wait_remaining(90);
    assert_eq!(service.remaining_of(OTHER_KEY), 10);
}

fn wait_for_dispatch(mock: &Mock, action: &str) {
    let deadline = Instant::now() + WAIT;
    while mock.seen().is_empty() {
        assert!(Instant::now() < deadline, "{action}: no dispatch");
        thread::sleep(Duration::from_millis(10));
    }
}

/// Another key gets, for this turn, exactly the answer an unknown turn gets.
fn assert_foreign_key_sees_nothing(service: &Service, action: &str, id: &str) {
    let cancel = format!("{id}/cancel");
    for (method, path) in [("GET", id), ("DELETE", id), ("POST", cancel.as_str())] {
        let foreign = resource(service, method, path, OTHER_KEY);
        let missing = if method == "POST" {
            "resp_00000000000000000000000000000000/cancel"
        } else {
            "resp_00000000000000000000000000000000"
        };
        let unknown = resource(service, method, missing, CLIENT_KEY);
        assert_eq!(foreign.status, 404, "{action}/{method}");
        assert_eq!(foreign.body, unknown.body);
    }
}

/// Polls until the turn leaves `in_progress`, then checks the published resource.
fn assert_published_status(service: &Service, action: &str, id: &str, final_status: &str) {
    let deadline = Instant::now() + WAIT;
    loop {
        let observed = resource(service, "GET", id, CLIENT_KEY);
        assert_eq!(observed.status, 200, "{action}: {}", observed.body);
        let observed: Value = serde_json::from_str(&observed.body).unwrap();
        if observed["status"] != "in_progress" {
            assert_eq!(observed["status"], final_status, "{action}: {observed}");
            assert_eq!(observed["id"], id);
            assert_eq!(observed["background"], true);
            break;
        }
        assert!(Instant::now() < deadline, "{action}: {observed}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn background_turns_publish_cancel_or_delete_once() {
    for (action, final_status, charge) in [
        ("complete", "completed", 5),
        ("fail", "failed", 0),
        ("cancel", "cancelled", 0),
        ("delete", "", 0),
    ] {
        let reply = if action == "fail" {
            Reply::HeldJson(400, r#"{"error":{"message":"mock refusal"}}"#.into())
        } else {
            Reply::HeldJson(200, NATIVE.into())
        };
        let mock = Mock::start(vec![reply]);
        let mut service = start(&mock);
        let queued = post(&service, r#"{"model":"fast","input":"held","background":true}"#);
        assert_eq!(queued.status, 200, "{action}: {}", queued.body);
        let queued: Value = serde_json::from_str(&queued.body).unwrap();
        assert_eq!(queued["status"], "queued");
        assert_eq!(queued["background"], true);
        let id = queued["id"].as_str().unwrap();
        wait_for_dispatch(&mock, action);
        let running = resource(&service, "GET", id, CLIENT_KEY);
        assert_eq!(
            serde_json::from_str::<Value>(&running.body).unwrap()["status"],
            "in_progress"
        );
        let cancel = format!("{id}/cancel");
        assert_foreign_key_sees_nothing(&service, action, id);
        match action {
            "cancel" => {
                for _ in 0..2 {
                    let cancelled = resource(&service, "POST", &cancel, CLIENT_KEY);
                    assert_eq!(cancelled.status, 200);
                    assert_eq!(
                        serde_json::from_str::<Value>(&cancelled.body).unwrap()["status"],
                        "cancelled"
                    );
                }
            }
            "delete" => assert_eq!(resource(&service, "DELETE", id, CLIENT_KEY).status, 200),
            _ => {}
        }
        mock.release();
        let lines = attempts(&service, 1);
        assert_eq!(lines.len(), 1, "{action}: {lines:?}");
        assert_eq!(number(&lines[0], "charged"), charge);
        if action == "delete" {
            assert_eq!(resource(&service, "GET", id, CLIENT_KEY).status, 404);
        } else {
            assert_published_status(&service, action, id, final_status);
        }
        assert_eq!(service.remaining(), 100 - charge);
        assert!(service.terminate().success(), "{action}: {}", service.log());
        let seen = mock.seen();
        assert_eq!(seen.len(), 1, "{action}: duplicate dispatch");
        assert_eq!(seen[0].path, RESPONSES_PATH);
        assert!(upstream_body(&seen[0]).get("background").is_none());
    }
}

#[test]
fn an_unstored_turn_and_an_unknown_turn_are_indistinguishable() {
    let mock = Mock::start(vec![Reply::Json(200, NATIVE.into())]);
    let service = start(&mock);
    let headers = [(super::stream_resume::CURSOR, "v1.b.0")];
    let input = r#"{"model":"fast","input":"first","store":false}"#;
    let response = http::post_to(service.port, RESPONSES_PATH, Some(CLIENT_KEY), &headers, input);
    assert_eq!(response.status, 200, "{}", response.body);
    let id = response.json()["id"].as_str().unwrap().to_owned();
    let stream = header(&response.head, super::stream_resume::STREAM).unwrap();
    let resume = |id| {
        super::stream_resume::get(
            &service,
            "?after=v1.b.0",
            Some(CLIENT_KEY),
            &[(super::stream_resume::STREAM, id)],
        )
    };
    let replay = resume(&stream);
    assert_eq!((replay.status, replay.body), (200, response.body));
    let missed = resume(&id);
    assert_eq!(missed.status, 410);
    assert_eq!(missed.json()["error"]["code"], "stream.gone");
    let mut rejected = Vec::new();
    for previous in [id.as_str(), "resp_00000000000000000000000000000000", "bad-format"] {
        assert_eq!(resource(&service, "GET", previous, CLIENT_KEY).status, 404);
        let request = serde_json::json!({"model":"fast","input":"second","previous_response_id":previous});
        let reply = post(&service, &request.to_string());
        assert_eq!(reply.status, 400, "{}", reply.body);
        assert!(reply.body.contains("previous_response_not_found"), "{}", reply.body);
        rejected.push(reply.body);
    }
    assert!(rejected.windows(2).all(|bodies| bodies[0] == bodies[1]));
    let response = post(
        &service,
        r#"{"model":"fast","input":"first","store":false,"background":true}"#,
    );
    assert_eq!(response.status, 400, "{}", response.body);
    assert_eq!(mock.seen().len(), 1);
    service.wait_remaining(95);
}

#[test]
fn shutdown_cancels_a_held_background_attempt_before_draining() {
    let mock = Mock::start(vec![Reply::HeldJson(200, NATIVE.into())]);
    let mut service = start(&mock);
    let queued = post(&service, r#"{"model":"fast","input":"held","background":true}"#);
    assert_eq!(queued.status, 200);
    let deadline = Instant::now() + WAIT;
    while mock.seen().is_empty() {
        assert!(Instant::now() < deadline, "no dispatch");
        thread::sleep(Duration::from_millis(10));
    }
    let began = Instant::now();
    let status = service.terminate();
    mock.release();
    assert!(status.success(), "{}", service.log());
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "shutdown waited for the upstream"
    );
    assert_eq!(service.saved_remaining(), 100);
    assert_eq!(attempts(&service, 1).len(), 1);
    assert_eq!(mock.seen().len(), 1);
}

#[test]
fn stream_terminal_follows_publication_and_the_only_debit() {
    let mock = Mock::start(vec![native_sse()]);
    let mut service = start(&mock);
    let reply = post(&service, r#"{"model":"fast","input":"stream","stream":true}"#);
    assert_eq!(reply.status, 200, "{}", reply.body);
    let completed = reply
        .body
        .lines()
        .find_map(|line| {
            let event: Value = serde_json::from_str(line.strip_prefix("data: ")?).ok()?;
            (event["type"] == "response.completed").then_some(event)
        })
        .expect(&reply.body);
    assert_eq!(completed["response"]["usage"]["total_tokens"], 7);
    let id = completed["response"]["id"].as_str().unwrap();
    assert_eq!(resource(&service, "GET", id, CLIENT_KEY).status, 200);
    let lines = attempts(&service, 1);
    assert_eq!(lines.len(), 1);
    assert_eq!(number(&lines[0], "charged"), 7);
    let reply = super::management_http::request(
        service.port,
        "POST",
        "/admin/v0/usage/queue/drain?count=10",
        &format!("127.0.0.1:{}", service.port),
        &[("Authorization", &format!("Bearer {MANAGEMENT_KEY}"))],
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    let mut usage: Value = serde_json::from_str(&reply.body).unwrap();
    let usage: Vec<Value> = serde_json::from_value(usage["records"].take()).unwrap();
    assert_eq!(usage.len(), 1, "{usage:?}");
    assert_eq!(usage[0]["tokens"]["total_tokens"], 7);
    assert_eq!(usage[0]["public_route"], "fast");
    assert_eq!(usage[0]["target"], "up-a/model-a");
    assert_eq!(usage[0]["api_key"], "key-1");
    assert_eq!(
        usage[0]["request_id"].as_str(),
        field(&lines[0], "request_id").as_deref(),
    );
    assert_eq!(mock.seen().len(), 1);
    assert_eq!(service.remaining(), 93);
    assert!(service.terminate().success(), "{}", service.log());
}

#[test]
fn accepted_native_protocol_error_preserves_wire_and_debit() {
    let Reply::Sse { mut events, .. } = native_sse() else {
        unreachable!()
    };
    let mut progress: Value = serde_json::from_str(&events[0]).unwrap();
    progress["type"] = json!("response.in_progress");
    progress["response"]["usage"] = json!({"input_tokens":2,"output_tokens":5,"total_tokens":7});
    *events.last_mut().unwrap() = progress.to_string();
    let hold_before = Some(events.len());
    events.push(json!({"type":"error"}).to_string());
    let mock = Mock::start(vec![Reply::Sse {
        events,
        hold_before,
        truncate: false,
    }]);
    let service = start_with_response_logs(
        &upstreams(&[up_a(&mock)]),
        "responses: {native-continuation-exclude: ['*']}\n",
        true,
    );
    let before = service.revision();
    read_content_then_release_error(&service, &mock);
    let seen = mock.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, RESPONSES_PATH);
    service.wait_remaining(93);
    let lines = attempts(&service, 1);
    assert_eq!(service.revision(), before + 1);
    assert_eq!(lines.len(), 1);
    for (name, expected) in [("attempt", 1), ("status", 502), ("usage", 7), ("charged", 7)] {
        assert_eq!(number(&lines[0], name), expected);
    }
    assert_native_protocol_observation(&service);
}

fn read_content_then_release_error(service: &Service, mock: &Mock) {
    let body = r#"{"model":"fast","input":"stream","stream":true}"#;
    let mut socket = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    socket.set_read_timeout(Some(WAIT / 2)).unwrap();
    let head = http::request_head(service.port, Some(CLIENT_KEY), body.len()).replacen(CHAT_PATH, RESPONSES_PATH, 1);
    let began = Instant::now();
    write!(socket, "{head}{body}").unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    stream.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 200 "));
    let mut released = false;
    let mut terminals = Vec::new();
    loop {
        line.clear();
        if stream.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        let event: Value = serde_json::from_str(data).unwrap();
        match event["type"].as_str() {
            Some("response.output_text.delta") if !released => {
                if event["delta"].as_str() == Some("") {
                    continue;
                }
                assert_eq!(event["delta"], "answer");
                assert!(began.elapsed() < WAIT / 2, "mock hold expired");
                mock.release();
                released = true;
            }
            Some("error") => {
                assert!(released);
                assert_eq!(event["code"], "server_error");
                assert_eq!(event["message"], "Response failed");
                terminals.push("error");
            }
            Some("response.failed") => {
                assert_eq!(event["response"]["status"], "failed");
                terminals.push("failed");
            }
            Some("response.completed" | "response.incomplete") => panic!("unexpected terminal"),
            _ => (),
        }
    }
    assert!(released);
    assert_eq!(terminals, ["error", "failed"]);
}

fn assert_native_protocol_observation(service: &Service) {
    let deadline = Instant::now() + WAIT / 2;
    let path = loop {
        if let Some(id) = service
            .log()
            .lines()
            .rev()
            .filter(|line| line.contains("POST") && line.contains(RESPONSES_PATH))
            .filter_map(|line| line.split("] [").nth(1))
            .find(|id| id.len() == 8 && id.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            break format!("/admin/v0/logs/requests/{id}");
        }
        assert!(Instant::now() < deadline, "no Responses access line");
        thread::sleep(Duration::from_millis(10));
    };
    let read = |path| {
        request_with_header(
            service,
            "GET",
            path,
            "Authorization",
            &format!("Bearer {MANAGEMENT_KEY}"),
        )
    };
    let usage = request_with_header(
        service,
        "POST",
        "/admin/v0/usage/queue/drain?count=10",
        "Authorization",
        &format!("Bearer {MANAGEMENT_KEY}"),
    );
    assert_eq!(usage.status, 200);
    let mut usage: Value = serde_json::from_str(&usage.body).unwrap();
    let usage: Vec<Value> = serde_json::from_value(usage["records"].take()).unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0]["tokens"]["total_tokens"], 7);
    let reply = loop {
        let reply = read(&path);
        if reply.status != 404 || Instant::now() >= deadline {
            break reply;
        }
        thread::sleep(Duration::from_millis(15));
    };
    assert_eq!(reply.status, 200, "missing guarded native attempt observation");
    let rows: Vec<Value> = reply.body.lines().map(|s| serde_json::from_str(s).unwrap()).collect();
    assert_eq!(rows.iter().filter(|r| r["kind"] == "gateway_attempt").count(), 1);
    let results: Vec<_> = rows.iter().filter(|r| r["kind"] == "attempt_result").collect();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["charged"], 7);
    assert_eq!(
        results[0]["failure"],
        json!({"origin":"provider","phase":"after_acceptance","terminal":"protocol-error"})
    );
    assert_eq!(rows.last().unwrap()["kind"], "delivery");
}

// Exercise the committed document producer, not `/v1/streams` transport resume.
#[test]
fn disconnect_after_commit_still_publishes_the_turn() {
    let mut reply = native_sse();
    let Reply::Sse { hold_before, .. } = &mut reply else {
        unreachable!()
    };
    *hold_before = Some(1);
    let mock = Mock::start(vec![reply]);
    let service = start(&mock);
    let body = r#"{"model":"fast","input":"stream","stream":true}"#;
    let mut socket = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let resumable = [("X-Ck-Stream-Cursor", "v1.e.0")];
    let head = http::request_head_with(service.port, Some(CLIENT_KEY), &resumable, body.len()).replacen(
        "/v1/chat/completions",
        "/v1/responses",
        1,
    );
    write!(socket, "{head}{body}").unwrap();
    let mut stream = BufReader::new(socket);
    let mut line = String::new();
    let id = loop {
        assert!(stream.read_line(&mut line).unwrap() != 0, "no response.created");
        let event = line
            .strip_prefix("data: ")
            .and_then(|data| serde_json::from_str::<Value>(data).ok());
        if let Some(event) = event
            && event["type"] == "response.created"
        {
            break event["response"]["id"].as_str().unwrap().to_owned();
        }
        line.clear();
    };
    drop(stream);
    mock.release();
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = resource(&service, "GET", &id, CLIENT_KEY);
        if reply.status == 200 {
            assert_eq!(reply.json()["status"], "completed");
            break;
        }
        assert!(Instant::now() < deadline, "turn never published: {}", service.log());
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(mock.seen().len(), 1);
    service.wait_remaining(93);
    let lines = attempts(&service, 1);
    assert_eq!(lines.len(), 1);
    assert_eq!(number(&lines[0], "charged"), 7);
}

const NATIVE: &str = r#"{"id":"resp_upstream_private","object":"response","created_at":1,"model":"model-a","status":"completed","output":[{"type":"message","id":"msg_native","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
const RESPONSES_PATH: &str = "/v1/responses";
const CHAT_PATH: &str = "/v1/chat/completions";

// Events follow the baseline Responses ingress fixture shape, with one canonical usage report.
fn native_sse() -> Reply {
    let completed: Value = serde_json::from_str(NATIVE).unwrap();
    use serde_json::json;
    let events = [
        json!({"type":"response.created","response":{"id":"resp_upstream_private","object":"response","created_at":1,"status":"in_progress","model":"model-a","output":[]}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":"msg_native","type":"message","status":"in_progress","role":"assistant","content":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":"msg_native","content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_native","content_index":0,"delta":"answer"}),
        json!({"type":"response.output_item.done","output_index":0,"item":completed["output"][0]}),
        json!({"type":"response.completed","response":{
            "id":"resp_upstream_private","object":"response","created_at":1,"model":"model-a","status":"completed",
            "output":completed["output"],"usage":{"input_tokens":2,"output_tokens":5,"total_tokens":7}
        }}),
    ];
    Reply::Sse {
        events: events.iter().map(Value::to_string).collect(),
        hold_before: None,
        truncate: false,
    }
}

#[path = "responses/native_bindings.rs"]
mod native_bindings;
#[path = "responses/native_wire.rs"]
mod native_wire;

#[test]
fn continued_stream_and_retrieval_show_local_parent_and_native_options() {
    let Reply::Sse { mut events, .. } = native_sse() else {
        unreachable!()
    };
    for event in &mut events {
        let mut value: Value = serde_json::from_str(event).unwrap();
        if let Some(response) = value.get_mut("response") {
            response["previous_response_id"] = json!("resp_private");
            response["max_output_tokens"] = json!(32);
            response["reasoning"] = json!({"effort":"high"});
            response["text"] = json!({"verbosity":"low"});
        }
        *event = value.to_string();
    }
    let mock = Mock::start(vec![
        Reply::Json(200, NATIVE.into()),
        Reply::Sse {
            events,
            hold_before: None,
            truncate: false,
        },
    ]);
    let service = start(&mock);
    let first = post(&service, FIRST).json();
    let next = json!({"model":"fast","input":"again","stream":true,"previous_response_id":first["id"],"max_output_tokens":64,"reasoning":{"effort":"low"},"text":{"verbosity":"high"}});
    let answer = post(&service, &next.to_string());
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(!answer.body.contains("resp_private"));
    let check = |response: &Value| {
        assert_eq!(response["previous_response_id"], first["id"]);
        assert_eq!(response["max_output_tokens"], 32);
        assert_eq!(response["reasoning"]["effort"], "high");
        assert_eq!(response["text"]["verbosity"], "low");
    };
    let mut seen = Vec::new();
    for line in answer.body.lines().filter_map(|line| line.strip_prefix("data: ")) {
        let event: Value = serde_json::from_str(line).unwrap();
        if let Some(response) = event.get("response") {
            check(response);
            seen.push(event["type"].clone());
            if event["type"] == "response.completed" {
                check(&resource(&service, "GET", response["id"].as_str().unwrap(), CLIENT_KEY).json());
            }
        }
    }
    assert!(seen.contains(&json!("response.created")) && seen.contains(&json!("response.completed")));
}
