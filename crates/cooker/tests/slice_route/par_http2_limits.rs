//! `server.max-request-body-bytes` on every route that reads a body, and across a reload.

use std::io::{Read as _, Write as _};
use std::net::TcpStream;

use serde_json::{Value, json};

use crate::*;

const MANAGER: &str = "fake-manager";

fn start(limit: i64) -> Service {
    let mut service = Service::with_config(|port| {
        format!(
            "server:\n  host: 127.0.0.1\n  port: {port}\n  max-request-body-bytes: {limit}\nmanagement: {{secret-key: {MANAGER}, allow-remote: true}}\naccess:\n  api-keys: [{CLIENT_KEY}]\n",
        )
    });
    service.limit(CLIENT_KEY, 100);
    service.start();
    service
}

fn connect(port: u16) -> TcpStream {
    let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream
}

fn head(method: &str, path: &str, key: Option<&str>, headers: &str) -> String {
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}{headers}")
}

fn answer(stream: &mut TcpStream, what: &str) -> Response {
    let (head, body) = http::read_message(stream).unwrap_or_else(|| panic!("no response for {what}"));
    http::parse(head, body)
}

/// A chunked body of `length` bytes that never ends: an answer proves the limit cut it.
/// Further header lines may follow the `content_type`.
fn unfinished(port: u16, method: &str, path: &str, key: Option<&str>, content_type: &str, length: usize) -> Response {
    let mut stream = connect(port);
    let headers = format!("Content-Type: {content_type}\r\nTransfer-Encoding: chunked\r\n\r\n");
    stream.write_all(head(method, path, key, &headers).as_bytes()).unwrap();
    // A JSON prefix, so no decoder rejects the bytes before the limit does.
    let mut body = br#"{"version":""#.to_vec();
    body.resize(length, b'v');
    for chunk in body.chunks(length.div_ceil(3)) {
        let _ = write!(stream, "{:x}\r\n", chunk.len());
        let _ = stream.write_all(chunk);
        let _ = stream.write_all(b"\r\n");
    }
    answer(&mut stream, path)
}

/// A whole body with its declared length.
fn whole(port: u16, path: &str, encoding: &str, body: &[u8]) -> Response {
    let mut stream = connect(port);
    let headers = format!(
        "Content-Type: application/json\r\n{encoding}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream
        .write_all(head("POST", path, Some(CLIENT_KEY), &headers).as_bytes())
        .unwrap();
    let _ = stream.write_all(body);
    answer(&mut stream, path)
}

/// A complete chunked body: no declared length, so only the reader can refuse it.
fn chunked(port: u16, path: &str, body: &[u8]) -> Response {
    let mut stream = connect(port);
    let headers = "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
    stream
        .write_all(head("POST", path, Some(CLIENT_KEY), headers).as_bytes())
        .unwrap();
    write!(stream, "{:x}\r\n", body.len()).unwrap();
    stream.write_all(body).unwrap();
    stream.write_all(b"\r\n0\r\n\r\n").unwrap();
    answer(&mut stream, path)
}

const TOO_LARGE: &str = "http: request body too large";

/// Whether `reply` is the 413 (501 for a route without a codec) the path's client reads.
fn refusal_fits(path: &str, reply: &Response) -> bool {
    let value: Value = serde_json::from_str(&reply.body).unwrap_or_default();
    let error = &value["error"];
    if !error["message"].as_str().is_some_and(|m| !m.is_empty()) && path != "/v1beta/interactions" {
        return false;
    }
    match path {
        "/v1/completions" => reply.status == 501 && error["code"] == "unsupported_endpoint",
        "/v1beta/interactions" => reply.status == 501 && error["code"] == "unimplemented",
        "/v1/videos" => {
            let message = error["message"].as_str().unwrap_or_default();
            reply.status == 413
                && message.ends_with(TOO_LARGE)
                && value
                    == serde_json::json!({"error": {
                        "message": message, "type": "invalid_request_error", "param": null, "code": null
                    }})
        }
        _ if path.starts_with("/v1/messages") => {
            let id = http::header(&reply.head, "request-id");
            let named = id
                .as_deref()
                .is_some_and(|id| !id.is_empty() && value["request_id"] == id);
            reply.status == 413 && error["type"] == "request_too_large" && named
        }
        _ if path.starts_with("/v1beta/") => {
            reply.status == 413 && error["code"] == 413 && error["status"] == "RESOURCE_EXHAUSTED"
        }
        _ => reply.status == 413 && error["type"] == "invalid_request_error",
    }
}

const ROUTES: [&str; 19] = [
    "/v1/chat/completions",
    "/v1/completions",
    "/v1/responses",
    "/v1/responses/compact",
    "/backend-api/codex/responses",
    "/v1/messages",
    "/v1/messages/count_tokens",
    "/v1beta/models/gemini-2.5-pro:generateContent",
    "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
    "/v1beta/interactions",
    "/v1/images/generations",
    "/v1/images/edits",
    "/v1/audio/speech",
    "/v1/tts",
    "/v1/videos",
    "/v1/videos/generations",
    "/v1/videos/edits",
    "/v1/videos/extensions",
    "/v1/responses/input_tokens",
];

#[test]
fn par_http2_every_inference_route_stops_an_unfinished_body_at_the_limit() {
    let service = start(64);
    let mut failures = Vec::new();
    let mut check = |path: &str, content_type: &str| {
        let reply = unfinished(service.port, "POST", path, Some(CLIENT_KEY), content_type, 80);
        if !refusal_fits(path, &reply) {
            failures.push(format!("{path} {content_type}: {} {}", reply.status, reply.body));
        }
    };
    for path in ROUTES {
        check(path, "application/json");
    }
    for (path, content_type) in [
        ("/v1/images/edits", "multipart/form-data; boundary=BOUNDARY0123456789"),
        ("/v1/videos", "multipart/form-data; boundary=BOUNDARY0123456789"),
        ("/v1/videos", "application/x-www-form-urlencoded"),
    ] {
        check(path, content_type);
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // Authentication answers first, without reading the body.
    let reply = unfinished(
        service.port,
        "POST",
        "/v1/chat/completions",
        None,
        "application/json",
        80,
    );
    assert_eq!(reply.status, 401, "{}", reply.body);
    let reply = unfinished(
        service.port,
        "GET",
        "/v1/models",
        Some(CLIENT_KEY),
        "application/json",
        80,
    );
    assert_eq!(reply.status, 200, "a GET reads no body: {}", reply.body);
    // A declared length over the limit is refused before anything arrives, on any route.
    let mut stream = connect(service.port);
    stream
        .write_all(head("GET", "/healthz", None, "Content-Length: 1000\r\n\r\n").as_bytes())
        .unwrap();
    assert_eq!(answer(&mut stream, "/healthz").status, 413);
}

#[test]
fn par_http2_a_decoded_body_over_the_limit_is_refused() {
    let service = start(64);
    let body = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "z".repeat(512));
    let compressed = zstd::encode_all(body.as_bytes(), 3).unwrap();
    assert!(compressed.len() < 64);
    let mut failures = Vec::new();
    for path in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/audio/speech",
        "/v1/images/generations",
        "/v1/images/edits",
        "/v1/videos",
        "/v1/videos/generations",
        "/v1/videos/edits",
        "/v1/videos/extensions",
    ] {
        let reply = whole(service.port, path, "Content-Encoding: zstd\r\n", &compressed);
        if !refusal_fits(path, &reply) {
            failures.push(format!("{path}: {} {}", reply.status, reply.body));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn par_http2_the_limit_is_inclusive_and_a_negative_one_is_off() {
    let body = br#"{"model":"gpt-5","input":"ok"}"#;
    let service = start(body.len() as i64);
    let reply = whole(service.port, "/v1/responses", "", body);
    assert_eq!(reply.status, 404, "the model lookup answers: {}", reply.body);
    let reply = whole(service.port, "/v1/responses", "", br#"{"model":"gpt-5","input":"ok!"}"#);
    assert_eq!(reply.status, 413, "{}", reply.body);
    let reply = chunked(service.port, "/v1/responses", br#"{"model":"gpt-5","input":"ok!"}"#);
    assert_eq!(reply.status, 413, "while reading: {}", reply.body);
    let service = start(-1);
    let long = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "a".repeat(4096));
    let reply = whole(service.port, "/v1/responses", "", long.as_bytes());
    assert_eq!(reply.status, 404, "{}", reply.body);
}

/// Publishes `limit` through the management API.
fn publish(service: &Service, limit: i64) {
    let mut stream = connect(service.port);
    stream
        .write_all(head("GET", "/admin/v0/config/export", Some(MANAGER), "\r\n").as_bytes())
        .unwrap();
    let exported = answer(&mut stream, "export");
    assert_eq!(exported.status, 200, "{}", exported.body);
    let etag = http::header(&exported.head, "ETag").unwrap();
    let body = json!({"ops":[{"op":"set","path":"server/max-request-body-bytes","value":limit}]}).to_string();
    let applied = http::post_to(
        service.port,
        "/admin/v0/config/apply",
        Some(MANAGER),
        &[("If-Match", &etag)],
        &body,
    );
    assert_eq!(applied.status, 200, "{}", applied.body);
}

#[test]
fn par_http2_a_published_limit_applies_to_the_next_request() {
    let service = start(0);
    let body = br#"{"model":"gpt-5","input":"ok"}"#;
    let reply = whole(service.port, "/v1/responses", "", body);
    assert_eq!(reply.status, 404, "no limit: the model lookup answers: {}", reply.body);
    publish(&service, 29);
    let reply = whole(service.port, "/v1/responses", "", body);
    assert_eq!(reply.status, 413, "{}", reply.body);
}

#[test]
fn par_http2_a_reload_during_a_request_keeps_its_limit() {
    let service = start(128);
    let body = format!(r#"{{"model":"gpt-5","input":"{}"}}"#, "z".repeat(512));
    let compressed = zstd::encode_all(body.as_bytes(), 3).unwrap();
    assert!(compressed.len() < 128);
    let mut stream = connect(service.port);
    let headers = format!(
        "Content-Type: application/json\r\nContent-Encoding: zstd\r\nContent-Length: {}\r\nExpect: 100-continue\r\n\r\n",
        compressed.len()
    );
    stream
        .write_all(head("POST", "/v1/responses", Some(CLIENT_KEY), &headers).as_bytes())
        .unwrap();
    // The server says to continue when the body is first read, which is past the limit layer.
    let mut interim = [0; 25];
    stream.read_exact(&mut interim).unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    publish(&service, 0);
    stream.write_all(&compressed).unwrap();
    let reply = answer(&mut stream, "the held request");
    assert!(refusal_fits("/v1/responses", &reply), "{} {}", reply.status, reply.body);
    // The same body is past the limit layer now.
    let reply = whole(service.port, "/v1/responses", "Content-Encoding: zstd\r\n", &compressed);
    assert_eq!(reply.status, 404, "{}", reply.body);
}

/// A body over the management API's own least limit, 1 MiB, which a lower setting does not reduce.
const MANAGED: usize = (1 << 20) + 48;

/// Management routes and the body each answers over the limit.
fn management_rows() -> [(&'static str, &'static str, Value); 1] {
    [(
        "POST",
        "/admin/v0/probes",
        json!({"code":"body_too_large","detail":"request body exceeds the limit"}),
    )]
}

/// A JSON value that is complete before the limit does not excuse the rest of its body.
#[test]
fn a_probe_over_the_limit_is_refused_even_when_its_value_is_complete() {
    let service = start(32);
    let mut stream = connect(service.port);
    let headers = "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
    let head = head("POST", "/admin/v0/probes", Some(MANAGER), headers);
    stream.write_all(head.as_bytes()).unwrap();
    let body = format!("{{\"method\":\"GET\"}}{}", " ".repeat(MANAGED));
    write!(stream, "{:x}\r\n{body}\r\n0\r\n\r\n", body.len()).unwrap();
    let reply = answer(&mut stream, "a probe over the limit");
    assert_eq!(reply.status, 413, "{}", reply.body);
}

/// Each management route reads its body under the limit and answers in its own shape.
#[test]
fn par_http2_management_routes_stop_at_the_limit() {
    let service = start(32);
    let mut failures = Vec::new();
    for (method, path, want) in management_rows() {
        let reply = unfinished(service.port, method, path, Some(MANAGER), "application/json", MANAGED);
        let mut got: Value = serde_json::from_str(&reply.body).unwrap_or_default();
        // An `/admin` error also carries the request's id: its code and detail are compared.
        if let Some(error) = got.pointer("/errors/0") {
            got = json!({"code": error["code"], "detail": error["detail"]});
        }
        if reply.status != 413 || got != want {
            failures.push(format!("{method} {path}: {} {}", reply.status, reply.body));
        }
    }
    let callback = "/admin/v0/sign-ins/callback";
    let reply = unfinished(service.port, "POST", callback, None, "application/json", MANAGED);
    if reply.status != 413 || !reply.body.contains(r#""code":"body_too_large""#) {
        failures.push(format!("callback: {} {}", reply.status, reply.body));
    }
    // Apply reads its body only for a request that names a revision.
    let reply = unfinished(
        service.port,
        "POST",
        "/admin/v0/config/apply",
        Some(MANAGER),
        "application/json\r\nIf-Match: \"1\"",
        MANAGED,
    );
    if reply.status != 413 {
        failures.push(format!("apply: {} {}", reply.status, reply.body));
    }
    let batch = "/admin/v0/credentials/batch";
    let reply = unfinished(service.port, "POST", batch, Some(MANAGER), "application/json", MANAGED);
    if reply.status != 413 {
        failures.push(format!("{batch}: {} {}", reply.status, reply.body));
    }
    // The condition comes first: without it these two are refused before their body is read.
    let hash = "0".repeat(64);
    let matching = format!("application/json\r\nIf-Match: \"{hash}\"");
    for (method, path, headers) in [
        ("POST", "/admin/v0/credentials?name=x.json", matching.as_str()),
        ("PATCH", "/admin/v0/credentials/x.json", &matching),
        (
            "POST",
            "/admin/v0/credentials",
            "multipart/form-data; boundary=b\r\nIf-None-Match: *",
        ),
    ] {
        let reply = unfinished(service.port, method, path, Some(MANAGER), headers, MANAGED);
        let got: Value = serde_json::from_str(&reply.body).unwrap_or_default();
        if reply.status != 413 || got["errors"][0]["code"] != "body_too_large" {
            failures.push(format!("{method} {path}: {} {}", reply.status, reply.body));
        }
    }
    let reply = unfinished(
        service.port,
        "POST",
        "/admin/v0/config/apply",
        None,
        "application/json",
        MANAGED,
    );
    if reply.status != 401 {
        failures.push(format!("unauthenticated apply: {} {}", reply.status, reply.body));
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
