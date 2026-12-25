//! Adapts Go-shaped stream translators to the [`StreamTranslator`] contract.
//!
//! Go executors read upstream bodies line by line and call the translator per line (or,
//! for OpenAI-compatible upstreams, per SSE frame). Translators return chunks, which the
//! client's route handler then frames. Here every framed upstream event is turned back
//! into the lines the Go executor would have passed, each goes through the Go-shaped
//! [`GoStream`], and each chunk is framed the way that client's Go handler writes it, so
//! the bytes returned are the bytes the client receives.

use crate::format::Format;
use crate::xlate::{Error, StreamTranslator};
use bytes::Bytes;

#[cfg(test)]
mod tests;

/// One Go `ResponseStreamTransform` with its request-local state.
#[doc(hidden)]
pub trait GoStream: Send {
    /// One upstream line (no terminator) in, zero or more Go chunks out.
    fn line(&mut self, line: &[u8]) -> Result<Vec<Vec<u8>>, Error>;
    /// Go's `ToolInputError() != nil` on the translator state.
    fn tool_input_failed(&self) -> bool {
        false
    }
    /// Go's `FinalizeToolInput()`.
    fn finalize_tool_input(&mut self) -> Vec<Vec<u8>> {
        vec![]
    }
    /// Go's `CanFinalizeResponseStream()`.
    fn can_finalize_response_stream(&self) -> bool {
        false
    }
    /// Leave out the usage counts Go fills with defaults or derives; only counts the upstream
    /// sent stay. Translators whose usage objects hold no defaults ignore it.
    fn report_usage_only(&mut self) {}
    /// Before a terminal error: chunks a translator held back from a normal stream, such as
    /// usage reported since its last usage event under [`GoStream::report_usage_only`].
    fn flush_before_error(&mut self) -> Vec<Vec<u8>> {
        vec![]
    }
}

/// bufio.ScanLines over one event: split on `\n`, drop one trailing `\r` per line, and
/// no empty token after a final newline.
pub(crate) fn scan_lines(event: &[u8]) -> impl Iterator<Item = &[u8]> {
    let body = event.strip_suffix(b"\n").unwrap_or(event);
    let empty = event.is_empty();
    body.split(|&c| c == b'\n')
        .filter(move |_| !empty)
        .map(|line| line.strip_suffix(b"\r").unwrap_or(line))
}

/// How the client's Go handler writes one translator chunk. Go's stream layer drops
/// empty chunks before any handler sees them (handlers_stream.go).
pub fn frame(client: Format, chunk: &[u8]) -> Option<Vec<u8>> {
    if chunk.is_empty() {
        return None;
    }
    match client {
        // openai_handlers.go: `data: %s\n\n`. gemini_handlers.go writes the same for the
        // default (no `alt`) streaming mode.
        Format::OpenAI | Format::Gemini => {
            let mut out = Vec::with_capacity(chunk.len() + 8);
            out.extend_from_slice(b"data: ");
            out.extend_from_slice(chunk);
            out.extend_from_slice(b"\n\n");
            Some(out)
        }
        // interactions_handlers.go: empty chunks are dropped, chunks that already carry
        // SSE fields are written as is, and a missing blank line is added.
        Format::Interactions => {
            let trimmed = crate::xlate::common::trim_space(chunk);
            let mut out = vec![];
            if !(trimmed.starts_with(b"event:") || trimmed.starts_with(b"data:")) {
                out.extend_from_slice(b"data: ");
            }
            out.extend_from_slice(chunk);
            if !chunk.ends_with(b"\n\n") {
                out.extend_from_slice(b"\n\n");
            }
            Some(out)
        }
        // Claude translators emit complete SSE events; Responses chunks are joined per
        // upstream event by `join_responses_frames`.
        _ => Some(chunk.to_vec()),
    }
}

fn responses_client(client: Format) -> bool {
    matches!(client, Format::OpenAIResponse | Format::Codex)
}

/// Go's responsesSSEFramer.WriteChunk/Flush joining and emission rules
/// (openai_responses_handlers.go): line chunks are joined into frames, a valid data-only
/// frame closes before the next `data:` line, and every frame ends with a blank line.
///
/// For executors that pass upstream Responses lines through untranslated: `write` each
/// chunk, then `flush` at the end of the stream and before writing a terminal error (Go
/// flushes in both places; an incomplete or invalid pending frame is dropped).
// ponytail: repairFrame (private-event filtering, completed-output and error repair,
// terminal tracking) is route logic and stays with the Responses route in ck-server.
#[derive(Default)]
pub struct ResponsesFramer {
    pending: Vec<u8>,
}

fn has_field(chunk: &[u8], prefix: &[u8]) -> bool {
    chunk
        .split(|&c| c == b'\n')
        .any(|line| crate::xlate::common::trim_space(line).starts_with(prefix))
}

/// responsesSSEDataLinesValid: no data, `[DONE]`, or one valid JSON payload.
fn data_lines_valid(chunk: &[u8]) -> bool {
    let mut payload: Option<Vec<u8>> = None;
    for line in chunk.split(|&c| c == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(data) = crate::xlate::common::trim_space(line).strip_prefix(b"data:") {
            match &mut payload {
                Some(p) => {
                    p.push(b'\n');
                    p.extend_from_slice(crate::xlate::common::trim_space(data));
                }
                None => payload = Some(crate::xlate::common::trim_space(data).to_vec()),
            }
        }
    }
    data_payload_valid(payload)
}

fn data_payload_valid(payload: Option<Vec<u8>>) -> bool {
    let Some(payload) = payload else {
        return true;
    };
    let payload = crate::xlate::common::trim_space(&payload);
    payload.is_empty() || payload == b"[DONE]" || crate::json::std_valid(payload)
}

fn starts_new_data_frame(pending: &[u8], chunk: &[u8]) -> bool {
    let trimmed = crate::xlate::common::trim_space(pending);
    if trimmed.is_empty()
        || has_field(trimmed, b"event:")
        || !has_field(trimmed, b"data:")
        || !data_lines_valid(trimmed)
    {
        return false;
    }
    let start = chunk
        .iter()
        .position(|c| !matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(chunk.len());
    chunk[start..].starts_with(b"data:")
}

/// responsesSSENeedsLineBreak: a field line appended to an unterminated line.
fn needs_line_break(pending: &[u8], chunk: &[u8]) -> bool {
    if pending.is_empty() || chunk.is_empty() || pending.ends_with(b"\n") || pending.ends_with(b"\r") {
        return false;
    }
    if chunk[0] == b'\n' || chunk[0] == b'\r' {
        return false;
    }
    let start = chunk
        .iter()
        .position(|c| !matches!(c, b' ' | b'\t'))
        .unwrap_or(chunk.len());
    let trimmed = &chunk[start..];
    !trimmed.is_empty()
        && [&b"data:"[..], b"event:", b"id:", b"retry:", b":"]
            .iter()
            .any(|p| trimmed.starts_with(p))
}

fn frame_len(chunk: &[u8]) -> usize {
    let lf = chunk.windows(2).position(|w| w == b"\n\n");
    let crlf = chunk.windows(4).position(|w| w == b"\r\n\r\n");
    match (lf, crlf) {
        (None, None) => 0,
        (None, Some(c)) => c + 4,
        (Some(l), None) => l + 2,
        (Some(l), Some(c)) => {
            if l < c {
                l + 2
            } else {
                c + 4
            }
        }
    }
}

fn can_emit_without_delimiter(chunk: &[u8]) -> bool {
    let trimmed = crate::xlate::common::trim_space(chunk);
    let needs_more_data = has_field(trimmed, b"event:") && !has_field(trimmed, b"data:");
    !trimmed.is_empty()
        && !needs_more_data
        && has_field(trimmed, b"event:")
        && has_field(trimmed, b"data:")
        && data_lines_valid(trimmed)
}

/// writeResponsesSSEChunk: the frame, then whatever completes its blank line.
fn terminated(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.is_empty() {
        return None;
    }
    let mut out = frame.to_vec();
    if !(frame.ends_with(b"\n\n") || frame.ends_with(b"\r\n\r\n")) {
        out.extend_from_slice(if frame.ends_with(b"\r\n") {
            b"\r\n"
        } else if frame.ends_with(b"\n") {
            b"\n"
        } else {
            b"\n\n"
        });
    }
    Some(out)
}

impl ResponsesFramer {
    /// WriteChunk: the frames this chunk completes, each ending in a blank line.
    pub fn write(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let mut out = vec![];
        self.write_into(chunk, &mut out);
        out.into_iter().map(Bytes::from).collect()
    }

    /// Flush: the pending frame when it carries valid data; otherwise nothing.
    pub fn flush(&mut self) -> Vec<Bytes> {
        let mut out = vec![];
        self.flush_into(&mut out);
        out.into_iter().map(Bytes::from).collect()
    }

    fn write_into(&mut self, chunk: &[u8], out: &mut Vec<Vec<u8>>) {
        if chunk.is_empty() {
            return;
        }
        if starts_new_data_frame(&self.pending, chunk) {
            out.extend(terminated(&self.pending));
            self.pending.clear();
        }
        if needs_line_break(&self.pending, chunk) {
            self.pending.push(b'\n');
        }
        self.pending.extend_from_slice(chunk);
        loop {
            let n = frame_len(&self.pending);
            if n == 0 {
                break;
            }
            out.extend(terminated(&self.pending[..n]));
            self.pending.drain(..n);
        }
        if crate::xlate::common::trim_space(&self.pending).is_empty() {
            self.pending.clear();
            return;
        }
        if can_emit_without_delimiter(&self.pending) {
            out.extend(terminated(&self.pending));
            self.pending.clear();
        }
    }

    fn flush_into(&mut self, out: &mut Vec<Vec<u8>>) {
        let pending = std::mem::take(&mut self.pending);
        let trimmed = crate::xlate::common::trim_space(&pending);
        if !trimmed.is_empty() && has_field(trimmed, b"data:") && data_lines_valid(trimmed) {
            out.extend(terminated(&pending));
        }
    }
}

struct Framed {
    client: Format,
    upstream: Format,
    inner: Box<dyn GoStream>,
    responses: ResponsesFramer,
    /// Interactions upstreams: the lines of the SSE frame being read.
    frame: Vec<u8>,
    /// Nesting of the requests the translator reads.
    request_levels: usize,
    /// Nesting of everything read from upstream so far (state the translator retains).
    seen: crate::xlate::Depth,
    /// A stack reservation that failed in `finalize_tool_input`; the stream is broken.
    failed: Option<Error>,
    options: StreamOptions,
}

/// A transform applied to each translated chunk ([`StreamOptions::chunk`]).
pub type ChunkHook = fn(&[u8]) -> Vec<u8>;

/// How a Go executor drives a pair's stream translator beyond reading lines; see
/// [`crate::xlate::stream_with`].
#[derive(Clone, Copy, Default)]
pub struct StreamOptions {
    /// Each event is one Go translator call, newlines included, as Go's AI Studio
    /// executor passes every relay chunk and its Antigravity executor every payload.
    pub whole_events: bool,
    /// Applied to every chunk the translator returns for an event, before the client's
    /// framing (AI Studio's `ensureColonSpacedJSON`). The tool-input finalization is
    /// written without it, as Go's `EndApplyPatchStream` does.
    pub chunk: Option<ChunkHook>,
    /// Usage objects carry only the counts the upstream sent, with no zero defaults, for an
    /// answer whose usage the canonical stream accounts ([`GoStream::report_usage_only`]).
    pub reported_usage: bool,
}

/// geminiInteractionsSSEPayload (gemini_executor.go): a JSON frame as is, else its
/// non-empty, non-`[DONE]` `data:` payloads joined with newlines. Public for the Gemini
/// executor's usage reporting, which observes the same payload per frame.
pub fn interactions_frame_payload(frame: &[u8]) -> Vec<u8> {
    let trimmed = crate::xlate::common::trim_space(frame);
    if trimmed.starts_with(b"{") {
        return trimmed.to_vec();
    }
    let mut payload = vec![];
    for line in frame.split(|&c| c == b'\n') {
        let Some(data) = crate::xlate::common::trim_space(line).strip_prefix(b"data:") else {
            continue;
        };
        let data = crate::xlate::common::trim_space(data);
        if data.is_empty() || data == b"[DONE]" {
            continue;
        }
        if !payload.is_empty() {
            payload.push(b'\n');
        }
        payload.extend_from_slice(data);
    }
    payload
}

/// geminiInteractionsSSEDone: a `[DONE]` frame or data line, or an `event: done` line.
fn interactions_frame_done(frame: &[u8]) -> bool {
    if crate::xlate::common::trim_space(frame) == b"[DONE]" {
        return true;
    }
    let mut done_event = false;
    for line in frame.split(|&c| c == b'\n') {
        let line = crate::xlate::common::trim_space(line);
        // strings.EqualFold: no letter of "event: done" has a non-ASCII fold partner.
        if line.eq_ignore_ascii_case(b"event: done") {
            done_event = true;
        } else if let Some(data) = line.strip_prefix(b"data:")
            && crate::xlate::common::trim_space(data) == b"[DONE]"
        {
            return true;
        }
    }
    done_event
}

/// Go's OpenAI-compatible executor joins a frame's `data:` lines with `\n` and passes the
/// result as one translator line, so for OpenAI upstreams a line that does not start an
/// SSE field continues the previous line.
fn openai_lines(event: &[u8]) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = vec![];
    for line in scan_lines(event) {
        let field = [&b"data:"[..], b"event:", b"id:", b"retry:", b":"]
            .iter()
            .any(|p| line.trim_ascii_start().starts_with(p));
        match out.last_mut() {
            Some(previous) if !field && !line.is_empty() && previous.starts_with(b"data:") => {
                previous.push(b'\n');
                previous.extend_from_slice(line);
            }
            _ => out.push(line.to_vec()),
        }
    }
    out
}

impl Framed {
    fn framed(&mut self, chunks: Vec<Vec<u8>>) -> Vec<Bytes> {
        if responses_client(self.client) {
            let mut out = vec![];
            for chunk in &chunks {
                self.responses.write_into(chunk, &mut out);
            }
            return out.into_iter().map(Bytes::from).collect();
        }
        chunks
            .iter()
            .filter_map(|c| frame(self.client, c))
            .map(Bytes::from)
            .collect()
    }
}

impl StreamTranslator for Framed {
    fn flush_frames(&mut self) -> Vec<Bytes> {
        let chunks = self.inner.flush_before_error();
        let mut out = self.framed(chunks);
        out.extend(self.responses.flush());
        out
    }

    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, Error> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        self.seen.feed(event);
        crate::xlate::deep_stack(self.levels(), || self.translate(event))
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, Error> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        crate::xlate::deep_stack(self.levels(), || self.finish_frames())
    }

    fn tool_input_failed(&self) -> bool {
        self.inner.tool_input_failed()
    }

    fn can_finalize_response_stream(&self) -> bool {
        self.failed.is_none() && self.inner.can_finalize_response_stream()
    }

    /// A stack that cannot be reserved emits nothing; every later `event` and `finish`
    /// then returns that error.
    fn finalize_tool_input(&mut self) -> Vec<Bytes> {
        if self.failed.is_some() {
            return vec![];
        }
        let finalized = crate::xlate::deep_stack(self.levels(), || {
            let chunks = self.inner.finalize_tool_input();
            Ok(self.framed(chunks))
        });
        finalized.unwrap_or_else(|e| {
            self.failed = Some(e);
            vec![]
        })
    }
}

impl Framed {
    fn levels(&self) -> usize {
        self.request_levels.max(self.seen.levels())
    }

    fn finish_frames(&mut self) -> Result<Vec<Bytes>, Error> {
        let mut out = vec![];
        if self.upstream == Format::Interactions {
            let chunks = self.interactions_frame()?;
            out.extend(self.framed(chunks));
        }
        let mut pending = vec![];
        self.responses.flush_into(&mut pending);
        out.extend(pending.into_iter().map(Bytes::from));
        Ok(out)
    }

    /// The Gemini Interactions executor's emitFrame for the frame read so far: an
    /// Interactions client gets the frame itself (no translator runs), other clients get
    /// the translation of its joined `data:` payload (`[DONE]` for a done frame).
    fn interactions_frame(&mut self) -> Result<Vec<Vec<u8>>, Error> {
        let frame = std::mem::take(&mut self.frame);
        let trimmed = crate::xlate::common::trim_space(&frame);
        if trimmed.is_empty() {
            return Ok(vec![]);
        }
        if self.client == Format::Interactions {
            let end = frame
                .iter()
                .rposition(|c| !matches!(c, b'\r' | b'\n'))
                .map_or(0, |i| i + 1);
            return Ok(vec![[&frame[..end], b"\n\n"].concat()]);
        }
        let mut payload = interactions_frame_payload(&frame);
        if payload.is_empty() && interactions_frame_done(&frame) {
            payload = b"[DONE]".to_vec();
        }
        if payload.is_empty() {
            return Ok(vec![]);
        }
        self.inner.line(&payload)
    }

    fn translate(&mut self, event: &[u8]) -> Result<Vec<Bytes>, Error> {
        let mut chunks = vec![];
        if self.upstream == Format::Interactions {
            // The executor reads lines and ends a frame at each blank line.
            for line in scan_lines(event) {
                if crate::xlate::common::trim_space(line).is_empty() {
                    chunks.extend(self.interactions_frame()?);
                    continue;
                }
                if !self.frame.is_empty() {
                    self.frame.push(b'\n');
                }
                self.frame.extend_from_slice(line);
            }
        } else if self.upstream == Format::OpenAI {
            for line in openai_lines(event) {
                chunks.extend(self.inner.line(&line)?);
            }
        } else if self.options.whole_events {
            chunks.extend(self.inner.line(event)?);
        } else {
            for line in scan_lines(event) {
                chunks.extend(self.inner.line(line)?);
            }
        }
        if let Some(hook) = self.options.chunk {
            chunks = chunks.iter().map(|c| hook(c)).collect();
        }
        Ok(self.framed(chunks))
    }
}

/// Wraps a Go-shaped translator. Executor-side line handling stays with the executor:
/// Go's OpenAI-compatible executor joins a frame's `data:` lines into one line and feeds
/// `data: [DONE]` when a non-Responses stream ends without one; the Gemini executors feed
/// a final `[DONE]`. Executors that do so pass those lines as events. The one exception
/// is an Interactions upstream: pass its SSE events as read (any split into lines works)
/// and call `finish` at the end; the Gemini Interactions executor's frame handling (the
/// passthrough to Interactions clients, payload joining, done frames) happens here.
pub(crate) fn framed(
    client: Format,
    upstream: Format,
    inner: Box<dyn GoStream>,
    request_levels: usize,
) -> Box<dyn StreamTranslator> {
    framed_with(client, upstream, inner, request_levels, StreamOptions::default())
}

/// [`framed`] with a Go executor's [`StreamOptions`].
pub(crate) fn framed_with(
    client: Format,
    upstream: Format,
    inner: Box<dyn GoStream>,
    request_levels: usize,
    options: StreamOptions,
) -> Box<dyn StreamTranslator> {
    Box::new(Framed {
        client,
        upstream,
        inner,
        responses: ResponsesFramer::default(),
        frame: vec![],
        request_levels,
        seen: crate::xlate::Depth::default(),
        failed: None,
        options,
    })
}
