//! Passthrough headers, body limits, content encoding and the access log.

use super::*;

/// `requests.passthrough-headers` (`respond::passthrough_headers`): with it on, the committed
/// response carries the upstream's filtered headers, its own headers winning; off by default.
#[test]
fn upstream_headers_reach_the_client_only_with_passthrough() {
    for (passthrough, stream) in [(true, true), (true, false), (false, true), (false, false)] {
        let mock = Mock::start(vec![if stream { sse(Some(7)) } else { completion(7) }]);
        let mut service = Service::configured(
            false,
            &format!(
                "requests: {{passthrough-headers: {passthrough}}}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
                mock.base_url()
            ),
        );
        service.start();
        let reply = post(service.port, None, &chat(stream));
        assert_eq!(reply.status, 200, "{}", reply.body);
        let expected = passthrough.then_some(if stream { "sse" } else { "json" });
        assert_eq!(
            header(&reply.head, "x-mock-upstream").as_deref(),
            expected,
            "{}",
            reply.head
        );
        let content_type = header(&reply.head, "content-type").unwrap();
        assert!(
            content_type.starts_with(if stream {
                "text/event-stream"
            } else {
                "application/json"
            }),
            "{content_type}"
        );
        if stream {
            // The baseline contract-arm response sets its own cache policy over the upstream's.
            assert_eq!(header(&reply.head, "cache-control").as_deref(), Some("no-store"));
        }
    }
}

/// `server.max-request-body-bytes` (`http/body_limit.rs`): a declared length over the
/// limit is the route's 413 before the client key is checked, before admission and without
/// an upstream request; a body within it is served.
#[test]
fn a_declared_body_over_the_limit_is_refused_before_admission() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let base_url = mock.base_url();
    let mut service = Service::with_config(|port, data| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\n  max-request-body-bytes: 200\naccess:\n  api-keys: [{LEGACY_KEY}]\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {base_url}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
            data.display()
        )
    });
    service.quota_init(100);
    service.start();
    let large = format!(
        r#"{{"model":"fast","stream":true,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(300)
    );
    for key in [None, Some("wrong-key"), Some(CLIENT_KEY)] {
        let reply = post(service.port, key, &large);
        assert_eq!(reply.status, 413, "{}", reply.body);
        assert_eq!(reply.json()["error"]["message"], "http: request body too large");
    }
    assert!(mock.seen().is_empty());
    // A chunked body declares no length: the limit cuts the read, which answers through
    // the route's read failure (`claude::read_failed`), still before admission.
    let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let head = request_head(service.port, Some(CLIENT_KEY), 0)
        .replace("Content-Length: 0\r\n", "Transfer-Encoding: chunked\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    write!(stream, "{:x}\r\n{large}\r\n0\r\n\r\n", large.len()).unwrap();
    let (head, body) = http::read_message(&mut stream).expect("a response");
    let reply = http::parse(head, body);
    assert_eq!(reply.status, 413, "{}", reply.body);
    assert_eq!(
        reply.json()["error"]["message"],
        "Invalid request: http: request body too large"
    );
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
    assert_done(&service.post(CLIENT_KEY, &chat(true)));
    service.wait_remaining(93);
}

/// The process log (`observability::logging`) carries the Go access line of every inference
/// request (`observability::api`), on stdout and,
/// with `observability.logs.logging-to-file`, in `$CK_WRITABLE_PATH/logs/main.log`.
#[test]
fn the_access_log_reaches_stdout_and_main_log() {
    let access = |text: &str, status: &str| {
        text.lines().any(|l| {
            l.contains(&format!("] {status} |")) && l.contains("| POST") && l.ends_with("\"/v1/chat/completions\"")
        })
    };
    for to_file in [false, true] {
        let mock = Mock::start(vec![sse(Some(7))]);
        let base_url = mock.base_url();
        let mut service = Service::with_config(|port, data| {
            format!(
                "server:\n  host: 127.0.0.1\n  port: {port}\nobservability:\n  logs:\n    logging-to-file: {to_file}\naccess:\n  api-keys: [{LEGACY_KEY}]\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {base_url}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
                data.display()
            )
        });
        service.quota_init(100);
        service.start();
        assert_done(&service.post(CLIENT_KEY, &chat(true)));
        assert_unauthorized(&service.post("wrong-key", &chat(true)), "Invalid API key");
        service.wait_remaining(93);
        let main_log = service.root.join("writable").join("logs").join("main.log");
        let deadline = std::time::Instant::now() + WAIT;
        loop {
            let text = if to_file {
                std::fs::read_to_string(&main_log).unwrap_or_default()
            } else {
                service.log()
            };
            if access(&text, "200") && access(&text, "401") {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "to_file={to_file}:\n{text}\nprocess:\n{}",
                service.log()
            );
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(main_log.exists(), to_file);
    }
}

/// A `Content-Encoding: zstd` body is decoded before the route reads it (`openai::decode_body`),
/// and the decoded size counts against `server.max-request-body-bytes`: 413
/// before admission, as the old handler answered.
#[test]
fn a_zstd_body_is_decoded_and_its_decoded_size_is_limited() {
    let mock = Mock::start(vec![sse(Some(7))]);
    let base_url = mock.base_url();
    let mut service = Service::with_config(|port, data| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\n  max-request-body-bytes: 400\naccess:\n  api-keys: [{LEGACY_KEY}]\n  control-keys:\n    - ref: demo\n      key: {CLIENT_KEY}\nquota:\n  directory: {}\napi-keys:\n  openai-compatibility:\n    - name: mock\n      base-url: {base_url}\n      keys:\n        - api-key: {UPSTREAM_KEY}\n      models:\n        - name: up-model\n          alias: fast\n",
            data.display()
        )
    });
    service.quota_init(100);
    service.start();
    let send = |body: &str| {
        let compressed = zstd::encode_all(body.as_bytes(), 3).unwrap();
        assert!(compressed.len() < 400);
        let mut stream = TcpStream::connect(("127.0.0.1", service.port)).unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let head = http::request_head_with(
            service.port,
            Some(CLIENT_KEY),
            &[("Content-Encoding", "zstd")],
            compressed.len(),
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&compressed).unwrap();
        let (head, body) = http::read_message(&mut stream).expect("a response");
        http::parse(head, body)
    };
    let large = format!(
        r#"{{"model":"fast","stream":true,"messages":[{{"role":"user","content":"{}"}}]}}"#,
        "x".repeat(600)
    );
    let reply = send(&large);
    assert_eq!(reply.status, 413, "{}", reply.body);
    assert_eq!(
        reply.json()["error"]["message"],
        "Invalid request: http: request body too large"
    );
    assert!(mock.seen().is_empty());
    assert_eq!(service.remaining(), 100);
    assert_done(&send(&chat(true)));
    assert_eq!(upstream_body(&mock.seen()[0])["model"], "up-model");
    service.wait_remaining(93);
}
