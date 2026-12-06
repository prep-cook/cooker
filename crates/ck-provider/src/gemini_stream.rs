// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/gemini_stream.rs
//! Stream helpers of the Gemini-family executors: Go's usage filtering for Gemini event
//! lines (helps.FilterSSEUsageMetadata, JSONPayload) and the Claude `message_start` state of
//! non-Claude upstreams for Claude clients (helps/claude_input_tokens.go, without its local estimate).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::format::Format;
use crate::gostr::trim_space;
use crate::json::{self as gj};
use bytes::Bytes;

/// How long after each remember Go deletes a trace ID (`time.AfterFunc(10*time.Minute)`).
const STOP_MEMORY: Duration = Duration::from_secs(600);

/// One trace ID of Go's process-wide `stopChunkWithoutUsage` map. Every remember
/// schedules its own unconditional delete, and consuming the entry cancels none of them,
/// so an older timer can delete a newer entry.
#[derive(Default)]
struct Trace {
    present: bool,
    deletes: Vec<Instant>,
}

impl Trace {
    /// Runs the deletes due at `now`.
    fn expire(&mut self, now: Instant) {
        let before = self.deletes.len();
        self.deletes.retain(|at| *at > now);
        if self.deletes.len() != before {
            self.present = false;
        }
    }
}

/// Trace IDs whose stop chunk arrived without usage, so the usage chunk that follows
/// keeps its `usageMetadata`.
fn stop_without_usage() -> std::sync::MutexGuard<'static, HashMap<Vec<u8>, Trace>> {
    static MAP: OnceLock<Mutex<HashMap<Vec<u8>, Trace>>> = OnceLock::new();
    MAP.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `rememberStopWithoutUsage`.
fn remember_stop(trace: &[u8], now: Instant) {
    let mut map = stop_without_usage();
    // Timers with nothing left to delete are dropped here, keeping the map bounded by
    // the traces seen in the last ten minutes.
    map.retain(|_, t| {
        t.expire(now);
        !t.deletes.is_empty()
    });
    let entry = map.entry(trace.to_vec()).or_default();
    entry.present = true;
    entry.deletes.push(now + STOP_MEMORY);
}

/// `stopChunkWithoutUsage.Load`, deleting the entry when `consume` is set.
fn take_stop(trace: &[u8], now: Instant, consume: bool) -> bool {
    let mut map = stop_without_usage();
    let Some(entry) = map.get_mut(trace) else {
        return false;
    };
    entry.expire(now);
    let present = entry.present;
    if consume {
        entry.present = false;
    }
    present
}

fn finish_reason(json: &[u8]) -> gj::Res<'_> {
    let reason = gj::get(json, "candidates.0.finishReason");
    if reason.exists() {
        reason
    } else {
        gj::get(json, "response.candidates.0.finishReason")
    }
}

fn has_usage(json: &[u8]) -> bool {
    !json.is_empty()
        && gj::valid(json)
        && (gj::get(json, "usageMetadata").exists() || gj::get(json, "response.usageMetadata").exists())
}

/// `isStopChunkWithoutUsage`.
fn is_stop_without_usage(json: &[u8]) -> bool {
    if json.is_empty() || !gj::valid(json) {
        return false;
    }
    let reason = finish_reason(json);
    if !reason.exists() || trim_space(&reason.bytes()).is_empty() {
        return false;
    }
    !has_usage(json)
}

/// `StripUsageMetadataFromJSON`: non-terminal chunks keep their usage under
/// `cpaUsageMetadata` (top level and `response.`); terminal chunks are untouched.
pub(crate) fn strip_usage_metadata(raw: &[u8]) -> Option<Vec<u8>> {
    let json = trim_space(raw);
    if json.is_empty() || !gj::valid(json) {
        return None;
    }
    let reason = finish_reason(json);
    if reason.exists() && !trim_space(&reason.bytes()).is_empty() {
        return None;
    }
    if !gj::get(json, "usageMetadata").exists() && !gj::get(json, "response.usageMetadata").exists() {
        return None;
    }
    let mut cleaned = json.to_vec();
    for (from, to) in [
        ("usageMetadata", "cpaUsageMetadata"),
        ("response.usageMetadata", "response.cpaUsageMetadata"),
    ] {
        let usage = gj::get(&cleaned, from);
        if usage.exists() {
            let raw = usage.raw().to_vec();
            gj::set_raw(&mut cleaned, to, &raw);
            gj::delete(&mut cleaned, from);
        }
    }
    Some(cleaned)
}

/// `helps.FilterSSEUsageMetadata` over one scanned line (or a multi-line payload).
pub(crate) fn filter_sse_usage_metadata(payload: &[u8]) -> Vec<u8> {
    filter_sse_usage_metadata_at(payload, Instant::now())
}

pub(crate) fn filter_sse_usage_metadata_at(payload: &[u8], now: Instant) -> Vec<u8> {
    if payload.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<Vec<u8>> = payload.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect();
    let mut modified = false;
    let mut found_data = false;
    for line in &mut lines {
        let trimmed = trim_space(line);
        if trimmed.is_empty() || !trimmed.starts_with(b"data:") {
            continue;
        }
        found_data = true;
        let Some(data_index) = find(line, b"data:") else {
            continue;
        };
        let raw = trim_space(&line[data_index + 5..]).to_vec();
        let trace = gj::get(&raw, "traceId").bytes().into_owned();
        if is_stop_without_usage(&raw) && !trace.is_empty() {
            remember_stop(&trace, now);
            continue;
        }
        if !trace.is_empty() && take_stop(&trace, now, false) && has_usage(&raw) {
            take_stop(&trace, now, true);
            continue;
        }
        let Some(cleaned) = strip_usage_metadata(&raw) else {
            continue;
        };
        let mut rebuilt = line[..data_index].to_vec();
        rebuilt.extend_from_slice(b"data:");
        if !cleaned.is_empty() {
            rebuilt.push(b' ');
            rebuilt.extend_from_slice(&cleaned);
        }
        *line = rebuilt;
        modified = true;
    }
    if !modified {
        if !found_data {
            // Raw JSON without an SSE `data:` prefix.
            return strip_usage_metadata(trim_space(payload)).unwrap_or_else(|| payload.to_vec());
        }
        return payload.to_vec();
    }
    lines.join(&b'\n')
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// `helps.JSONPayload`: the JSON object of a line, without its `data:` prefix; `None`
/// for blank lines, `[DONE]`, `event:` lines and anything that is not an object.
pub(crate) fn json_payload(line: &[u8]) -> Option<&[u8]> {
    let mut trimmed = trim_space(line);
    if trimmed.is_empty() || trimmed == b"[DONE]" || trimmed.starts_with(b"event:") {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix(b"data:") {
        trimmed = trim_space(rest);
    }
    (trimmed.first() == Some(&b'{')).then_some(trimmed)
}

/// `ClaudeInputTokenState`: for Claude clients of a non-Claude upstream, finds the first
/// `message_start`. The Go O200kBase estimate of the client's original request for one
/// without input tokens is not migrated (no local tokenizer): it keeps the upstream's counts.
pub(crate) struct ClaudeInputTokens {
    original: Bytes,
    handled: bool,
}

impl ClaudeInputTokens {
    pub(crate) fn new(source: Format, upstream: Format, response: Format, original: Bytes) -> Self {
        let enabled = source == Format::Claude && upstream != Format::Claude && response == Format::Claude;
        Self {
            original,
            handled: !enabled,
        }
    }

    /// The same state estimating `original` instead.
    pub(crate) fn with_original(mut self, original: Bytes) -> Self {
        self.original = original;
        self
    }

    /// The same state, never estimating: `message_start` keeps the upstream's own counts.
    pub(crate) fn disabled(mut self) -> Self {
        self.handled = true;
        self
    }

    /// `state.apply`: patches the first chunk holding a `message_start` event.
    pub(crate) fn apply(&mut self, chunks: &mut [Bytes]) {
        if self.handled {
            return;
        }
        for chunk in chunks.iter_mut() {
            if let Some(updated) = self.apply_chunk(chunk) {
                self.handled = true;
                if let Some(updated) = updated {
                    *chunk = Bytes::from(updated);
                }
                return;
            }
        }
    }

    /// `None` when the chunk has no `message_start`; `Some(None)` when it has one that
    /// stays unchanged.
    fn apply_chunk(&self, chunk: &[u8]) -> Option<Option<Vec<u8>>> {
        let mut line_start = 0;
        while line_start < chunk.len() {
            let line_end = chunk[line_start..]
                .iter()
                .position(|b| *b == b'\n')
                .map_or(chunk.len(), |i| line_start + i);
            let mut content_end = line_end;
            if content_end > line_start && chunk[content_end - 1] == b'\r' {
                content_end -= 1;
            }
            let line = &chunk[line_start..content_end];
            let left = line
                .iter()
                .position(|b| !matches!(b, b' ' | b'\t'))
                .unwrap_or(line.len());
            if line[left..].starts_with(b"data:") {
                let mut payload_offset = left + 5;
                while payload_offset < line.len() && matches!(line[payload_offset], b' ' | b'\t') {
                    payload_offset += 1;
                }
                let mut payload_end = line.len();
                while payload_end > payload_offset && matches!(line[payload_end - 1], b' ' | b'\t') {
                    payload_end -= 1;
                }
                let payload = &line[payload_offset..payload_end];
                if *gj::get(payload, "type").bytes() == *b"message_start" {
                    // No local estimate (no tokenizer): the upstream's own counts stand.
                    return Some(None);
                }
            }
            if line_end == chunk.len() {
                break;
            }
            line_start = line_end + 1;
        }
        None
    }
}
