//! Old-generation stored Responses and stream-log behaviours, asserted through the shipped
//! listener.

use std::io::Write;
use std::time::Duration;

use crate::mock::{Mock, Reply};
use crate::service::{Service, upstream_body};
use crate::{CLIENT_KEY, UPSTREAM_KEY, WAIT, http, mock};
use serde_json::{Value, json};

const RESPONSES: &str = "/v1/responses";
const NATIVE: &str = r#"{"id":"resp_upstream","object":"response","created_at":1,"model":"up-model","status":"completed","output":[{"type":"message","id":"msg_native","role":"assistant","status":"completed","content":[{"type":"output_text","text":"answer","annotations":[]}]}],"usage":{"input_tokens":2,"output_tokens":5,"total_tokens":7}}"#;

fn native() -> Reply {
    Reply::Json(200, NATIVE.into())
}

fn start(mocks: &[&Mock]) -> Service {
    let entries: String = mocks
        .iter()
        .enumerate()
        .map(|(i, mock)| {
            format!(
                "    - name: up-{i}\n      base-url: {}\n      keys: [{{api-key: {UPSTREAM_KEY}-{i}}}]\n      models: [{{name: up-model, alias: fast}}]\n",
                mock.base_url()
            )
        })
        .collect();
    let order: Vec<String> = (0..mocks.len()).map(|i| format!("up-{i}")).collect();
    let mut service = Service::configured(
        true,
        &format!(
            "routing: {{providers: {{order: [{}]}}}}\nresponses: {{native-continuation-exclude: ['*']}}\napi-keys:\n  openai-compatibility:\n{entries}",
            order.join(", ")
        ),
    )
    .managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

fn post(service: &Service, path: &str, body: &Value) -> http::Response {
    http::post_to(service.port, path, Some(CLIENT_KEY), &[], &body.to_string())
}

fn id_of(reply: &http::Response) -> String {
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.json()["id"].as_str().unwrap().to_owned()
}

fn resume(service: &Service, query: &str, headers: &[(&str, &str)]) -> http::Response {
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let extra: String = headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}\r\n"))
        .collect();
    write!(
        socket,
        "GET /v1/streams{query} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {CLIENT_KEY}\r\n{extra}Connection: close\r\n\r\n"
    )
    .unwrap();
    let (head, body) = http::read_message(&mut socket).unwrap();
    http::parse(head, body)
}

#[test]
fn unsupported_stored_turn_members_are_refused_before_dispatch() {
    let mock = Mock::start(vec![]);
    let service = start(&[&mock]);
    for (member, value, extra) in [
        ("conversation", json!("conv_1"), None),
        ("conversation", json!({"id":"conv_1"}), None),
        ("background", json!(true), Some(("store", json!(false)))),
    ] {
        let mut body = json!({"model":"fast","input":"hi"});
        body[member] = value;
        if let Some((name, value)) = extra {
            body[name] = value;
        }
        let reply = post(&service, RESPONSES, &body);
        assert_eq!(reply.status, 400, "{body}: {}", reply.body);
        assert_eq!(reply.json()["error"]["param"], member, "{}", reply.body);
    }
    assert!(mock.seen().is_empty());
}

#[test]
fn compact_answers_in_the_request_whatever_background_says() {
    // Named, or each answer would carry the second it was given in.
    let compaction = json!({"id":"r","object":"response.compaction","created_at":1_700_000_000,"output":[],
        "usage":{"input_tokens":5,"output_tokens":2,"total_tokens":7}})
    .to_string();
    let mock = Mock::start(vec![Reply::Json(200, compaction.clone()), Reply::Json(200, compaction)]);
    let service = start(&[&mock]);
    let body = json!({"model":"fast","input":"hi"});
    let plain = post(&service, "/v1/responses/compact", &body);
    let mut background = body;
    background["background"] = json!(true);
    let answer = post(&service, "/v1/responses/compact", &background);
    assert_eq!((plain.status, answer.status), (200, 200), "{}", answer.body);
    assert!(!answer.body.contains("\"queued\""), "{}", answer.body);
    // Each response has its own local id.
    let without = |reply: &http::Response| {
        let mut body = reply.json();
        body.as_object_mut().unwrap().remove("id");
        body
    };
    assert_eq!(plain.json()["created_at"], 1_700_000_000);
    assert_eq!(without(&answer), without(&plain));
}

#[test]
fn an_input_count_reads_the_stored_turn() {
    let answer = json!({"candidates":[{"content":{"role":"model","parts":[{"text":"answer"}]},"finishReason":"STOP","index":0}],
        "usageMetadata":{"promptTokenCount":2,"candidatesTokenCount":5,"totalTokenCount":7}});
    let mock = Mock::start(vec![
        Reply::Json(200, answer.to_string()),
        Reply::Json(200, r#"{"totalTokens":11}"#.into()),
        Reply::Json(200, r#"{"totalTokens":11}"#.into()),
    ]);
    let mut service = Service::configured(
        true,
        &format!(
            "api-keys:\n  gemini:\n    - name: up\n      base-url: {}\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: gemini-2.5-pro, alias: fast}}]\n",
            mock.base_url().trim_end_matches("/v1")
        ),
    )
    .managed();
    service.limit(CLIENT_KEY, 100);
    service.start();
    let first = id_of(&post(&service, RESPONSES, &json!({"model":"fast","input":"hi"})));
    service.wait_remaining(93);
    let count = |previous: &str, background: bool| {
        let body = json!({"model":"fast","input":"again","previous_response_id":previous,"background":background});
        post(&service, "/v1/responses/input_tokens", &body)
    };
    for (sent, background) in [(2, false), (3, true)] {
        let counted = count(&first, background);
        assert_eq!(counted.status, 200, "{}", counted.body);
        assert_eq!(counted.json()["input_tokens"], 11);
        assert!(counted.json().get("id").is_none(), "{}", counted.body);
        assert!(!counted.body.contains("resp_"), "{}", counted.body);
        let seen = mock.seen();
        assert_eq!(seen.len(), sent);
        let body = upstream_body(&seen[sent - 1]);
        let contents = body
            .pointer("/generateContentRequest/contents")
            .unwrap_or(&body["contents"]);
        assert_eq!(contents.as_array().map(Vec::len), Some(3), "{body}");
    }
    let unknown = count("resp_00000000000000000000000000000000", false);
    assert_eq!(unknown.status, 400, "{}", unknown.body);
    assert!(unknown.body.contains("previous_response_not_found"), "{}", unknown.body);
    assert_eq!(mock.seen().len(), 3);
    assert_eq!(service.remaining(), 93, "a count charges nothing");
}

#[test]
fn a_continuation_fails_over_with_the_stored_turn() {
    let first_target = Mock::start(vec![
        native(),
        Reply::Json(500, r#"{"error":{"message":"temporary","type":"server_error"}}"#.into()),
        native(),
    ]);
    let second_target = Mock::start(vec![native(), native()]);
    let service = start(&[&first_target, &second_target]);
    let first = id_of(&post(&service, RESPONSES, &json!({"model":"fast","input":"hi"})));
    let next = json!({"model":"fast","input":"more","previous_response_id":first});
    let reply = http::post_to(
        service.port,
        RESPONSES,
        Some(CLIENT_KEY),
        &[("X-Ck-Stream-Cursor", "v1.b.0")],
        &next.to_string(),
    );
    let second = id_of(&reply);
    assert_ne!(second, first);
    let failed = first_target.seen();
    let served = second_target.seen();
    assert_eq!((failed.len(), served.len()), (2, 1));
    for sent in [&failed[1], &served[0]] {
        let body = upstream_body(sent);
        assert!(body.get("previous_response_id").is_none(), "{body}");
        let history = body["input"].to_string();
        let at: Vec<_> = ["hi", "answer", "more"]
            .iter()
            .map(|text| history.find(&format!("\"{text}\"")))
            .collect();
        assert!(at.iter().all(Option::is_some) && at.is_sorted(), "{body}");
    }
    // A resume shows the same id.
    let stream = http::header(&reply.head, "x-ck-stream-id").unwrap();
    let resumed = resume(&service, "?after=v1.b.0", &[("X-Ck-Stream-Id", &stream)]);
    assert_eq!(id_of(&resumed), second);
    // A third turn continues the second, which holds the first.
    id_of(&post(
        &service,
        RESPONSES,
        &json!({"model":"fast","input":"again","previous_response_id":second}),
    ));
    let third = second_target
        .seen()
        .into_iter()
        .nth(1)
        .or_else(|| first_target.seen().into_iter().nth(2))
        .expect("the third turn was sent");
    let body = upstream_body(&third);
    assert_eq!(body["input"].as_array().map(Vec::len), Some(5), "{body}");
}

#[test]
fn access_log_carries_no_resume_cursor_or_stream_identity() {
    let mock = Mock::start(vec![mock::sse(Some(7))]);
    let service = start(&[&mock]);
    let live = http::post_with(
        service.port,
        Some(CLIENT_KEY),
        &[("X-Ck-Stream-Cursor", "v1.e.0")],
        &http::chat(true),
    );
    assert_eq!(live.status, 200, "{}", live.body);
    let id = http::header(&live.head, "x-ck-stream-id").unwrap();
    assert!(!live.body.contains(&id), "the body carries cursors only");
    // A delivered resume, one rejected for its cursors and one for an unknown identity.
    let unknown = "00".repeat(16);
    let cursors = [("Last-Event-ID", "v1.e.987654321")];
    for (query, stream, extra, status) in [
        ("?after=v1.e.1", &id, &[][..], 200),
        ("", &id, &[("Last-Event-ID", "v1.e.1")][..], 200),
        ("?after=v1.e.123456789", &id, &cursors[..], 400),
        ("?after=v1.e.123456789", &unknown, &cursors[..], 410),
    ] {
        let mut headers = vec![("X-Ck-Stream-Id", stream.as_str())];
        headers.extend_from_slice(extra);
        assert_eq!(resume(&service, query, &headers).status, status, "{query} {extra:?}");
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while service.log().matches("| GET ").count() < 4 {
        assert!(std::time::Instant::now() < deadline, "not every resume was logged");
        std::thread::sleep(Duration::from_millis(20));
    }
    let log = service.log();
    for (name, secret) in [
        ("stream identity", id.as_str()),
        ("unknown identity", unknown.as_str()),
        ("cursor", "v1.e."),
        ("query cursor", "123456789"),
        ("header cursor", "987654321"),
        ("client key", CLIENT_KEY),
        ("upstream key", UPSTREAM_KEY),
    ] {
        assert!(!log.contains(secret), "the {name} reached the log");
    }
}
