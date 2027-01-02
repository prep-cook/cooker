//! What executors share around one attempt: its error, its usage and capture observers, and
//! the request and answer the Antigravity and Devin executors pass inside themselves.
//!
//! Transport-neutral on purpose. Executors own their HTTP clients; nothing here knows
//! about wreq or axum (sdk/cliproxy/executor/types.go).

use std::fmt;
use std::time::Duration;

use bytes::Bytes;
use ck_stream::ScratchLease;
use futures_util::stream::BoxStream;
use http::HeaderMap;

use crate::codec;
use crate::codec::document::{Document, Value};
use crate::format::Format;

mod usage;
pub use usage::{CacheBreakpoint, CacheFingerprint, ClaudeCacheTelemetry, UsageSink};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    /// Generate a response (Messages, Chat Completions, Responses, generateContent).
    Generate,
    CountTokens,
}

/// The authenticated downstream caller. Private request context: it seeds stable
/// per-caller state such as Claude tool aliases and must never be sent upstream.
#[derive(Clone, PartialEq, Eq)]
pub struct Caller {
    /// The configured client key that matched, or empty when client auth is disabled.
    pub principal: String,
    /// Where the key came from: `authorization`, `x-api-key`, `query-key`, ...
    pub source: &'static str,
    /// The access provider that accepted the key (Go gin `accessProvider`): `config-inline`
    /// for a configured client key; empty when access is open.
    pub provider: String,
}

impl fmt::Debug for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caller")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

/// One request as the Antigravity and Devin executors carry it: their contract entry points
/// (`antigravity_exec.rs`, `devin_exec.rs`) build it from the accepted request.
#[derive(Clone)]
pub(crate) struct ExecRequest {
    pub operation: Operation,
    /// Format of the inbound request.
    pub source_format: Format,
    /// Format the client expects back.
    pub response_format: Format,
    /// Model named by the client, trimmed.
    pub requested_model: String,
    /// Model after alias resolution, sent upstream.
    pub model: String,
    /// Inbound body exactly as received.
    pub original_body: Bytes,
    /// Body in `source_format`, after request-level rewrites (payload rules) but before
    /// any translation. The executor translates it.
    pub body: Bytes,
    /// The client asked for a stream. The upstream mode is the executor's decision.
    pub stream: bool,
    /// Alternate operation from `alt` / `$alt` (for example `responses/compact`).
    pub alt: Option<String>,
    /// Session key for affinity and provider session identity, when one was derived:
    /// Go `ExtractSessionID` (see `crate::session`). Explicit client sessions carry
    /// their family prefix (`claude:`, `codex:`, `header:`, `pck:`, ...); `derived:<id>`
    /// means Go's `derived_session_id` metadata is `<id>`; `msg:` is the first-messages
    /// hash.
    pub session: Option<String>,
    /// Go `execution_session_id` metadata: a long-lived execution session that outlives
    /// one HTTP request. Set only by transports that own such a session (the Responses
    /// WebSocket uses its connection's session ID); `None` for ordinary HTTP routes.
    /// Provider replay caches (Codex and Kimi reasoning replay) key on
    /// `execution:<id>` before falling back to payload or header identity.
    pub execution_session: Option<String>,
    /// Go `derived_session_id` metadata (`ctx:v1:<sha256>`, from
    /// `crate::session::derive_id`): set only when the request carries no explicit
    /// session signal and no execution session, exactly when Go's `session.Enrich` sets
    /// it. Go `helps.ProviderSessionUUID` falls back to it after the execution session.
    pub derived_session: Option<String>,
    /// Go `request_path` metadata (gin `FullPath()`): the matched route template, for
    /// example `/v1/chat/completions` or `/v1beta/models/*action`; the URI path when no
    /// route matched; empty for internal executions. Pass it to
    /// `crate::payload::Request::request_path` (the `disable-image-generation: chat`
    /// gate keeps image generation on `/v1/images/*`).
    pub request_path: String,
    /// Inbound headers. Executors forward only what their provider profile allows.
    /// Contains client credentials: never log or forward wholesale.
    pub headers: HeaderMap,
    /// Go `cliproxyauth.ResolvedModelInfo(req)`: the model capabilities the dispatch
    /// loop bound to this attempt for the selected credential and upstream model (Go
    /// `attachResolvedExecutionModelInfo`, sdk/cliproxy/auth/api_key_model_capabilities.go).
    /// `None` when Go binds nothing; executors then fall back to the registry lookup
    /// (`crate::registry::lookup_model`), as Go's helpers do. Callers outside the
    /// dispatch loop set `None`.
    pub resolved_model: Option<ResolvedModel>,
    /// Usage accounting for this attempt (Go's per-executor `UsageReporter`), fed the
    /// upstream payloads Go parses. `UsageSink::default()` is a no-op.
    pub usage: UsageSink,
}

/// Receives the upstream payloads Go's executors feed their usage reporter.
pub trait UsageObserver: Send + Sync {
    fn wants_claude_cache(&self) -> bool {
        false
    }
    /// Content-free Claude cache facts, taken after every request rewrite.
    fn claude_cache(&self, telemetry: ClaudeCacheTelemetry) {
        let _ = telemetry;
    }
    /// The translated payload sent upstream in `format` (Go
    /// `SetTranslatedReasoningEffort`: the record's `reasoning_effort`).
    fn request(&self, format: Format, payload: &[u8]);
    /// [`UsageObserver::request`] where Go passes an executor identifier instead of a
    /// format (Kimi passes `kimi`).
    fn request_for(&self, identifier: &str, payload: &[u8]) {
        let _ = (identifier, payload);
    }
    /// Go `SetUpstreamModel`: the model the upstream is expected to serve, for the
    /// substitution warning only.
    fn upstream_model(&self, model: &str) {
        let _ = model;
    }
    /// Go `SetResponseModel`: the served model, unless a terminal event fixed it.
    fn response_model(&self, model: &str) {
        let _ = model;
    }
    /// Go `StartResponseTTFT`: the upstream request is being sent.
    fn round_trip_started(&self) {}
    /// Go `MarkFirstResponseByte`: the first upstream body byte arrived.
    fn first_byte(&self) {}
    /// Go `ObserveTokenEvent`: an upstream frame arrived; `is_token` when it carried
    /// output (Codex SSE marks TTFT at the first token, the first frame as fallback).
    fn token_event(&self, is_token: bool) {
        let _ = is_token;
    }
    /// The Go path has no `EnsurePublished`: an attempt that ends without reported
    /// usage (a reported body, or a stream line carrying usage) publishes nothing
    /// unless it fails.
    fn usage_required(&self) {}
    /// The attempt's upstream exchange reached `stage` now. Not in Go: cooker adds
    /// these timings and sizes to the usage record.
    fn upstream_stage(&self, stage: UpstreamStage) {
        let _ = stage;
    }
}

/// A stage of one upstream exchange, as the shared HTTP client sees it
/// (`crate::proxy::send_routed`). A redirect sends the request again: `Started`
/// comes once, `Hop`, `Connected` and `BodySent` for each hop, the rest for the final
/// response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpstreamStage {
    /// The exchange is about to send its first request.
    Started,
    /// Hop `hop` (0 for the request, then one per redirect followed) is about to be
    /// sent, with a request body when `body`: what an earlier hop measured no longer
    /// applies. `Connected` and `BodySent` name their hop, because the client may still
    /// take an earlier hop's body after its redirect arrived.
    Hop { hop: u32, body: bool },
    /// The client has a connection, new or pooled, and has started writing the
    /// request: it asked for the body for the first time. `Connected` and `BodySent`
    /// come only from a hop that speaks HTTP/1.1 and sends a body.
    Connected { hop: u32 },
    /// The client took the last of the request body, `bytes` in all, into its write
    /// buffer. Handed to the transport is not acknowledged by the peer: the client's
    /// own buffer (it takes another 64 KiB piece while it holds less than 408 KiB, so
    /// under 472 KiB) and the kernel's socket buffer may still hold the end of the body,
    /// and nothing here learns when the peer received it.
    BodySent { hop: u32, bytes: u64 },
    /// The final response head arrived. `dialled`: a connection was dialled while the
    /// request waited for one. The client may still have sent it on a pooled connection
    /// that came free first, so only `false` says which connection served it: a pooled
    /// one.
    Headers { dialled: bool },
    /// The first response body bytes arrived.
    FirstByte,
    /// The response body ended or was dropped after `bytes`, as received (before any
    /// content decoding).
    BodyRead { bytes: u64 },
}

impl ExecRequest {
    /// Optional per-call wire capture, independent of usage accounting. Capture
    /// the handle before spawning a stream task; clones retain the same observer.
    pub fn capture(&self) -> &CaptureSink {
        self.usage.capture()
    }
}

/// Go helps.UpstreamRequestLog. Credentials and bodies intentionally have no
/// Debug implementation. The observer owns Go's masking and formatting policy.
#[derive(Default)]
pub struct UpstreamRequest<'a> {
    pub url: &'a str,
    pub method: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
    pub provider: &'a str,
    pub auth_id: &'a str,
    pub auth_label: &'a str,
    pub auth_type: &'a str,
    pub auth_value: &'a str,
}

pub enum CaptureEvent<'a> {
    Request(UpstreamRequest<'a>),
    ResponseMetadata(u16, &'a [(String, String)]),
    ResponseError(&'a str),
    ResponseChunk(&'a [u8]),
    WebsocketRequest(UpstreamRequest<'a>),
    WebsocketHandshake(u16, &'a [(String, String)]),
    WebsocketResponse(&'a [u8]),
    WebsocketError { stage: &'a str, error: &'a str },
}

pub trait CaptureObserver: Send + Sync {
    fn record(&self, event: CaptureEvent<'_>);
    /// [`CaptureEvent::Request`] for a body the caller already holds as [`Bytes`]: an
    /// observer that keeps the body may keep this handle instead of a copy of it.
    fn record_request(&self, info: UpstreamRequest<'_>, body: &Bytes) {
        self.record(CaptureEvent::Request(UpstreamRequest {
            body: &body[..],
            ..info
        }));
    }
    /// Whether response events are kept right now (Go's `requestLogCaptureEnabled`).
    /// An observer that drops them while logging is off says so, so executors need not
    /// buffer data that exists only to be logged.
    fn logs_responses(&self) -> bool {
        true
    }
}

/// Default no-op; providers call this at Go's logging_helpers call sites.
#[derive(Clone, Default)]
pub struct CaptureSink(Option<std::sync::Arc<dyn CaptureObserver>>);

impl CaptureSink {
    pub fn new(observer: std::sync::Arc<dyn CaptureObserver>) -> Self {
        Self(Some(observer))
    }
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }
    /// Whether response chunks reach a log now: an observer is attached and keeps them.
    pub fn logs_responses(&self) -> bool {
        self.0.as_ref().is_some_and(|observer| observer.logs_responses())
    }
    pub fn record(&self, event: CaptureEvent<'_>) {
        if let Some(observer) = &self.0 {
            observer.record(event);
        }
    }
    /// [`CaptureObserver::record_request`].
    pub fn record_request(&self, info: UpstreamRequest<'_>, body: &Bytes) {
        if let Some(observer) = &self.0 {
            observer.record_request(info, body);
        }
    }
}

/// Capabilities bound to one execution attempt (Go `*registry.ModelInfo` stored under a
/// request metadata key).
#[derive(Debug, Clone)]
pub struct ResolvedModel {
    /// Go's `modelconfig.ResolveModelInfo` snapshot for configured API-key models (the
    /// static definition of the suffix-free upstream name, renamed to it, typed for the
    /// provider, configured thinking normalized, never user-defined), or the static
    /// Codex plan catalog entry for Codex OAuth. `info.raw` carries `is_compat` and
    /// `support_configuration_update` when set; `info.is_compat()` is Go's
    /// `helps.APIKeyModelIsCompat`.
    pub info: crate::registry::ModelInfo,
    pub source: ResolvedSource,
}

impl ResolvedModel {
    /// Go `ModelInfo.IsCompat` of the bound model (`helps.APIKeyModelIsCompat`).
    pub fn is_compat(&self) -> bool {
        self.info.is_compat()
    }
}

/// Which request metadata key Go stores the binding under. Go's `ResolvedModelInfo`
/// reads either; `ResolvedAPIKeyModelInfo` reads only [`ResolvedSource::ApiKey`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedSource {
    /// `cliproxy.resolved_api_key_model_info`: a configured API-key model (any
    /// family, OpenAI compatibility included) or an unlisted Codex API-key model.
    ApiKey,
    /// `cliproxy.resolved_codex_oauth_model_info`: a Codex OAuth credential's plan
    /// catalog model.
    CodexOAuth,
    /// Another credential's model from the pinned request registry.
    Registered,
}

/// One framed unit of a streaming response (for SSE: one complete event).
/// An `Err` item is terminal: consumers stop polling after it.
pub type ExecStream = BoxStream<'static, Result<Bytes, ExecError>>;

pub enum ResponseBody {
    Buffered(Bytes),
    Stream(ExecStream),
}

/// The answer to an [`ExecRequest`], which the caller feeds a response ingress.
pub(crate) struct ExecResponse {
    pub status: u16,
    /// Upstream headers. The server decides which, if any, reach the client.
    pub headers: HeaderMap,
    pub body: ResponseBody,
}

/// What a failure says about the attempt, for retry and cooldown decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureScope {
    /// The request itself is bad; retrying with another credential will not help.
    Request,
    /// This credential cannot serve this model right now.
    Model,
    /// This credential is unusable right now (auth, quota, upstream fault).
    Credential,
    /// This credential is out of quota, even if the upstream did not use HTTP 429.
    CredentialQuotaExhausted,
    /// An upstream service failure that should route like a 503 without changing its reported status.
    UpstreamUnavailable,
    /// Connection/transport lifecycle fault: may fail over, must not cool credentials.
    Transport,
    /// Upstream web protection refused the caller, not the credential.
    UpstreamClientBlock,
    /// A successful response could not be decoded here. Failover is allowed without cooling.
    ResponseDecode,
}

/// Why cooker itself ended an exchange's stream. Retry decisions read this, never the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamFailure {
    StoreFull,
    StorageExhausted,
    StorageIo,
    Gone,
    /// A gateway defect, which another credential would meet too.
    Defect,
    /// The producer task panicked; another attempt may succeed.
    ProducerPanic,
    /// The client left or cancelled.
    Cancelled,
    Shutdown,
}

#[derive(Debug, Clone)]
pub struct ExecError {
    pub status: u16,
    pub scope: FailureScope,
    /// Upstream error body (bounded), or a message for locally generated errors.
    pub body: Bytes,
    /// Upstream response headers, for the scheduler and passthrough policy. The server
    /// never emits these by default. Boxed: errors are the cold path.
    pub headers: Box<HeaderMap>,
    /// Scheduler hint parsed from upstream. Not permission to send `Retry-After` downstream.
    pub retry_after: Option<Duration>,
    /// Send status, body and filtered headers to the client unchanged instead of the
    /// route's normal error shape (claude_executor_fast_error.go).
    pub direct: bool,
    /// Headers this error hands the client under `requests.passthrough-headers` (Go
    /// `ErrorMessage.Addon`, filled only from errors with `Headers()`: Codex and xAI
    /// WebSocket error frames and stream bootstrap failures). `headers` stays the
    /// classification copy and is never sent, except as a `direct` response's headers.
    pub addon: Option<Box<HeaderMap>>,
    /// `body` is an upstream response's message rather than text this process wrote. Routes
    /// that hide local detail from clients (Anthropic) show upstream messages only.
    pub upstream: bool,
    /// Set by [`Self::stream`] only.
    pub stream_failure: Option<StreamFailure>,
    /// An upstream failure event’s detail and log identifiers. Their values do not affect routing.
    pub reported_error: Option<Box<crate::reported_error::ReportedError>>,
}

impl ExecError {
    pub fn local(status: u16, scope: FailureScope, message: impl Into<String>) -> Self {
        Self {
            status,
            scope,
            body: Bytes::from(message.into()),
            headers: Box::default(),
            retry_after: None,
            direct: false,
            addon: None,
            upstream: false,
            stream_failure: None,
            reported_error: None,
        }
    }

    /// The failure of a stream cooker itself ended.
    pub fn stream(cause: StreamFailure) -> Self {
        let (status, scope, code) = match cause {
            StreamFailure::StoreFull | StreamFailure::StorageExhausted | StreamFailure::StorageIo => {
                (503, FailureScope::Request, "stream.storage_exhausted")
            }
            StreamFailure::Gone => (410, FailureScope::Request, "stream.gone"),
            StreamFailure::Defect => (500, FailureScope::Request, "stream.producer_lost"),
            StreamFailure::ProducerPanic => (502, FailureScope::Transport, "stream.producer_lost"),
            // ponytail: no protocol names a status for a cancel or shutdown before the first
            // byte; 499 and 503 say them until one does.
            StreamFailure::Cancelled => (499, FailureScope::Request, "stream.cancelled"),
            StreamFailure::Shutdown => (503, FailureScope::Request, "stream.shutdown"),
        };
        Self {
            stream_failure: Some(cause),
            ..Self::local(status, scope, code)
        }
    }

    /// The failure of the stream store.
    pub fn stored(error: &ck_stream::Error) -> Self {
        Self::stream(match error {
            ck_stream::Error::StoreFull => StreamFailure::StoreFull,
            ck_stream::Error::StorageExhausted => StreamFailure::StorageExhausted,
            ck_stream::Error::Io(_) => StreamFailure::StorageIo,
            ck_stream::Error::Gone => StreamFailure::Gone,
            _ => StreamFailure::Defect,
        })
    }

    /// Marks an error built from an upstream response.
    pub fn from_upstream(mut self) -> Self {
        self.upstream = true;
        self
    }
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({:?}): {}",
            self.status,
            self.scope,
            String::from_utf8_lossy(&self.body)
        )
    }
}

impl std::error::Error for ExecError {}

/// The client's protocol, as `Format` names it.
pub(crate) fn source(doc: &Document) -> codec::Result<Format> {
    let x = doc.required(doc.root(), "x_ck")?;
    let protocol = doc.required(x, "original_protocol")?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name)? {
            return Ok(format);
        }
    }
    Err(codec::Error::Schema)
}

/// Whether the client streams, which picks Go's stream or non-stream body rules: as its
/// `stream` member says. A Gemini client states it only in its route, which the request
/// handle does not carry, so it counts as streaming.
pub(crate) fn streaming(doc: &Document) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(source(doc)? == Format::Gemini),
    }
}

/// The request's `model`: the client's model, or a Gemini client's URL model.
pub(crate) fn requested_model(doc: &Document) -> codec::Result<String> {
    let mut chars = doc.chars(doc.required(doc.root(), "model")?)?;
    let mut model = String::new();
    while let Some(c) = chars.next_scalar()? {
        model.push(c);
    }
    Ok(model.trim().to_owned())
}

/// The encoded upload as one body; the HTTP client takes ownership of it.
pub(crate) fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A failure before anything was sent: a storage failure maps by its inner error;
/// anything else is a gateway defect, since the request passed this destination's fence.
pub(crate) fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(
            error @ (ck_stream::Error::StoreFull
            | ck_stream::Error::StorageExhausted
            | ck_stream::Error::Io(_)
            | ck_stream::Error::Gone),
        ) => ExecError::stored(&error),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_failure_keeps_its_cause_apart_from_its_code() {
        let defect = ExecError::stored(&ck_stream::Error::Closed);
        let panic = ExecError::stream(StreamFailure::ProducerPanic);
        assert_eq!(defect.body, panic.body);
        assert_eq!((defect.status, defect.scope), (500, FailureScope::Request));
        assert_eq!((panic.status, panic.scope), (502, FailureScope::Transport));
        assert_ne!(defect.stream_failure, panic.stream_failure);

        let full = encoding(codec::Error::Storage(ck_stream::Error::StoreFull));
        let quota = encoding(codec::Error::Storage(ck_stream::Error::StorageExhausted));
        assert_eq!(full.body, quota.body);
        assert_eq!(full.stream_failure, Some(StreamFailure::StoreFull));
        assert_eq!(quota.stream_failure, Some(StreamFailure::StorageExhausted));

        let io = ExecError::stored(&ck_stream::Error::Io(std::io::Error::other("storage")));
        assert_eq!((io.status, io.stream_failure), (503, Some(StreamFailure::StorageIo)));
        let gone = encoding(codec::Error::Storage(ck_stream::Error::Gone));
        assert_eq!((gone.status, gone.stream_failure), (410, Some(StreamFailure::Gone)));
        assert_eq!(encoding(codec::Error::Schema).stream_failure, None);
    }

    #[test]
    fn execution_streaming_prefers_the_member_then_the_client_protocol() {
        use crate::codec::source::Source;
        let directory = std::env::temp_dir().join(format!("ck-exec-streaming-{}", uuid::Uuid::new_v4()));
        let mut cfg = ck_stream::Config::new(directory.clone());
        cfg.pool_bytes = Some(8 * ck_stream::FRAME_BYTES);
        cfg.max_event_bytes = ck_stream::FRAME_BYTES;
        cfg.header_slots = 4;
        cfg.workers = 1;
        let store = ck_stream::Store::with_clock(cfg, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
        let mut writer = store.create().unwrap();
        for (json, expected) in [
            (r#"{"x_ck":{"original_protocol":"gemini"}}"#, true),
            (r#"{"x_ck":{"original_protocol":"responses"}}"#, false),
            (r#"{"stream":false,"x_ck":{"original_protocol":"gemini"}}"#, false),
            (r#"{"stream":true}"#, true),
        ] {
            let mut raw = Source::new(&mut writer).unwrap();
            raw.push_bytes(&mut writer, json.as_bytes()).unwrap();
            let doc = Document::parse(&mut writer, raw, 4096).unwrap();
            assert_eq!(streaming(&doc).unwrap(), expected, "{json}");
        }
        drop(writer);
        drop(store);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
