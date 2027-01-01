//! A minimal HTTP/1.1 client and message reader over std sockets.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use serde_json::{Value, json};

use super::WAIT;

pub fn header(head: &str, name: &str) -> Option<String> {
    head.lines().skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_owned())
    })
}

/// Reads a request or response head and its body (Content-Length, chunked, or to EOF).
pub fn read_message(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 4096];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = stream.read(&mut byte).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&byte[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let mut rest = buf[end + 4..].to_vec();
    if let Some(length) = header(&head, "content-length").and_then(|v| v.parse::<usize>().ok()) {
        while rest.len() < length {
            let n = stream.read(&mut byte).ok()?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&byte[..n]);
        }
        rest.truncate(length);
        return Some((head, rest));
    }
    if header(&head, "transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        loop {
            if let Some(body) = dechunk(&rest) {
                return Some((head, body));
            }
            match stream.read(&mut byte) {
                Ok(0) | Err(_) => return Some((head, dechunk_partial(&rest))),
                Ok(n) => rest.extend_from_slice(&byte[..n]),
            }
        }
    }
    // A GET request without Content-Length or Transfer-Encoding has no body.
    if head.starts_with("GET ") {
        return Some((head, Vec::new()));
    }
    let _ = stream.read_to_end(&mut rest);
    Some((head, rest))
}

/// The body of a complete chunked message, or `None` while the terminating chunk is missing.
pub fn dechunk(raw: &[u8]) -> Option<Vec<u8>> {
    let (body, complete) = dechunk_inner(raw);
    complete.then_some(body)
}

pub fn dechunk_partial(raw: &[u8]) -> Vec<u8> {
    dechunk_inner(raw).0
}

pub fn dechunk_inner(mut raw: &[u8]) -> (Vec<u8>, bool) {
    let mut body = Vec::new();
    loop {
        let Some(line) = raw.windows(2).position(|w| w == b"\r\n") else {
            return (body, false);
        };
        let size = std::str::from_utf8(&raw[..line])
            .ok()
            .and_then(|s| usize::from_str_radix(s.trim(), 16).ok());
        let Some(size) = size else { return (body, false) };
        if size == 0 {
            return (body, true);
        }
        let start = line + 2;
        if raw.len() < start + size + 2 {
            body.extend_from_slice(&raw[start.min(raw.len())..(start + size).min(raw.len())]);
            return (body, false);
        }
        body.extend_from_slice(&raw[start..start + size]);
        raw = &raw[start + size + 2..];
    }
}

pub struct Response {
    pub status: u16,
    pub head: String,
    pub body: String,
}

impl Response {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("{e}: {} {}", self.status, self.body))
    }
}

pub fn request_head(port: u16, key: Option<&str>, length: usize) -> String {
    request_head_with(port, key, &[], length)
}

/// [`request_head`] with extra header lines, such as `X-Session-ID`.
pub fn request_head_with(port: u16, key: Option<&str>, extra: &[(&str, &str)], length: usize) -> String {
    request_head_to(port, "/v1/chat/completions", key, extra, length)
}

fn request_head_to(port: u16, path: &str, key: Option<&str>, extra: &[(&str, &str)], length: usize) -> String {
    let auth = key
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}{extra}Content-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n"
    )
}

pub fn parse(head: String, body: Vec<u8>) -> Response {
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    Response {
        status,
        head,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

/// A `GET` with the bearer `key`.
pub fn get(port: u16, path: &str, key: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let head = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {key}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(head.as_bytes()).unwrap();
    let (head, body) = read_message(&mut stream).expect("a response");
    parse(head, body)
}

pub fn post(port: u16, key: Option<&str>, body: &str) -> Response {
    post_with(port, key, &[], body)
}

/// [`post`] with extra request headers.
pub fn post_with(port: u16, key: Option<&str>, extra: &[(&str, &str)], body: &str) -> Response {
    post_to(port, "/v1/chat/completions", key, extra, body)
}

pub fn post_to(port: u16, path: &str, key: Option<&str>, extra: &[(&str, &str)], body: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let head = request_head_to(port, path, key, extra, body.len());
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(body.as_bytes()).unwrap();
    let (head, body) = read_message(&mut stream).expect("a response");
    parse(head, body)
}

/// [`post_to`] that calls `committed` once the response has begun: the upstream then goes on.
pub fn post_committed(port: u16, path: &str, key: &str, body: &str, committed: impl FnOnce()) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    let head = request_head_to(port, path, Some(key), &[], body.len());
    stream.write_all(format!("{head}{body}").as_bytes()).unwrap();
    assert_eq!(stream.peek(&mut [0]).expect("a response"), 1);
    committed();
    let (head, body) = read_message(&mut stream).expect("a response");
    parse(head, body)
}

/// Sends the head and 10 of 1,000 announced body bytes and keeps the connection open; a
/// response must arrive within 3 s, before the rest of the body.
pub fn post_incomplete(port: u16, key: &str) -> Response {
    post_incomplete_to(port, "/v1/chat/completions", key)
}
pub fn post_incomplete_to(port: u16, path: &str, key: &str) -> Response {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    stream
        .write_all(request_head_to(port, path, Some(key), &[], 1000).as_bytes())
        .unwrap();
    stream.write_all(br#"{"model":""#).unwrap();
    let (head, body) = read_message(&mut stream).expect("a refusal before the body completed");
    parse(head, body)
}

pub fn chat(stream: bool) -> String {
    json!({"model":"fast","stream":stream,"messages":[{"role":"user","content":"hi"}]}).to_string()
}

pub fn chat_with_usage() -> String {
    json!({"model":"fast","stream":true,"stream_options":{"include_usage":true},
           "messages":[{"role":"user","content":"hi"}]})
    .to_string()
}

pub fn assert_done(reply: &Response) {
    assert_eq!(reply.status, 200, "{}\n{}", reply.head, reply.body);
    assert!(
        header(&reply.head, "content-type").is_some_and(|v| v.starts_with("text/event-stream")),
        "{}",
        reply.head
    );
    assert!(reply.body.contains(r#""content":"Hel""#), "{}", reply.body);
    let last = reply.body.trim_end().rsplit("\n\n").next().unwrap_or_default();
    assert!(last.starts_with("data: [DONE]"), "{}", reply.body);
}

pub fn assert_error(reply: &Response, status: u16, code: &str) {
    assert_eq!(reply.status, status, "{}", reply.body);
    let value = reply.json();
    assert!(
        value["error"]["message"].as_str().is_some_and(|s| !s.is_empty()),
        "{value}"
    );
    assert!(value["error"]["type"].is_string(), "{value}");
    assert_eq!(value["error"]["code"], json!(code), "{value}");
}

/// The old local 401: OpenAI envelope, `authentication_error`, the old message, null code.
pub fn assert_unauthorized(reply: &Response, message: &str) {
    assert_eq!(reply.status, 401, "{}", reply.body);
    let value = reply.json();
    assert_eq!(value["error"]["type"], "authentication_error", "{value}");
    assert_eq!(value["error"]["message"], message, "{value}");
    assert_eq!(value["error"]["code"], Value::Null, "{value}");
}
