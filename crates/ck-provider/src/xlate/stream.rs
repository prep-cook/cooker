//! Adapts Go-shaped stream translators to the [`StreamTranslator`] contract.
//!
//! Go's Antigravity executor calls the translator once per upstream payload. Translators
//! return chunks, which the client's route handler then frames. Here every event goes
//! through the Go-shaped [`GoStream`], and each chunk is framed the way that client's Go
//! handler writes it, so the bytes returned are the bytes the client receives.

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
    /// Before a terminal error: chunks a translator held back from a normal stream, such as
    /// usage reported since its last usage event.
    fn flush_before_error(&mut self) -> Vec<Vec<u8>> {
        vec![]
    }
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
        // Claude translators emit complete SSE events; Responses chunks are joined by
        // [`ResponsesFramer`].
        _ => Some(chunk.to_vec()),
    }
}

/// Go's responsesSSEFramer.WriteChunk/Flush joining and emission rules
/// (openai_responses_handlers.go): line chunks are joined into frames, a valid data-only
/// frame closes before the next `data:` line, and every frame ends with a blank line.
/// Go flushes at the end of the stream and before writing a terminal error; an incomplete
/// or invalid pending frame is dropped.
// ponytail: repairFrame (private-event filtering, completed-output and error repair,
// terminal tracking) is route logic and stays with the Responses route in ck-server.
#[derive(Default)]
struct ResponsesFramer {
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
    /// Flush: the pending frame when it carries valid data; otherwise nothing.
    fn flush(&mut self) -> Vec<Bytes> {
        let mut out = vec![];
        self.flush_into(&mut out);
        out.into_iter().map(Bytes::from).collect()
    }

    /// WriteChunk: the frames this chunk completes, each ending in a blank line.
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
    inner: Box<dyn GoStream>,
    responses: ResponsesFramer,
    /// Nesting of the requests the translator reads.
    request_levels: usize,
    /// Nesting of everything read from upstream so far (state the translator retains).
    seen: crate::xlate::Depth,
    /// A stack reservation that failed in `finalize_tool_input`; the stream is broken.
    failed: Option<Error>,
}

impl Framed {
    fn framed(&mut self, chunks: Vec<Vec<u8>>) -> Vec<Bytes> {
        if self.client == Format::OpenAIResponse {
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
        Ok(self.responses.flush())
    }

    fn tool_input_failed(&self) -> bool {
        self.inner.tool_input_failed()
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

    fn translate(&mut self, event: &[u8]) -> Result<Vec<Bytes>, Error> {
        let chunks = self.inner.line(event)?;
        Ok(self.framed(chunks))
    }
}

/// Wraps a Go-shaped translator. The final `[DONE]` is an event the executor passes.
pub(crate) fn framed(client: Format, inner: Box<dyn GoStream>, request_levels: usize) -> Box<dyn StreamTranslator> {
    Box::new(Framed {
        client,
        inner,
        responses: ResponsesFramer::default(),
        request_levels,
        seen: crate::xlate::Depth::default(),
        failed: None,
    })
}
