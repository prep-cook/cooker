//! Native Claude SSE relay (claude_executor_stream.go).
//!
//! Upstream bytes are read as lines like Go's `bufio.Scanner` (LF split, one
//! trailing CR dropped), MCP aliases are restored per line, and each blank line ends
//! an event. The relay stops after the event carrying `message_stop`, so anything an
//! upstream appends after the terminal event is never forwarded. A transport read
//! failure before the relay finished becomes Go's `unexpected EOF`; the unterminated line
//! and event it cut are dropped.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::exec::{ExecError, ExecStream, FailureScope};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;

use super::alias::{self, Reverse};
use crate::rawjson;

/// Go `bufio.Scanner` buffer limit (50 MB).
pub(super) const MAX_LINE: usize = 52_428_800;

/// The largest buffer kept from one event to the next. A larger one is released, so an idle
/// stream does not hold the size of its largest event.
const KEPT_BUFFER: usize = 64 * 1024;

/// `observeClaudeStreamLine`.
fn observe(line: &[u8], message_id: &mut String, completed: &mut bool) {
    let line = line.trim_ascii();
    let Some(payload) = line.strip_prefix(b"data:") else {
        return;
    };
    let Ok(payload) = std::str::from_utf8(payload.trim_ascii()) else {
        return;
    };
    // The ingress parses every event, so only the two types read here are validated.
    match rawjson::get(payload, "type").str() {
        "message_start" if rawjson::valid(payload) => {
            let id = rawjson::string(payload, "message.id");
            if !id.trim().is_empty() {
                *message_id = id.trim().to_owned();
            }
        }
        "message_stop" if rawjson::valid(payload) => *completed = true,
        _ => {}
    }
}

/// `reverseRemapOAuthToolNamesFromStreamLine` on one raw line.
pub(crate) fn restore_line<'a>(line: &'a [u8], reverse: &Reverse) -> Result<Cow<'a, [u8]>, String> {
    if reverse.is_empty() {
        return Ok(Cow::Borrowed(line));
    }
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() || trimmed == b"[DONE]" || trimmed.starts_with(b"event:") {
        return Ok(Cow::Borrowed(line));
    }
    let is_data = trimmed.starts_with(b"data:");
    let payload = if is_data { trimmed[5..].trim_ascii() } else { trimmed };
    let Ok(payload) = std::str::from_utf8(payload) else {
        return Ok(Cow::Borrowed(line));
    };
    Ok(match alias::restore_event_payload(payload, reverse)? {
        Some(updated) if is_data => Cow::Owned([b"data: ".as_slice(), updated.as_bytes()].concat()),
        Some(updated) => Cow::Owned(updated.into_bytes()),
        None => Cow::Borrowed(line),
    })
}

/// Message ID of a completed stream; `None` when `message_stop` was never seen.
pub(crate) type OnComplete = Box<dyn FnOnce(String) + Send>;

struct Relay {
    body: ExecStream,
    reverse: Arc<Reverse>,
    line: BytesMut,
    event: BytesMut,
    ready: VecDeque<Result<Bytes, ExecError>>,
    message_id: String,
    completed: bool,
    finished: bool,
    /// Translated clients: end on the `message_stop` data line itself, as Go's
    /// translated loop does, instead of waiting for the event's blank line.
    eager_terminal: bool,
    done: Option<OnComplete>,
    /// Go's usage reporter: every upstream line, before alias restore. Kimi's old path only;
    /// the contract accounts from the canonical stream.
    usage: Option<crate::exec::UsageSink>,
    /// Request logs: every scanner line before restore (`AppendAPIResponseChunk`) and
    /// the error that ends the stream (`RecordAPIResponseError`).
    capture: crate::exec::CaptureSink,
}

impl Relay {
    /// Handles one line; returns false once the relay has finished.
    fn accept(&mut self, line: &[u8]) -> bool {
        if self.finished {
            return false;
        }
        observe(line, &mut self.message_id, &mut self.completed);
        // reporter.ObserveResponseModel and StreamUsageBuffer.ObserveClaudeStream.
        if let Some(usage) = &self.usage {
            usage.response_line(crate::format::Format::Claude, line);
        }
        crate::proxy::capture_line(&self.capture, line);
        let restored = match restore_line(line, &self.reverse) {
            Ok(restored) => restored,
            Err(message) => {
                self.fail(super::plain_error(format!(
                    "restore Claude OAuth tool name from streaming response: {message}"
                )));
                return false;
            }
        };
        self.event.extend_from_slice(&restored);
        self.event.extend_from_slice(b"\n");
        if self.eager_terminal && self.completed {
            self.flush();
            self.finish();
            return false;
        }
        if restored.trim_ascii().is_empty() {
            self.flush();
            if self.completed {
                self.finish();
                return false;
            }
        }
        true
    }

    fn take_partial(&mut self) {
        let mut partial = std::mem::take(&mut self.line);
        if partial.is_empty() {
            return;
        }
        if partial.last() == Some(&b'\r') {
            partial.truncate(partial.len() - 1);
        }
        self.accept(&partial);
    }

    fn flush(&mut self) {
        if !self.event.is_empty() {
            // `split` keeps the spare capacity for the next event; a large buffer goes with
            // its event instead.
            let event = if self.event.capacity() > KEPT_BUFFER {
                std::mem::take(&mut self.event)
            } else {
                self.event.split()
            };
            self.ready.push_back(Ok(event.freeze()));
        }
    }

    fn fail(&mut self, error: ExecError) {
        self.capture_error(&error);
        self.event.clear();
        self.ready.push_back(Err(error));
        self.finished = true;
        self.done = None;
    }

    fn capture_error(&self, error: &ExecError) {
        if self.capture.enabled() {
            let text = String::from_utf8_lossy(&error.body);
            self.capture.record(crate::exec::CaptureEvent::ResponseError(&text));
        }
    }

    fn finish(&mut self) {
        self.finished = true;
        if self.completed
            && let Some(done) = self.done.take()
        {
            done(std::mem::take(&mut self.message_id));
        }
    }

    fn chunk(&mut self, chunk: &[u8]) {
        // What is left of earlier chunks was already searched and holds no newline.
        let mut searched = self.line.len();
        self.line.extend_from_slice(chunk);
        let held = self.line.capacity();
        while let Some(found) = self.line[searched..].iter().position(|b| *b == b'\n') {
            let pos = searched + found;
            searched = 0;
            // bufio.Scanner holds at most MAX_LINE bytes: the line and its newline must fit.
            if pos + 1 > MAX_LINE {
                self.fail(super::plain_error("bufio.Scanner: token too long"));
                return;
            }
            let mut line = self.line.split_to(pos + 1);
            line.truncate(pos);
            if line.last() == Some(&b'\r') {
                line.truncate(line.len() - 1);
            }
            if !self.accept(&line) {
                return;
            }
        }
        if self.line.len() > MAX_LINE {
            self.fail(super::plain_error("bufio.Scanner: token too long"));
        }
        // A large buffer with little left in it: copy the rest out and release it.
        if held > KEPT_BUFFER && self.line.len() < held / 2 {
            self.line = BytesMut::from(&self.line[..]);
        }
    }

    fn end(&mut self, error: Option<ExecError>) {
        let Some(mut error) = error else {
            // A clean end makes an unterminated final line the last line, as bufio.Scanner does.
            self.take_partial();
            if !self.finished {
                self.flush();
                self.finish();
            }
            return;
        };
        // A read error before the relay finished leaves the line and the event unterminated:
        // neither is relayed, even when it carries `message_stop`, and the error ends the body.
        if self.finished {
            return;
        }
        if error.scope == FailureScope::Transport {
            error.body = Bytes::from_static(b"unexpected EOF");
        }
        self.fail(error);
    }
}

/// Relays decoded upstream bytes as whole native SSE events. `done` runs once with
/// the message ID when the upstream completed with `message_stop`.
/// Every upstream line is reported to `usage` and `capture` before alias restore.
pub(crate) fn relay(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    usage: Option<crate::exec::UsageSink>,
    capture: crate::exec::CaptureSink,
) -> ExecStream {
    relay_with(body, reverse, done, false, usage, capture)
}

/// [`relay`] for a translated client: the stream ends on the `message_stop` data line.
pub(crate) fn relay_translated(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    usage: Option<crate::exec::UsageSink>,
    capture: crate::exec::CaptureSink,
) -> ExecStream {
    relay_with(body, reverse, done, true, usage, capture)
}

fn relay_with(
    body: ExecStream,
    reverse: Arc<Reverse>,
    done: OnComplete,
    eager_terminal: bool,
    usage: Option<crate::exec::UsageSink>,
    capture: crate::exec::CaptureSink,
) -> ExecStream {
    let relay = Relay {
        usage,
        capture,
        body,
        reverse,
        line: BytesMut::new(),
        event: BytesMut::new(),
        ready: VecDeque::new(),
        message_id: String::new(),
        completed: false,
        finished: false,
        eager_terminal,
        done: Some(done),
    };
    futures_util::stream::unfold(relay, |mut st| async move {
        loop {
            if let Some(item) = st.ready.pop_front() {
                return Some((item, st));
            }
            if st.finished {
                return None;
            }
            match st.body.next().await {
                Some(Ok(chunk)) => st.chunk(&chunk),
                Some(Err(error)) => st.end(Some(error)),
                None => st.end(None),
            }
        }
    })
    .boxed()
}

/// A buffered cloaked body, the one body the Claude relay collects (owner ruling): the
/// old route restores its tool aliases and reads its message ID from the whole JSON. Its heap
/// bytes charge the exchange's stream quota like codec bookkeeping, so past the limit
/// ck-stream ends the response stream with `StorageExhausted` and the attempt fails, with no
/// fallback.
pub(super) fn collected(
    mut body: ExecStream,
    response: &mut ck_stream::Writer,
    reverse: Arc<Reverse>,
    seen: Arc<Mutex<Option<String>>>,
) -> ExecStream {
    let permit = response.reserve_metadata(0);
    let collect = async move {
        let mut permit = permit.map_err(|e| crate::exec::ExecError::stored(&e))?;
        let mut data = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            let len = data.len() + chunk.len();
            if len > data.capacity() {
                let capacity = len.max(2 * data.capacity());
                permit
                    .resize(capacity)
                    .map_err(|e| crate::exec::ExecError::stored(&e))?;
                data.reserve_exact(capacity - data.len());
            }
            data.extend_from_slice(&chunk);
        }
        let text = String::from_utf8_lossy(&data);
        // The old route completes with the top-level `id`; the ingress commits it at `done`.
        *seen.lock().expect("message id") = Some(rawjson::string(&text, "id").trim().to_owned());
        let restored = alias::restore_response(&text, &reverse)
            .map_err(|m| super::plain_error(format!("restore Claude OAuth tool name from response: {m}")))?;
        Ok(Bytes::from(restored))
    };
    futures_util::stream::once(collect).boxed()
}

/// `validateClaudeStreamingResponse` for buffered SSE behind a non-stream client.
pub(crate) fn validate_buffered(data: &[u8]) -> Result<(), ExecError> {
    // statusErr{502}: classified by status like any upstream 502.
    let bad = |m: &str| ExecError::local(502, crate::upstream::scope_for(502), m.to_owned());
    let (mut has_data, mut start, mut delta) = (false, false, false);
    for line in data.split(|b| *b == b'\n') {
        let line = line.trim_ascii();
        let Some(payload) = line.strip_prefix(b"data:") else {
            continue;
        };
        let payload = payload.trim_ascii();
        if payload.is_empty() || payload == b"[DONE]" {
            continue;
        }
        has_data = true;
        let payload = std::str::from_utf8(payload).unwrap_or("");
        if !rawjson::valid(payload) {
            return Err(bad("claude executor: upstream returned malformed stream data"));
        }
        match rawjson::get(payload, "type").str() {
            "error" => {
                let mut message = rawjson::string(payload, "error.message").trim().to_owned();
                if message.is_empty() {
                    message = rawjson::string(payload, "error.type").trim().to_owned();
                }
                if message.is_empty() {
                    message = "unknown upstream error".into();
                }
                return Err(bad(&format!(
                    "claude executor: upstream returned error event: {message}"
                )));
            }
            "message_start" => {
                if rawjson::string(payload, "message.id").trim().is_empty()
                    || rawjson::string(payload, "message.model").trim().is_empty()
                {
                    return Err(bad(
                        "claude executor: upstream stream message_start is missing id or model",
                    ));
                }
                start = true;
            }
            "message_delta" => delta = true,
            _ => {}
        }
    }
    if !has_data {
        return Err(bad("claude executor: upstream returned empty stream response"));
    }
    if !start {
        return Err(bad(
            "claude executor: upstream stream response is missing message_start",
        ));
    }
    if !delta {
        return Err(bad(
            "claude executor: upstream stream response ended before message completion",
        ));
    }
    Ok(())
}

/// `claudeMessageIDFromSSE`: the message ID only when the buffered stream completed.
pub(crate) fn buffered_message_id(data: &[u8]) -> String {
    let (mut id, mut completed) = (String::new(), false);
    for line in data.split(|b| *b == b'\n') {
        observe(line, &mut id, &mut completed);
    }
    if completed { id } else { String::new() }
}

#[cfg(test)]
mod tests;
