//! The Gemini payload and stream helpers against the vectors in
//! `tests/fixtures/gemini_go.json`, recorded from Go (tests/reference/gemini), and the
//! upstream, capture and usage checks the Antigravity replay tests share.

use std::sync::{Arc, Mutex};

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use super::*;

#[path = "gemini_tests/contracts.rs"]
mod contracts;
#[path = "gemini_tests/fixtures.rs"]
mod fixtures;

use crate::{gemini_payload as payload, gemini_stream as sse};
pub(crate) use fixtures::Mock;
use fixtures::fixture;

/// What an executor reported to its usage sink: the reasoning effort of the last
/// translated request (Go `SetTranslatedReasoningEffort`).
#[derive(Default)]
pub(crate) struct UsageReports {
    effort: Mutex<Option<String>>,
}

impl UsageReports {
    pub(crate) fn sink(self: &Arc<Self>) -> crate::exec::UsageSink {
        crate::exec::UsageSink::new(self.clone())
    }

    /// Checks the reports against the record Go's reporter published (the fixture's
    /// `usage`): Go's record keeps an empty effort unless the executor set one.
    pub(crate) fn check(&self, s: &Value) {
        if let Some(want) = s.get("usage").filter(|u| !u.is_null()) {
            let name = s["name"].as_str().unwrap();
            let effort = self.effort.lock().unwrap().clone().unwrap_or_default();
            assert_eq!(
                effort,
                want["reasoning_effort"].as_str().unwrap(),
                "{name}: reasoning effort"
            );
        }
    }
}

impl crate::exec::UsageObserver for UsageReports {
    fn request(&self, format: Format, payload: &[u8]) {
        let effort = crate::thinking::extract_translated_reasoning_effort(payload, format.as_str());
        *self.effort.lock().unwrap() = Some(effort);
    }
}

/// Go logs a request its transport then refuses (no host, or a scheme other than http
/// and https), then the error; a URL `http.NewRequest` rejects is not logged at all.
pub(crate) fn check_refused_capture(name: &str, s: &Value, events: &mut std::collections::VecDeque<Captured>) {
    let Some(message) = s["error"]["message"]
        .as_str()
        .filter(|m| m.ends_with("http: no Host in request URL") || m.contains("\": unsupported protocol scheme \""))
    else {
        return;
    };
    // The error names the URL redacted; the request capture holds it as sent.
    let url = message.split('"').nth(1).unwrap();
    assert!(
        matches!(events.pop_front(), Some(Captured::Request { url: u, .. }) if crate::redact::url(&u) == url),
        "{name}: refused request capture"
    );
    assert_eq!(
        events.pop_front(),
        Some(Captured::Error(message.to_owned())),
        "{name}: refused error capture"
    );
}

/// Upstream capture events (crate::exec::CaptureEvent) as an executor recorded them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Captured {
    Request {
        url: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        provider: String,
        auth_id: String,
        auth_type: String,
        auth_value: String,
    },
    Metadata(u16),
    Chunk(Vec<u8>),
    Error(String),
}

#[derive(Default)]
pub(crate) struct Captures(Mutex<Vec<Captured>>);

impl Captures {
    pub(crate) fn sink(self: &Arc<Self>) -> crate::exec::CaptureSink {
        crate::exec::CaptureSink::new(self.clone())
    }

    pub(crate) fn events(&self) -> Vec<Captured> {
        self.0.lock().unwrap().clone()
    }
}

impl crate::exec::CaptureObserver for Captures {
    fn record(&self, event: crate::exec::CaptureEvent<'_>) {
        use crate::exec::CaptureEvent as E;
        let captured = match event {
            E::Request(r) => {
                assert_eq!(r.method, "POST");
                Captured::Request {
                    url: r.url.into(),
                    headers: r.headers.to_vec(),
                    body: r.body.to_vec(),
                    provider: r.provider.into(),
                    auth_id: r.auth_id.into(),
                    auth_type: r.auth_type.into(),
                    auth_value: r.auth_value.into(),
                }
            }
            E::ResponseMetadata(status, _) => Captured::Metadata(status),
            E::ResponseChunk(chunk) => Captured::Chunk(chunk.to_vec()),
            E::ResponseError(error) => Captured::Error(error.into()),
            other => panic!(
                "unexpected websocket capture {}",
                matches!(other, E::WebsocketRequest(_))
            ),
        };
        self.0.lock().unwrap().push(captured);
    }
}

/// bufio.ScanLines.
fn scan_lines(body: &[u8]) -> Vec<Vec<u8>> {
    let body = body.strip_suffix(b"\n").unwrap_or(body);
    if body.is_empty() {
        return Vec::new();
    }
    body.split(|b| *b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l).to_vec())
        .collect()
}

/// Checks the capture of one physical upstream attempt against the raw request Go's
/// executor sent (`wire`, from the fixture) and the reply it got. Go logs
/// `httpReq.Header` before the transport adds `User-Agent`, `Accept-Encoding`,
/// `Content-Length` and `Host`; so the captured headers must be the wire headers less
/// exactly those additions. Then the reply's status, and its body: whole for buffered
/// reads, one chunk per scanner line for streams (the fixtures read every stream to
/// its end).
pub(crate) fn check_attempt(
    name: &str,
    events: &mut std::collections::VecDeque<Captured>,
    wire: &str,
    reply: Option<&Value>,
    lines: bool,
    provider: &str,
    account: Option<(&str, &str)>,
) {
    let Some(Captured::Request {
        url,
        headers,
        body,
        provider: got_provider,
        auth_type,
        auth_value,
        ..
    }) = events.pop_front()
    else {
        panic!("{name}: no request capture");
    };
    let (head, wire_body) = wire.split_once("\r\n\r\n").or_else(|| wire.split_once("\n\n")).unwrap();
    let mut head_lines = head.lines();
    let request_line = head_lines.next().unwrap();
    let target = request_line.split(' ').nth(1).unwrap();
    assert!(
        url.ends_with(target.trim_start_matches("UPSTREAM")),
        "{name}: url {url} for {target}"
    );
    assert_eq!(String::from_utf8_lossy(&body), wire_body, "{name}: request body");
    assert_eq!(got_provider, provider, "{name}: provider");
    let wire_headers: Vec<(String, String)> = head_lines
        .filter_map(|l| l.split_once(": "))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.to_owned()))
        .collect();
    for (n, v) in &headers {
        if n.eq_ignore_ascii_case("host") {
            continue;
        }
        assert!(
            wire_headers.contains(&(n.to_ascii_lowercase(), v.clone())),
            "{name}: captured {n}: {v} was not sent"
        );
    }
    for (n, v) in &wire_headers {
        let captured = headers.iter().any(|(cn, cv)| cn.eq_ignore_ascii_case(n) && cv == v);
        assert!(
            captured || matches!(n.as_str(), "host" | "user-agent" | "accept-encoding" | "content-length"),
            "{name}: sent {n}: {v} without capture"
        );
    }
    if let Some(account) = account {
        assert_eq!((auth_type.as_str(), auth_value.as_str()), account, "{name}: account");
    }
    let Some(reply) = reply else {
        return;
    };
    let status = reply["status"].as_u64().unwrap() as u16;
    match events.pop_front() {
        Some(Captured::Metadata(got)) => assert_eq!(got, status, "{name}: response status"),
        other => panic!("{name}: expected response metadata, got {other:?}"),
    }
    let reply_body = reply["body"].as_str().unwrap_or_default().as_bytes();
    let mut chunks = Vec::new();
    while let Some(Captured::Chunk(_)) = events.front() {
        let Some(Captured::Chunk(chunk)) = events.pop_front() else {
            unreachable!()
        };
        chunks.push(chunk);
    }
    if lines && (200..300).contains(&status) {
        let text = |v: &[Vec<u8>]| {
            v.iter()
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .collect::<Vec<_>>()
        };
        // Each scanned line is recorded with its newline.
        let lines: Vec<_> = scan_lines(reply_body)
            .into_iter()
            .map(|line| [line, b"\n".to_vec()].concat())
            .collect();
        assert_eq!(text(&chunks), text(&lines), "{name}: stream chunks");
    } else {
        assert_eq!(chunks, vec![reply_body.to_vec()], "{name}: response body");
    }
    // A client gone mid-read: Go records the canceled read when it fails the attempt
    // with it.
    if reply["stall"] == true {
        if let Some(Captured::Error(text)) = events.front() {
            assert_eq!(text, "context canceled", "{name}: response error");
            events.pop_front();
        }
    // A reply cut short (`missing` bytes): Go's RecordAPIResponseError of the scanner.
    } else if reply["missing"].as_u64().unwrap_or(0) > 0 {
        match events.pop_front() {
            Some(Captured::Error(text)) => assert_eq!(text, "unexpected EOF", "{name}: response error"),
            other => panic!("{name}: expected the read error, got {other:?}"),
        }
    }
}

/// The bytes Go's route handler writes for the executor's stream chunks, written out
/// from the handlers rather than taken from the Rust framer. Empty chunks never reach a
/// handler (handlers_stream.go). The Responses route's terminal tracking and the Gemini
/// route's keep-alives belong to the server, so this stops at each chunk's framing.
pub(crate) fn client_bytes(client: Format, alt: bool, chunks: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in chunks {
        let chunk = chunk.as_str().unwrap().as_bytes();
        if chunk.is_empty() {
            continue;
        }
        match client {
            // gemini_handlers.go: `data: ` + chunk + `\n\n`, or the chunk with an alt.
            Format::Gemini if alt => out.extend_from_slice(chunk),
            // openai_handlers.go: fmt.Fprintf("data: %s\n\n").
            Format::Gemini | Format::OpenAI => {
                out.extend_from_slice(b"data: ");
                out.extend_from_slice(chunk);
                out.extend_from_slice(b"\n\n");
            }
            // responsesSSEFramer for complete events: the event and its blank line.
            Format::OpenAIResponse => {
                out.extend_from_slice(chunk);
                if !chunk.ends_with(b"\n\n") {
                    out.extend_from_slice(b"\n\n");
                }
            }
            // code_handlers.go: the chunk as is.
            _ => out.extend_from_slice(chunk),
        }
    }
    out
}
