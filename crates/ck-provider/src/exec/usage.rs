//! The usage sink and what it records about a request.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use super::*;
use crate::usage_snapshot::CanonicalUsage;

/// What every sink of one attempt shares, whoever observes it.
#[derive(Default)]
struct Shared {
    sent: AtomicBool,
    reported: Mutex<Option<CanonicalUsage>>,
    model: Mutex<Option<String>>,
}

/// A handle executors report usage through; cloning shares the observer.
#[derive(Clone, Default)]
pub struct UsageSink(pub(super) Option<Arc<dyn UsageObserver>>, CaptureSink, Arc<Shared>);

/// No payloads or credentials: keyed fingerprints and serialized byte lengths only.
/// Replay estimates token positions offline from returned aggregate usage.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CacheFingerprint {
    pub hash: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheBreakpoint {
    pub path: String,
    pub ttl: String,
    pub prefix: CacheFingerprint,
    /// Earlier boundaries within 20 lookup positions including this breakpoint;
    /// consecutive tool_use/tool_result blocks share a position.
    pub lookback: Vec<CacheFingerprint>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct ClaudeCacheTelemetry {
    pub schema_version: u8,
    pub media_present: bool,
    pub session_hash: String,
    pub account_hash: String,
    pub scope_hash: String,
    pub model: String,
    pub thinking_type: String,
    pub thinking_budget: Option<i64>,
    pub thinking_hash: String,
    pub effort: String,
    pub betas: Vec<String>,
    pub speed: String,
    pub service_tier: String,
    pub request_type: String,
    pub base_request_type: String,
    pub attempt: usize,
    pub tools: CacheFingerprint,
    pub system: CacheFingerprint,
    pub history_prefix: CacheFingerprint,
    pub automatic_cache_ttl: Option<String>,
    pub breakpoints: Vec<CacheBreakpoint>,
    pub request_start_unix_ms: Option<i64>,
    pub first_response_byte_unix_ms: Option<i64>,
    pub end_unix_ms: Option<i64>,
}

impl UsageSink {
    pub fn new(observer: Arc<dyn UsageObserver>) -> Self {
        Self(Some(observer), CaptureSink::default(), Arc::default())
    }

    /// This attempt's sink reporting to `observer` instead: the capture, the sent mark
    /// and the noted usage are shared.
    pub(crate) fn observed_by(&self, observer: Arc<dyn UsageObserver>) -> Self {
        Self(Some(observer), self.1.clone(), self.2.clone())
    }

    /// Attach request capture without changing ExecRequest construction sites.
    pub fn with_capture(mut self, capture: CaptureSink) -> Self {
        self.1 = capture;
        self
    }

    /// The attached request capture (upstream request and response logs).
    pub fn capture(&self) -> &CaptureSink {
        &self.1
    }

    /// Whether anyone listens; executors can skip the work otherwise.
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub fn wants_claude_cache(&self) -> bool {
        self.0.as_ref().is_some_and(|o| o.wants_claude_cache())
    }

    pub fn claude_cache(&self, telemetry: ClaudeCacheTelemetry) {
        if let Some(o) = &self.0 {
            o.claude_cache(telemetry);
        }
    }

    pub fn response_body(&self, format: Format, body: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_body(format, body);
        }
    }

    pub fn response_line(&self, format: Format, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_line(format, line);
        }
    }

    /// [`UsageObserver::response_usage_line`].
    pub fn response_usage_line(&self, format: Format, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_usage_line(format, line);
        }
    }

    pub fn request(&self, format: Format, payload: &[u8]) {
        if let Some(o) = &self.0 {
            o.request(format, payload);
        }
    }

    pub fn delegated_executor(&self, executor_type: &str, model: &str) {
        if let Some(o) = &self.0 {
            o.delegated_executor(executor_type, model);
        }
    }

    pub fn publish_failure_with_usage(&self, status: u16, body: &str) {
        if let Some(o) = &self.0 {
            o.publish_failure_with_usage(status, body);
        }
    }

    pub fn request_for(&self, identifier: &str, payload: &[u8]) {
        if let Some(o) = &self.0 {
            o.request_for(identifier, payload);
        }
    }

    pub fn upstream_model(&self, model: &str) {
        if let Some(o) = &self.0 {
            o.upstream_model(model);
        }
    }

    pub fn response_model(&self, model: &str) {
        if let Some(o) = &self.0 {
            o.response_model(model);
        }
    }

    /// [`UsageObserver::response_model_line`].
    pub fn response_model_line(&self, line: &[u8]) {
        if let Some(o) = &self.0 {
            o.response_model_line(line);
        }
    }

    pub fn round_trip_started(&self) {
        self.mark_sent();
        if let Some(o) = &self.0 {
            o.round_trip_started();
        }
    }

    /// The upstream inference request is about to be sent. For executors that report no
    /// [`Self::round_trip_started`].
    pub(crate) fn mark_sent(&self) {
        self.2.sent.store(true, Ordering::Release);
    }

    /// Whether an executor has begun to send the upstream request.
    pub fn sent(&self) -> bool {
        self.2.sent.load(Ordering::Acquire)
    }

    /// Notes `usage` as what the upstream itself last reported, in place of what was noted before.
    pub(crate) fn note_reported(&self, usage: CanonicalUsage) {
        *self.2.reported.lock().unwrap_or_else(PoisonError::into_inner) = Some(usage);
    }

    /// The usage the upstream itself last reported, if the attempt's executor notes it.
    pub fn reported(&self) -> Option<CanonicalUsage> {
        self.2.reported.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Notes that the request names `model`, for an executor that can send another model than
    /// the attempt's. Another name of the same model is not noted: the prices do not know it.
    pub(crate) fn note_model(&self, model: &str) {
        *self.2.model.lock().unwrap_or_else(PoisonError::into_inner) = Some(model.to_owned());
    }

    /// The model the request named upstream, if the attempt's executor notes it.
    pub fn noted_model(&self) -> Option<String> {
        self.2.model.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub fn first_byte(&self) {
        if let Some(o) = &self.0 {
            o.first_byte();
        }
    }

    pub fn token_event(&self, is_token: bool) {
        if let Some(o) = &self.0 {
            o.token_event(is_token);
        }
    }

    pub fn publish(&self) {
        if let Some(o) = &self.0 {
            o.publish();
        }
    }

    pub fn publish_failure(&self, status: u16, body: &str) {
        if let Some(o) = &self.0 {
            o.publish_failure(status, body);
        }
    }

    pub fn usage_required(&self) {
        if let Some(o) = &self.0 {
            o.usage_required();
        }
    }

    /// See [`UsageObserver::discard`].
    pub fn discard(&self) {
        if let Some(o) = &self.0 {
            o.discard();
        }
    }

    /// See [`UsageObserver::upstream_stage`].
    pub fn upstream_stage(&self, stage: UpstreamStage) {
        if let Some(o) = &self.0 {
            o.upstream_stage(stage);
        }
    }
}

impl fmt::Debug for UsageSink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UsageSink").field(&self.enabled()).finish()
    }
}
