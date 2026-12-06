// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/claude/stream.rs
//! Native Claude SSE relay (claude_executor_stream.go).
//!
//! Upstream bytes are read as lines like Go's `bufio.Scanner` (LF split, one
//! trailing CR dropped), MCP aliases are restored per line, and each blank line ends
//! an event. The relay stops after the event carrying `message_stop`, so anything an
//! upstream appends after the terminal event is never forwarded. A transport read
//! failure before the relay finished becomes Go's `unexpected EOF`; the unterminated line
//! and event it cut are dropped.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::exec::{ExecError, ExecStream, FailureScope};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;

use super::alias::{self, Reverse};
use crate::rawjson;

/// Go `bufio.Scanner` buffer limit (50 MB).
pub(super) const MAX_LINE: usize = 52_428_800;

/// `observeClaudeStreamLine`.
fn observe(line: &[u8], message_id: &mut String, completed: &mut bool) {
    let line = line.trim_ascii();
    let Some(payload) = line.strip_prefix(b"data:") else {
        return;
    };
    let Ok(payload) = std::str::from_utf8(payload.trim_ascii()) else {
        return;
    };
    if !rawjson::valid(payload) {
        return;
    }
    match rawjson::get(payload, "type").str() {
        "message_start" => {
            let id = rawjson::string(payload, "message.id");
            if !id.trim().is_empty() {
                *message_id = id.trim().to_owned();
            }
        }
        "message_stop" => *completed = true,
        _ => {}
    }
}

/// `reverseRemapOAuthToolNamesFromStreamLine` on one raw line.
pub(crate) fn restore_line(line: &[u8], reverse: &Reverse) -> Result<Vec<u8>, String> {
    if reverse.is_empty() {
        return Ok(line.to_vec());
    }
    let trimmed = line.trim_ascii();
    if trimmed.is_empty() || trimmed == b"[DONE]" || trimmed.starts_with(b"event:") {
        return Ok(line.to_vec());
    }
    let is_data = trimmed.starts_with(b"data:");
    let payload = if is_data { trimmed[5..].trim_ascii() } else { trimmed };
    let Ok(payload) = std::str::from_utf8(payload) else {
        return Ok(line.to_vec());
    };
    Ok(match alias::restore_event_payload(payload, reverse)? {
        Some(updated) if is_data => [b"data: ".as_slice(), updated.as_bytes()].concat(),
        Some(updated) => updated.into_bytes(),
        None => line.to_vec(),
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
    /// Go's usage reporter: every upstream line, before alias restore. Kimi's old path only
    /// (P8 removes it); the contract accounts from the canonical stream.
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
            let event = std::mem::take(&mut self.event).freeze();
            self.ready.push_back(Ok(event));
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
        self.line.extend_from_slice(chunk);
        while let Some(pos) = self.line.iter().position(|b| *b == b'\n') {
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

/// A buffered cloaked body, the one body the Claude relay collects (owner ruling Q20): the
/// old route restores its tool aliases and reads its message ID from the whole JSON. Its heap
/// bytes charge the exchange's stream quota like codec bookkeeping, so past the limit
/// ck-stream ends the response stream with `StorageExhausted` and the attempt fails as
/// contract §9 states, with no fallback.
pub(super) fn collected(
    mut body: ExecStream,
    response: &mut ck_stream::Writer,
    reverse: Arc<Reverse>,
    seen: Arc<Mutex<Option<String>>>,
) -> ExecStream {
    let permit = response.reserve_metadata(0);
    let collect = async move {
        let mut permit = permit.map_err(|e| crate::pipeline::stored(&e))?;
        let mut data = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk?;
            let len = data.len() + chunk.len();
            if len > data.capacity() {
                let capacity = len.max(2 * data.capacity());
                permit.resize(capacity).map_err(|e| crate::pipeline::stored(&e))?;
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
mod tests {
    use super::*;

    fn chunks(items: Vec<Result<&'static [u8], ExecError>>) -> ExecStream {
        futures_util::stream::iter(items.into_iter().map(|r| r.map(Bytes::from_static))).boxed()
    }

    /// Request logs: every terminated line before restore, then Go's
    /// RecordAPIResponseError for the scanner error (`unexpected EOF`) or the restore
    /// failure that ends the stream. A line the error cut is not a line.
    #[tokio::test]
    async fn request_logs_record_lines_then_the_ending_error() {
        let run = |body: ExecStream, reverse: Arc<Reverse>| async move {
            let captured = std::sync::Arc::new(crate::claude::tests::Captured::default());
            let _: Vec<_> = relay(
                body,
                reverse,
                Box::new(|_| {}),
                Default::default(),
                crate::exec::CaptureSink::new(captured.clone()),
            )
            .collect()
            .await;
            std::mem::take(&mut *captured.0.lock().unwrap())
        };
        let broken = chunks(vec![
            Ok(b"event: ping\r\ndata: {}\n\npartial"),
            Err(ExecError::local(502, FailureScope::Transport, "connection reset")),
        ]);
        assert_eq!(
            run(broken, Arc::default()).await,
            [
                "chunk event: ping\n",
                "chunk data: {}\n",
                "chunk \n",
                "error unexpected EOF"
            ]
        );
        // Two declared aliases share the suffix: the restore fails on the alias line.
        let mut reverse = Reverse::new();
        reverse.insert("mcp__srv1__query".into(), "mcp__srv1__query".into());
        reverse.insert("mcp__srv2__query".into(), "mcp__srv2__query".into());
        reverse.insert("mcp__virt__word_other".into(), "other".into());
        let ambiguous = chunks(vec![Ok(
            b"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__virt__query\",\"input\":{}}}\n\n",
        )]);
        let events = run(ambiguous, Arc::new(reverse)).await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(events[0].starts_with("chunk data: "), "{events:?}");
        assert!(
            events[1].starts_with("error restore Claude OAuth tool name from streaming response: "),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn translated_streams_end_on_the_message_stop_line() {
        // Go's translated loop breaks right after the message_stop data line; the
        // native loop waits for the event's blank line. The upstream stays open.
        let input = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n";
        let open = || {
            futures_util::stream::iter([Ok(Bytes::from_static(input))])
                .chain(futures_util::stream::pending())
                .boxed()
        };
        let out: Vec<_> = relay_translated(
            open(),
            Arc::default(),
            Box::new(|_| {}),
            Default::default(),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(
            out[1],
            Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n")
        );
        let mut native = relay(
            open(),
            Arc::default(),
            Box::new(|_| {}),
            Default::default(),
            Default::default(),
        );
        assert!(native.next().await.is_some());
        let waited = tokio::time::timeout(std::time::Duration::from_millis(50), native.next()).await;
        assert!(waited.is_err(), "native output waits for the blank line");
    }

    #[tokio::test]
    async fn crlf_terminal_and_truncation_follow_go() {
        let done = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = done.clone();
        let body = chunks(vec![
            Ok(b"event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\r\n\r\nevent: message_st"),
            Ok(b"op\r\ndata: {\"type\":\"message_stop\"}\r\n\r\nevent: ping\r\ndata: {}\r\n\r\n"),
        ]);
        let out: Vec<_> = relay(
            body,
            Arc::default(),
            Box::new(move |id| *seen.lock().unwrap() = Some(id)),
            Default::default(),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert_eq!(
            out,
            [
                Bytes::from_static(
                    b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n"
                ),
                Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"),
            ]
        );
        assert_eq!(done.lock().unwrap().as_deref(), Some("msg_1"));
    }

    /// A read error drops the line and the event it cut, `message_stop` included, and ends
    /// the body with `unexpected EOF`; only a relay that already finished ignores it.
    /// Rows: bytes before the error, translated relay, events relayed, error reported.
    #[tokio::test]
    async fn a_read_error_drops_the_unterminated_line_and_event() {
        const DELTA: &[u8] = b"event: content_block_delta\ndata: {}\n\n";
        type Row = (&'static [u8], bool, &'static [&'static [u8]], bool);
        let rows: [Row; 6] = [
            (
                b"event: content_block_delta\ndata: {}\n\nevent: x\ndata: {",
                false,
                &[DELTA],
                true,
            ),
            (
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}",
                false,
                &[],
                true,
            ),
            (
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}",
                true,
                &[],
                true,
            ),
            (
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
                false,
                &[],
                true,
            ),
            (
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n",
                true,
                &[b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n"],
                false,
            ),
            (
                b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                false,
                &[b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"],
                false,
            ),
        ];
        for (input, translated, want, failed) in rows {
            let body = chunks(vec![
                Ok(input),
                Err(ExecError::local(
                    502,
                    FailureScope::Transport,
                    "upstream request failed",
                )),
            ]);
            let completed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let seen = completed.clone();
            let done: OnComplete = Box::new(move |_| seen.store(true, std::sync::atomic::Ordering::Relaxed));
            let relayed = match translated {
                true => relay_translated(body, Arc::default(), done, None, Default::default()),
                false => relay(body, Arc::default(), done, None, Default::default()),
            };
            let out: Vec<_> = relayed.collect().await;
            let row = String::from_utf8_lossy(input);
            let events: Vec<&[u8]> = out.iter().filter_map(|r| r.as_ref().ok()).map(|b| b.as_ref()).collect();
            assert_eq!(events, want, "{row:?} translated={translated}");
            let errors: Vec<&[u8]> = out
                .iter()
                .filter_map(|r| r.as_ref().err())
                .map(|e| e.body.as_ref())
                .collect();
            let want_errors: &[&[u8]] = if failed { &[b"unexpected EOF"] } else { &[] };
            assert_eq!(errors, want_errors, "{row:?} translated={translated}");
            let finished = completed.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(finished, !failed, "{row:?} translated={translated}: completion");
        }
    }

    #[tokio::test]
    async fn every_upstream_line_is_reported_before_alias_restore() {
        let usage = std::sync::Arc::new(crate::claude::tests::Usage::default());
        let mut reverse = Reverse::new();
        reverse.insert("mcp__poem_real__leisure_fixture_lookup".into(), "fixture_lookup".into());
        let body = chunks(vec![
            Ok(b"event: content_block_start\r\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}\r\n\r\n"),
            Ok(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\nevent: ping\n"),
        ]);
        let out: Vec<_> = relay(
            body,
            Arc::new(reverse),
            Box::new(|_| {}),
            Some(crate::exec::UsageSink::new(usage.clone())),
            Default::default(),
        )
        .map(Result::unwrap)
        .collect()
        .await;
        assert!(String::from_utf8_lossy(&out[0]).contains("\"name\":\"fixture_lookup\""));
        let lines: Vec<String> = usage.0.lock().unwrap().iter().map(|(_, _, l)| l.clone()).collect();
        // Scanner lines (CR dropped), the alias as upstream sent it, up to the terminal
        // event's blank line where the relay stops reading.
        assert_eq!(
            lines,
            [
                "event: content_block_start",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"mcp__poem_real__leisure_fixture_lookup\",\"input\":{}}}",
                "",
                "event: message_stop",
                "data: {\"type\":\"message_stop\"}",
                "",
            ]
        );
    }
}
