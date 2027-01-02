//! The HTTP surface: unrouted requests, error shapes, body limits and the Kimi proof headers.
use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, channel};
use std::time::Duration;

use crate::*;

const MANAGEMENT_KEY: &str = "dummy-par-http-management";

fn start(mock: &Mock, server: &str) -> Service {
    let mut service = Service::with_config(|port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\n{server}management: {{secret-key: {MANAGEMENT_KEY}}}\naccess:\n  api-keys: [{CLIENT_KEY}]\n{}",
            upstreams(&[up_a(mock)]),
        )
    });
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

/// A request written as given; the whole answer is read to the closed connection.
fn raw(port: u16, request: &str) -> (u16, String, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let (head, body) = http::read_message(&mut stream).expect("a response");
    let body = String::from_utf8_lossy(&body).into_owned();
    (head[9..12].parse().unwrap(), head, body)
}

fn request(method: &str, path: &str, headers: &str) -> String {
    format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{headers}\r\n")
}

/// A wrong method is a 405 that names the right ones, and an unknown path a 404, both without
/// asking for a key; a client API's answer says why.
#[test]
fn wrong_methods_and_paths_say_so_and_public_pages_stay_open() {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "");
    let key = format!("Authorization: Bearer {CLIENT_KEY}\r\n");
    // The members of the error that tell its API, by JSON pointer.
    let openai = ("/error/type", "invalid_request_error");
    for (method, path, want, allow, (member, value)) in [
        ("GET", "/v1/chat/completions", 405, Some("POST"), openai),
        ("PUT", "/v1/models", 405, Some("GET,HEAD"), openai),
        ("DELETE", "/v1/messages", 405, Some("POST"), ("/type", "error")),
        ("GET", "/v1/videos", 405, Some("POST"), openai),
        ("PUT", "/v1/videos/vid_1", 405, Some("GET"), openai),
        ("PUT", "/v1/responses", 405, Some("GET,POST"), openai),
        ("PUT", "/v1/responses/resp_1", 405, Some("GET,DELETE"), openai),
        ("PUT", "/callback", 405, Some("GET"), openai),
        ("GET", "/v1/responses/resp_1/input_items", 404, None, openai),
        ("POST", "/openai/v1/videos", 404, None, ("", "")),
        ("GET", "/devin/callback", 404, None, ("", "")),
        ("GET", "/v2/nothing", 404, None, ("", "")),
    ] {
        for headers in [key.as_str(), ""] {
            let length = format!("{headers}Content-Length: 0\r\n");
            let (status, head, body) = raw(service.port, &request(method, path, &length));
            assert_eq!(status, want, "{method} {path} {head}");
            assert_eq!(http::header(&head, "allow").as_deref(), allow, "{method} {path}");
            if member.is_empty() {
                assert_eq!(body, "", "{method} {path}");
                continue;
            }
            let error: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(error.pointer(member).unwrap(), value, "{method} {path}");
            assert!(error["error"]["message"].as_str().is_some_and(|m| !m.is_empty()));
        }
    }
    for (method, path, headers, want) in [
        ("GET", "/v1/models", "", 401),
        ("GET", "/v1/models", key.as_str(), 200),
        ("HEAD", "/healthz", "", 200),
        ("HEAD", "/", "", 200),
        ("HEAD", "/v1/models", "", 401),
        ("HEAD", "/v1/models", key.as_str(), 200),
        ("HEAD", "/callback?code=c&state=s", "", 405),
        ("GET", "/anthropic/callback?code=c&state=s", "", 200),
        ("GET", "/callback", "", 400),
    ] {
        let (status, _, body) = raw(service.port, &request(method, path, headers));
        assert_eq!(status, want, "{method} {path}: {body}");
    }
}

/// The callback page cannot know how a sign-in ends, so a refusal is not called a success.
#[test]
fn the_callback_page_does_not_claim_success() {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "");
    let denied = "/anthropic/callback?error=access_denied&state=s";
    let (status, _, body) = raw(service.port, &request("GET", denied, ""));
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Go back to the dashboard to see the result."), "{body}");
    assert!(!body.to_ascii_lowercase().contains("success"), "{body}");
}

/// Who opens the server's address in a browser gets the dashboard, if it is served; a program
/// gets the text that names the server.
#[test]
fn the_root_sends_a_browser_to_the_dashboard() {
    const BROWSER: &str = "Accept: text/html,application/xhtml+xml,*/*;q=0.8\r\n";
    let mock = Mock::start(vec![]);
    let service = start(&mock, "");
    let (status, head, body) = raw(service.port, &request("GET", "/", BROWSER));
    assert_eq!(status, 302, "{body}");
    let head = head.to_ascii_lowercase();
    assert!(head.contains("location: management.html\r\n"), "{head}");
    assert!(head.contains("vary: accept\r\n"), "{head}");
    assert_eq!(raw(service.port, &request("GET", "/management.html", BROWSER)).0, 200);

    let mut off = Service::with_config(|port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\nmanagement: {{secret-key: {MANAGEMENT_KEY}, disable-control-panel: true}}\naccess:\n  api-keys: [{CLIENT_KEY}]\n"
        )
    });
    off.start();
    for (port, accept) in [
        (service.port, ""),
        (service.port, "Accept: */*\r\n"),
        (off.port, BROWSER),
    ] {
        let (status, head, body) = raw(port, &request("GET", "/", accept));
        assert_eq!(status, 200, "{body}");
        assert!(head.to_ascii_lowercase().contains("vary: accept\r\n"), "{head}");
        assert!(body.ends_with(r#""message":"cooker"}"#), "{body}");
    }
}

/// The address a Devin sign-in returns the browser to reaches that sign-in. The user refuses
/// here, so nothing is asked of Devin.
#[test]
fn a_devin_sign_in_returns_to_the_address_it_was_given() {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "");
    let key = format!("Authorization: Bearer {MANAGEMENT_KEY}\r\n");
    let manage = |path: &str| -> serde_json::Value {
        let (status, _, body) = raw(service.port, &request("GET", path, &key));
        assert_eq!(status, 200, "{path}: {body}");
        serde_json::from_str(&body).unwrap()
    };
    // The test's process picks its own port; a real configuration names it.
    let port = format!(r#"{{"port":{}}}"#, service.port);
    let (_, head, _) = raw(
        service.port,
        &request("GET", "/admin/v0/config/resources/setting/server", &key),
    );
    let revision = http::header(&head, "etag").unwrap();
    let merge = format!(
        "{key}If-Match: {revision}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        port.len()
    );
    let patch = request("PATCH", "/admin/v0/config/resources/setting/server", &merge) + &port;
    let (status, _, body) = raw(service.port, &patch);
    assert_eq!(status, 200, "{body}");

    let asked = r#"{"provider":"devin"}"#;
    let json = format!(
        "{key}Content-Type: application/json\r\nContent-Length: {}\r\n",
        asked.len()
    );
    let start = request("POST", "/admin/v0/sign-ins", &json) + asked;
    let (status, _, body) = raw(service.port, &start);
    assert_eq!(status, 202, "{body}");
    let started: serde_json::Value = serde_json::from_str(&body).unwrap();
    let id = started["id"].as_str().unwrap();
    let url = started["url"].as_str().unwrap();
    let redirect = format!("redirect_uri=http%3A%2F%2F127.0.0.1%3A{}%2Fcallback&", service.port);
    assert!(url.contains(&redirect), "{url}");

    let state = url
        .split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("state="))
        .unwrap();
    let back = format!("/callback?error=access_denied&state={state}");
    let (status, _, body) = raw(service.port, &request("GET", &back, ""));
    assert_eq!(status, 200, "{body}");
    let path = format!("/admin/v0/sign-ins/{id}");
    let deadline = std::time::Instant::now() + WAIT;
    let ended = loop {
        let now = manage(&path);
        if now["status"] != "pending" || std::time::Instant::now() > deadline {
            break now;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(ended["error"], "Devin authorization denied", "{ended}");
}

/// The error members each protocol's clients read.
fn assert_shape(path: &str, status: u16, head: &str, body: &str) {
    let value: serde_json::Value = serde_json::from_str(body).unwrap_or_else(|_| panic!("{path}: {body}"));
    assert!(
        value["error"]["message"].as_str().is_some_and(|m| !m.is_empty()),
        "{path}: {body}"
    );
    let error = &value["error"];
    if path.starts_with("/v1/messages") {
        assert_eq!(value["type"], "error", "{path}: {body}");
        let kind = match status {
            401 => "authentication_error",
            413 => "request_too_large",
            _ => "invalid_request_error",
        };
        assert_eq!(error["type"], kind, "{path}: {body}");
        let id = value["request_id"].as_str().expect("local request_id");
        assert!(!id.is_empty(), "{path}: {body}");
        assert_eq!(Some(id), http::header(head, "request-id").as_deref(), "{path}: {body}");
    } else if path.starts_with("/v1beta/") {
        assert_eq!(error["code"], status, "{path}: {body}");
        let kind = match status {
            401 => "UNAUTHENTICATED",
            413 => "RESOURCE_EXHAUSTED",
            _ => "INVALID_ARGUMENT",
        };
        assert_eq!(error["status"], kind, "{path}: {body}");
    } else {
        let kind = if status == 401 {
            "authentication_error"
        } else {
            "invalid_request_error"
        };
        assert_eq!(error["type"], kind, "{path}: {body}");
        assert_eq!(error.get("param"), Some(&serde_json::Value::Null), "{path}: {body}");
        let code = error.get("code").expect("nullable code is required");
        assert!(code.is_null() || code.is_string(), "{path}: {body}");
    }
}

/// Authentication, body and size failures answer in the client's protocol and send nothing.
#[test]
fn local_failures_use_the_clients_error_shape() {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "  max-request-body-bytes: 200\n");
    let big = " ".repeat(201);
    for path in [
        "/v1/messages",
        "/v1/messages/count_tokens",
        "/v1/chat/completions",
        "/v1/responses",
        "/v1beta/models/fast:generateContent",
    ] {
        for (key, body, want) in [("", "{}", 401), (CLIENT_KEY, "{", 400), (CLIENT_KEY, big.as_str(), 413)] {
            let reply = http::post_to(service.port, path, (!key.is_empty()).then_some(key), &[], body);
            assert_eq!(reply.status, want, "{path}: {}", reply.body);
            assert_shape(path, want, &reply.head, &reply.body);
        }
    }
    assert!(mock.seen().is_empty());
}

/// Messages and its count admit 128,000,000 bytes unless a smaller limit is configured; a
/// larger configured limit does not raise the ceiling.
#[test]
fn the_anthropic_body_ceiling_holds_without_and_above_a_configured_limit() {
    let mock = Mock::start(vec![]);
    for server in ["", "  max-request-body-bytes: 256000000\n"] {
        let service = start(&mock, server);
        for path in ["/v1/messages", "/v1/messages/count_tokens"] {
            let headers = format!("Authorization: Bearer {CLIENT_KEY}\r\nContent-Length: 128000001\r\n");
            let (status, head, body) = raw(service.port, &request("POST", path, &headers));
            assert_eq!(status, 413, "{server:?} {path}: {body}");
            assert_shape(path, status, &head, &body);
        }
    }
    assert!(mock.seen().is_empty());
}

/// A one-answer Kimi upstream that adds proof headers beside private ones after `delay`, and
/// the request it got.
fn kimi_upstream(stream: bool, delay: Duration) -> (u16, Receiver<(String, Vec<u8>)>) {
    let (sent, seen) = channel();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let (kind, body) = if stream {
            (
                "text/event-stream",
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"kimi-k3\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
            )
        } else {
            (
                "application/json",
                r#"{"id":"c1","object":"chat.completion","created":1,"model":"kimi-k3","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
            )
        };
        let (mut stream, _) = listener.accept().unwrap();
        let request = http::read_message(&mut stream).expect("an upstream request");
        sent.send(request).unwrap();
        std::thread::sleep(delay);
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nMsh-Request-Timestamp: 1786338000123\r\nMsh-Request-Signature: reqsigv1_fixture\r\nMsh-Request-Secret: hidden\r\nSet-Cookie: private=value\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    });
    (port, seen)
}

/// Kimi's request proof reaches the client although header passthrough is off (the default).
#[test]
fn kimi_proof_headers_reach_the_client_without_passthrough() {
    assert_kimi_proof(false);
}

#[test]
fn kimi_proof_headers_reach_the_streaming_client_without_passthrough() {
    assert_kimi_proof(true);
}

fn assert_kimi_proof(stream: bool) {
    let mock = Mock::start(vec![]);
    let service = start(&mock, "");
    let (port, _seen) = kimi_upstream(stream, Duration::ZERO);
    save_kimi_login(&service, port);
    let reply = http::post_to(
        service.port,
        "/v1/chat/completions",
        Some(CLIENT_KEY),
        &[],
        &format!(r#"{{"model":"kimi-k3","stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    for name in ["msh-request-secret", "set-cookie"] {
        assert_eq!(header(&reply.head, name), None, "{name} leaked");
    }
    assert_proof_headers(&reply);
}

/// Saves a Kimi login for the upstream on `port`, with a request nonce of its own.
fn save_kimi_login(service: &Service, port: u16) {
    let document = format!(
        r#"{{"type":"kimi","access_token":"upstream-test","device_id":"fixture","base_url":"http://127.0.0.1:{port}/v1","headers":{{"X-Msh-Request-Nonce":"configured-nonce"}}}}"#
    );
    let saved = http::post_to(
        service.port,
        "/admin/v0/credentials?name=kimi-fixture.json",
        Some(MANAGEMENT_KEY),
        &[("If-None-Match", "*")],
        &document,
    );
    assert_eq!(saved.status, 200, "{}", saved.body);
}

fn assert_proof_headers(reply: &http::Response) {
    assert_eq!(
        header(&reply.head, "msh-request-signature").as_deref(),
        Some("reqsigv1_fixture")
    );
    assert_eq!(
        header(&reply.head, "msh-request-timestamp").as_deref(),
        Some("1786338000123")
    );
}

/// A model router's slow choice still returns the proof for the nonce the login sent.
#[test]
fn a_slow_routed_response_keeps_the_proof() {
    let mock = Mock::start(vec![]);
    let (port, seen) = kimi_upstream(false, Duration::from_millis(1200));
    let tail = format!(
        "management:\n  secret-key: {MANAGEMENT_KEY}\nmodel-routers:\n  - name: smart\n    judge: unused-judge\n    models: [kimi-k3]\napi-keys:\n  openai-compatibility:\n    - name: decoy\n      base-url: {}/v1\n      keys: [{{api-key: {UPSTREAM_KEY}}}]\n      models: [{{name: smart}}]\n",
        mock.base_url()
    );
    let mut service = Service::configured(true, &tail);
    service.limit(CLIENT_KEY, 1_000_000);
    service.start();
    save_kimi_login(&service, port);
    let reply = http::post_to(
        service.port,
        "/v1/chat/completions",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"smart","messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_proof_headers(&reply);
    let (head, body) = seen.recv_timeout(WAIT).unwrap();
    assert_eq!(
        header(&head, "x-msh-request-nonce").as_deref(),
        Some("configured-nonce")
    );
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["model"], "kimi-k3");
    assert!(mock.seen().is_empty());
}

/// A compressed compact body is decoded, a too deeply nested body is refused unsent, and a
/// stream that ends without a finish reason reaches the client as an error, not as done.
#[test]
fn compact_zstd_deep_bodies_and_truncated_streams_behave_as_before() {
    let mock = Mock::start(vec![
        Reply::Json(
            200,
            r#"{"id":"c","object":"response.compaction","created_at":4,"model":"up-model","output":[{"id":"i","type":"compaction","encrypted_content":"secret"}],"usage":{"input_tokens":3,"output_tokens":1,"total_tokens":4}}"#.into(),
        ),
        Reply::Sse {
            events: vec![chunk("Hel", false), "[DONE]".into()],
            hold_before: None,
            truncate: false,
        },
    ]);
    let service = start(&mock, "");

    let deep = format!(
        r#"{{"contents":[{{"role":"user","parts":{}{{"text":"hi"}}{}}}]}}"#,
        "[".repeat(1000),
        "]".repeat(1000)
    );
    let reply = http::post_to(
        service.port,
        "/v1beta/models/fast:generateContent",
        Some(CLIENT_KEY),
        &[],
        &deep,
    );
    assert_eq!(reply.status, 413, "{}", reply.body);
    assert!(mock.seen().is_empty());

    let body = zstd::encode_all(&br#"{"model":"fast","input":"hello"}"#[..], 0).unwrap();
    let head = format!(
        "Authorization: Bearer {CLIENT_KEY}\r\nContent-Type: application/json\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\n",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream
        .write_all(request("POST", "/v1/responses/compact", &head).as_bytes())
        .unwrap();
    stream.write_all(&body).unwrap();
    let (head, answer) = http::read_message(&mut stream).expect("a response");
    assert!(
        head.starts_with("HTTP/1.1 200"),
        "{head} {}",
        String::from_utf8_lossy(&answer)
    );
    let sent = mock.seen()[0].body.clone();
    assert!(
        sent.contains(r#""content":"hello""#) && sent.contains(r#""model":"model-a""#),
        "{sent}"
    );

    let reply = http::post_to(
        service.port,
        "/v1/chat/completions",
        Some(CLIENT_KEY),
        &[],
        r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert!(!reply.body.contains("[DONE]"), "{}", reply.body);
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(
        reply.status == 502 || last.starts_with(r#"data: {"error":"#),
        "{} {}",
        reply.status,
        reply.body
    );
}
