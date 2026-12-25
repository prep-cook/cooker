// Usage and the served model come from the canonical stream, so this observer keeps only
// telemetry.
//! What the executor reports about one attempt besides its usage.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ck_provider::exec::{ClaudeCacheTelemetry, UpstreamStage, UsageObserver, UsageSink};
use ck_provider::format::Format;

use super::wire::Timings;
use crate::observability::api::Clock;
use crate::observability::usage::UsageQueue;

pub(crate) struct Telemetry {
    pub(super) started: Instant,
    cache: bool,
    state: Mutex<Observed>,
}

#[derive(Default)]
pub(super) struct Observed {
    pub claude_cache: Option<ClaudeCacheTelemetry>,
    ttft: Ttft,
    /// The executor's response arrived: the TTFT of an executor without marks.
    arrived: Option<Duration>,
    pub exchange: Exchange,
    /// The effort of the translated payload, over the client's.
    pub effort: Option<String>,
    /// Go `SetUpstreamModel`, for the substitution warning only.
    pub upstream_model: String,
    /// The upstream stream owes usage (Go `usage_required`).
    pub usage_required: bool,
    /// The served model the executor named, over the response's first.
    pub response_model: Option<String>,
}

impl Observed {
    pub(super) fn ttft(&self) -> Duration {
        if self.ttft.tracked {
            self.ttft.get()
        } else {
            self.arrived.unwrap_or_default()
        }
    }
}

/// The attempt's sink, and what it collects. Nothing listens while the queue refuses
/// records.
pub(crate) fn observe(queue: &UsageQueue, started: Instant) -> (UsageSink, Option<Arc<Telemetry>>) {
    if !queue.accepts() {
        return (UsageSink::default(), None);
    }
    let telemetry = Arc::new(Telemetry {
        started,
        cache: queue.wants_claude_cache(),
        state: Mutex::default(),
    });
    (UsageSink::new(telemetry.clone()), Some(telemetry))
}

impl Telemetry {
    pub(crate) fn arrived(&self) {
        self.lock().arrived.get_or_insert_with(|| self.started.elapsed());
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Observed> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl UsageObserver for Telemetry {
    fn wants_claude_cache(&self) -> bool {
        self.cache
    }

    fn claude_cache(&self, telemetry: ClaudeCacheTelemetry) {
        self.lock().claude_cache = Some(telemetry);
    }

    // Usage and the charge come from the canonical stream alone.
    fn response_body(&self, _: Format, _: &[u8]) {}

    fn response_line(&self, _: Format, _: &[u8]) {}

    fn request(&self, format: Format, payload: &[u8]) {
        self.request_for(format.as_str(), payload);
    }

    fn request_for(&self, identifier: &str, payload: &[u8]) {
        let effort = ck_provider::thinking::extract_translated_reasoning_effort(payload, identifier);
        self.lock().effort = Some(effort);
    }

    fn upstream_model(&self, model: &str) {
        self.lock().upstream_model = model.trim().to_owned();
    }

    fn response_model(&self, model: &str) {
        let model = model.trim();
        // Go `SetResponseModel`: bounded to 128 bytes.
        if !model.is_empty() && model.len() <= 128 {
            self.lock().response_model = Some(model.to_owned());
        }
    }

    fn usage_required(&self) {
        self.lock().usage_required = true;
    }

    fn round_trip_started(&self) {
        self.lock().ttft.start();
    }

    fn first_byte(&self) {
        self.lock().ttft.first_byte();
    }

    fn token_event(&self, is_token: bool) {
        self.lock().ttft.token(is_token);
    }

    fn upstream_stage(&self, stage: UpstreamStage) {
        let now = Instant::now();
        self.lock().exchange.mark(stage, now);
    }
}

/// Go's TTFT marks (`StartResponseTTFT`, `MarkFirstResponseByte`,
/// `ObserveTokenEvent`), taken only when the executor reports them.
#[derive(Default)]
struct Ttft {
    /// The executor reports marks; the server's own approximation is not used.
    tracked: bool,
    start: Option<Instant>,
    ttft: Option<Duration>,
    first_packet: Option<Duration>,
}

impl Ttft {
    fn start(&mut self) {
        self.tracked = true;
        if self.ttft.is_none() && self.start.is_none() {
            self.start = Some(Instant::now());
        }
    }

    fn first_byte(&mut self) {
        self.tracked = true;
        if self.ttft.is_none()
            && let Some(start) = self.start.take()
        {
            self.ttft = Some(start.elapsed());
        }
    }

    fn token(&mut self, is_token: bool) {
        self.tracked = true;
        let Some(start) = self.start.filter(|_| self.ttft.is_none()) else {
            return;
        };
        if !is_token && self.first_packet.is_some() {
            return;
        }
        let elapsed = start.elapsed();
        self.first_packet.get_or_insert(elapsed);
        if is_token {
            self.ttft = Some(elapsed);
            self.start = None;
        }
    }

    /// Go `ttftDuration`: TTFT, else the first packet, else zero.
    fn get(&self) -> Duration {
        self.ttft.or(self.first_packet).unwrap_or_default()
    }
}

/// The upstream exchange's stages as the shared HTTP client reported them. Apart from
/// its start, they describe the last hop sent: a new hop starts over, and what an
/// earlier hop reports late is dropped.
#[derive(Default)]
pub(super) struct Exchange {
    started: Option<Instant>,
    hop: u32,
    connected: Option<Instant>,
    body_sent: Option<Instant>,
    headers: Option<Instant>,
    first_byte: Option<Instant>,
    /// The request went out on a pooled connection; unknown after a dial.
    reused: Option<bool>,
    request_bytes: Option<u64>,
    response_bytes: Option<u64>,
}

impl Exchange {
    fn mark(&mut self, stage: UpstreamStage, now: Instant) {
        match stage {
            UpstreamStage::Started => {
                self.started.get_or_insert(now);
            }
            UpstreamStage::Hop { hop, body } => {
                *self = Self {
                    started: self.started,
                    hop,
                    // A hop without a body sends none; one with a body says how much
                    // once it is handed over.
                    request_bytes: (!body).then_some(0),
                    ..Self::default()
                };
            }
            UpstreamStage::Connected { hop } if hop == self.hop => self.connected = Some(now),
            UpstreamStage::BodySent { hop, bytes } if hop == self.hop => {
                self.body_sent = Some(now);
                self.request_bytes = Some(bytes);
            }
            // An earlier hop's body, taken after its redirect arrived.
            UpstreamStage::Connected { .. } | UpstreamStage::BodySent { .. } => {}
            UpstreamStage::Headers { dialled } => {
                self.headers = Some(now);
                self.reused = (!dialled).then_some(true);
            }
            UpstreamStage::FirstByte => self.first_byte = Some(now),
            UpstreamStage::BodyRead { bytes } => self.response_bytes = Some(bytes),
        }
    }

    /// The record's [`Timings`]: each mark as an offset from the request's arrival.
    pub(super) fn timings(&self, clock: &Clock) -> Timings {
        let accepted = clock.accepted();
        let ms = |at: Option<Instant>| {
            at.map(|at| i64::try_from(at.saturating_duration_since(accepted).as_millis()).unwrap_or(i64::MAX))
        };
        let bytes = |n: Option<u64>| n.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let body = clock.body_received();
        Timings {
            client_body_received_ms: ms(body.map(|(at, _)| at)),
            upstream_started_ms: ms(self.started),
            upstream_connected_ms: ms(self.connected),
            upstream_connection_reused: self.reused,
            upstream_body_sent_ms: ms(self.body_sent),
            upstream_headers_ms: ms(self.headers),
            upstream_first_byte_ms: ms(self.first_byte),
            client_first_byte_ms: ms(clock.response_started()),
            client_request_bytes: bytes(body.map(|(_, n)| n)),
            upstream_request_bytes: bytes(self.request_bytes),
            upstream_response_bytes: bytes(self.response_bytes),
        }
    }

    /// Claude cache telemetry with this attempt's wall-clock marks, number and request type.
    /// `started` and `requested_at_ms` are the attempt's start on both clocks.
    pub(super) fn claude_cache(
        &self,
        mut cache: ClaudeCacheTelemetry,
        (started, requested_at_ms): (Instant, i64),
        latency_ms: i64,
        attempt: usize,
        compaction: bool,
    ) -> ClaudeCacheTelemetry {
        let at = |instant: Option<Instant>| {
            instant.map(|instant| {
                let offset = instant.saturating_duration_since(started).as_millis() as i64;
                requested_at_ms.saturating_add(offset)
            })
        };
        cache.request_start_unix_ms = at(self.started);
        cache.first_response_byte_unix_ms = at(self.first_byte);
        // Completion of this upstream attempt, not the downstream socket flush.
        cache.end_unix_ms = Some(requested_at_ms.saturating_add(latency_ms));
        cache.attempt = attempt;
        if compaction {
            cache.base_request_type = "compaction".into();
            if cache.request_type != "retry" {
                cache.request_type = "compaction".into();
            }
        }
        if attempt > 0 {
            cache.request_type = "retry".into();
        }
        cache
    }
}

/// A fingerprint of the client's system prompt and tool definitions as it sent them
/// (before translation or cloaking, `cache_control` markers included): the first 64
/// bits of a SHA-256 over the raw `tools` and system values, in hex. Requests with the
/// same value share their cacheable prefix up to the messages; a different mode or a
/// subagent shows as another value. Nothing of the text itself is kept. Empty when the
/// body has neither value, or for a format whose system prompt sits among its messages.
/// Cost: one walk over the body's top-level members (large values are skipped by
/// bracket matching; nothing is decoded or copied), SHA-256 over the two values, and
/// one 16-byte string.
// ponytail: Chat Completions, Antigravity and Interactions bodies get none (their system
// prompt is a message or sits in an envelope); add a lookup when a client of theirs
// needs one.
pub(super) fn prompt_prefix(format: Format, body: &[u8]) -> String {
    use sha2::Digest;
    let system: &[&[u8]] = match format {
        Format::Claude => &[b"system"],
        Format::OpenAIResponse | Format::Codex => &[b"instructions"],
        Format::Gemini => &[b"systemInstruction", b"system_instruction"],
        _ => return String::new(),
    };
    let (mut tools, mut instructions) = (None, None);
    ck_provider::json::object_members(body, |key, escaped, value| {
        if !escaped && key == b"tools" {
            tools.get_or_insert(value);
        } else if !escaped && system.contains(&key) {
            instructions.get_or_insert(value);
        }
        tools.is_none() || instructions.is_none()
    });
    if tools.is_none() && instructions.is_none() {
        return String::new();
    }
    let mut hash = sha2::Sha256::new();
    hash.update(b"cpa:prompt-prefix:v1\0");
    for value in [tools, instructions] {
        // Length first, so the boundary between the two values is unambiguous.
        let value = value.unwrap_or_default();
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    let digest = hash.finalize();
    format!("{:016x}", u64::from_be_bytes(digest[..8].try_into().expect("8 bytes")))
}
