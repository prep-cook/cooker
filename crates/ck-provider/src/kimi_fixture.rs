//! Test harness shared by the Kimi, Meta and Devin differential tests.
//!
//! Fixtures under `tests/device_fixtures/<provider>/` were produced by running the real Go
//! executors (CLIProxyAPI 6fecc6e) against a raw HTTP/1.1 capture server; see
//! `tests/device_fixtures/README.md`. This module replays the same scripted upstream
//! responses to the Rust code and captures its requests the same way, so ordered
//! header lines and body bytes can be compared directly.

use ck_config::gostr::GoStr;
use std::sync::{Arc, Mutex};

use crate::credential::Credential;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

mod mock;
use mock::current_version;
pub(crate) use mock::{Captured, Mock, assert_same_request};
mod capture;
pub(crate) use capture::{CaptureLog, assert_capture_like_go};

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
    let mut c = crate::credentials::from_document(
        std::path::Path::new("/fixture"),
        &std::path::Path::new("/fixture").join(format!("{provider}-fixture.json")),
        metadata,
    )
    .unwrap()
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
