//! Test harness shared by the Kimi, Meta and Devin differential tests.
//!
//! Fixtures under `tests/device_fixtures/<provider>/` were produced by running the real Go
//! executors (CLIProxyAPI 6fecc6e) against a raw HTTP/1.1 capture server; see
//! `tests/device_fixtures/README.md`. This module replays the same scripted upstream
//! responses to the Rust executors and captures their requests the same way, so ordered
//! header lines and body bytes can be compared directly.

use ck_config::gostr::GoStr;
use std::sync::{Arc, Mutex};

use crate::credential::Credential;
use crate::exec::{Caller, ExecRequest, ExecResponse, Operation, ResponseBody};
use crate::format::Format;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

mod mock;
use mock::current_version;
pub(crate) use mock::{Captured, Mock, assert_same_request};
mod usage;
pub(crate) use usage::{UsageLog, assert_usage_like_go};
mod capture;
pub(crate) use capture::{CaptureLog, assert_capture_like_go, captured_fixtures};

pub(crate) fn fixture(provider: &str, name: &str) -> Value {
    let path = format!(
        "{}/tests/device_fixtures/{provider}/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&text).unwrap()
}

/// Builds the credential the Go generator used, pointing `base_key` at the mock.
pub(crate) fn credential(provider: &str, fixture: &Value, base_key: Option<(&str, String)>) -> Credential {
    let mut metadata = fixture["credential"].as_object().cloned().unwrap_or_default();
    if let Some((key, url)) = base_key {
        metadata.insert(key.into(), url.into());
    }
    let mut c = Credential::from_file(
        std::path::Path::new("/fixture"),
        &std::path::Path::new("/fixture").join(format!("{provider}-fixture.json")),
        metadata,
    )
    .unwrap();
    c.provider = provider.into();
    if let Some(attrs) = fixture["attributes"].as_object() {
        for (k, v) in attrs {
            c.attributes
                .insert(k.clone(), v.as_str().unwrap_or_default().to_owned());
        }
    }
    c
}

pub(crate) fn format(name: &str) -> Format {
    Format::parse(name).unwrap_or_else(|| panic!("format {name}"))
}

/// The request the Go generator sent (see rsfixRunExecutor).
pub(crate) fn request(fixture: &Value, principal: &str) -> ExecRequest {
    let r = &fixture["request"];
    let body = Bytes::from(r["body"].as_str().unwrap().to_owned());
    let source = format(r["source"].as_str().unwrap());
    let mut headers = http::HeaderMap::new();
    if let Some(list) = r["headers"].as_array() {
        for h in list {
            headers.append(
                http::HeaderName::from_bytes(h[0].as_str().unwrap().as_bytes()).unwrap(),
                h[1].as_str().unwrap().parse().unwrap(),
            );
        }
    }
    ExecRequest {
        operation: if r["count"].as_bool() == Some(true) {
            Operation::CountTokens
        } else {
            Operation::Generate
        },
        source_format: source,
        response_format: source,
        requested_model: r["model"].as_str().unwrap().into(),
        model: r["model"].as_str().unwrap().into(),
        original_body: body.clone(),
        body,
        stream: r["stream"].as_bool().unwrap_or(false),
        alt: r["alt"].as_str().map(str::to_owned),
        session: None,
        execution_session: None,
        derived_session: None,
        resolved_model: None,
        usage: Default::default(),
        request_path: String::new(),
        headers,
        caller: Caller {
            principal: principal.into(),
            source: "authorization",
            provider: String::new(),
        },
    }
}

/// Downstream result in the fixture's shape.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Downstream {
    pub body: Option<String>,
    pub chunks: Vec<String>,
    pub err_status: Option<u16>,
    pub err_body: Option<String>,
    pub raw: Vec<u8>,
    /// The failure the server records for the attempt's error, if any ([`go_failure`]).
    pub failure: Option<(u16, String)>,
}

/// The failure status and body the server records for an executor error when the
/// executor publishes nothing itself ([`crate::classify`] `go_status`, `error_text`):
/// transport faults carry no status, as Go's plain errors.
pub(crate) fn go_failure(e: &crate::exec::ExecError) -> (u16, String) {
    let status = if e.scope == crate::exec::FailureScope::Transport {
        0
    } else {
        e.status
    };
    let text = if e.body.is_empty() {
        format!("status {}", e.status)
    } else {
        String::from_utf8_lossy(&e.body).into_owned()
    };
    (status, text)
}

/// The raw body of scripted response `index` (base64 bodies decoded).
pub(crate) fn response_body(fixture: &Value, index: usize) -> Vec<u8> {
    let r = &fixture["responses"][index];
    match r["body_b64"].as_str() {
        Some(b64) if !b64.is_empty() => STANDARD.decode(b64).unwrap(),
        _ => r["body"].as_str().unwrap_or_default().as_bytes().to_vec(),
    }
}

pub(crate) async fn downstream(result: Result<ExecResponse, crate::exec::ExecError>) -> Downstream {
    match result {
        Err(e) => Downstream {
            err_status: Some(e.status),
            err_body: Some(String::from_utf8_lossy(&e.body).into_owned()),
            failure: Some(go_failure(&e)),
            ..Downstream::default()
        },
        Ok(response) => match response.body {
            ResponseBody::Buffered(b) => Downstream {
                body: Some(String::from_utf8_lossy(&b).into_owned()),
                raw: b.to_vec(),
                ..Downstream::default()
            },
            ResponseBody::Stream(mut s) => {
                let mut out = Downstream::default();
                while let Some(item) = s.next().await {
                    match item {
                        Ok(b) => out.chunks.push(String::from_utf8_lossy(&b).into_owned()),
                        Err(e) => {
                            out.err_status = Some(e.status);
                            out.err_body = Some(String::from_utf8_lossy(&e.body).into_owned());
                            out.failure = Some(go_failure(&e));
                        }
                    }
                }
                out
            }
        },
    }
}

/// `data:` payloads of SSE frames, in order.
pub(crate) fn data_payloads(frames: &[String]) -> Vec<String> {
    frames
        .iter()
        .flat_map(|f| {
            f.lines()
                .filter_map(|l| l.strip_prefix("data:").map(|d| d.trim().to_owned()))
                .collect::<Vec<_>>()
        })
        .collect()
}

/// A translator that echoes events and rejects apply_patch input on a marked line.
pub(crate) struct PatchProbe {
    pub failed: bool,
    pub fail_on_finalize: bool,
    pub log: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

impl crate::xlate::StreamTranslator for PatchProbe {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        let event = String::from_utf8_lossy(event).into_owned();
        self.log.lock().unwrap().push(format!("event {event}"));
        if event.contains("BAD_PATCH") {
            self.failed = true;
        }
        Ok(vec![Bytes::from(format!("frame {event}"))])
    }
    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        self.log.lock().unwrap().push("finish".into());
        Ok(vec![Bytes::from_static(b"finished")])
    }
    fn flush_frames(&mut self) -> Vec<Bytes> {
        vec![Bytes::from_static(b"flushed")]
    }
    fn tool_input_failed(&self) -> bool {
        self.failed
    }
    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        self.log.lock().unwrap().push("finalize".into());
        if self.fail_on_finalize {
            self.failed = true;
            return vec![Bytes::from_static(b"response.failed")];
        }
        vec![]
    }
}

/// An error Go reports as `<message>: <upstream body>` where Rust withholds the body:
/// Go's text must be Rust's message plus the body, and Rust's must not contain it.
pub(crate) fn assert_go_message_without_body(name: &str, rust: &str, go: &str) {
    let body = go
        .strip_prefix(rust)
        .and_then(|rest| rest.strip_prefix(": "))
        .unwrap_or_else(|| panic!("{name}: {go:?} must be {rust:?} plus the upstream body"));
    assert!(!body.is_empty(), "{name}: Go appends a body");
    assert!(!rust.contains(body), "{name}: {rust:?} must not carry the body");
}

/// Captures every tracing event emitted on the current thread while installed (no
/// subscriber crate needed): each event's fields, formatted.
#[derive(Clone, Default)]
pub(crate) struct LogCapture(pub Arc<Mutex<Vec<String>>>);

/// An installed [`LogCapture`]; capturing ends when it is dropped.
pub(crate) struct LogCaptureGuard {
    _default: tracing::subscriber::DefaultGuard,
    _second: tracing::Dispatch,
}

impl LogCapture {
    /// Installs the capture as this thread's default subscriber. With a single live
    /// dispatcher, tracing-core computes a callsite's cached interest from the
    /// registering thread's default alone (`Rebuilder::JustOne`), so a parallel test
    /// that hits the same callsite first, with no subscriber, caches `never` for
    /// everyone and the event never reaches this capture. A second live dispatcher
    /// makes every registration consult all live dispatchers, this one included.
    pub(crate) fn install(&self) -> LogCaptureGuard {
        let second = tracing::Dispatch::new(LogCapture::default());
        LogCaptureGuard {
            _default: tracing::subscriber::set_default(self.clone()),
            _second: second,
        }
    }
}

impl tracing::Subscriber for LogCapture {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{}={value:?} ", field.name()));
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

#[test]
fn log_capture_sees_callsites_another_thread_registered_first() {
    // Hit first on a thread without a subscriber. With a single live dispatcher tracing
    // would cache `never` for this callsite there and drop the event below.
    fn probe() {
        tracing::warn!("log capture probe");
    }
    let capture = LogCapture::default();
    let guard = capture.install();
    std::thread::spawn(probe).join().unwrap();
    probe();
    drop(guard);
    let logs = capture.0.lock().unwrap().clone();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].contains("log capture probe"), "{logs:?}");
}
