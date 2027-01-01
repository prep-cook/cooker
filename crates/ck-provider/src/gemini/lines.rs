//! Driving the lines of an Antigravity stream.

use super::*;

/// The streamGenerateContent loop of an Antigravity upstream over [`antigravity_payloads`]:
/// each payload through the translator; at EOF the tool-input finalization, then `[DONE]`. A
/// stop is terminal; a scanner error is reported after the end-of-stream items, like Go's
/// `scanner.Err()` check. Pending client frames are flushed before any terminal error (Go's
/// Responses handler flushes its framer before writing the error).
pub(crate) fn gemini_lines(
    lines: impl futures_util::Stream<Item = Result<Bytes, ExecError>> + Send + Unpin + 'static,
    output: Output,
) -> ExecStream {
    futures_util::stream::unfold(
        (
            lines,
            Driven { output, settled: false },
            VecDeque::<Result<Bytes, ExecError>>::new(),
        ),
        |(mut lines, mut driven, mut ready)| async move {
            loop {
                if let Some(item) = ready.pop_front() {
                    if item.is_err() {
                        ready.clear();
                    }
                    return Some((item, (lines, driven, ready)));
                }
                if driven.settled {
                    return None;
                }
                let scanned = lines.next().await;
                let emit = match &scanned {
                    Some(Ok(line)) => driven.line(line),
                    Some(Err(_)) => {
                        driven.settled = true;
                        driven.output.end_after_error()
                    }
                    None => {
                        driven.settled = true;
                        driven.output.end_with_done()
                    }
                };
                ready.extend(emit.out.into_iter().map(Ok));
                let error = match (emit.stop, scanned) {
                    (Some(error), _) | (None, Some(Err(error))) => error,
                    _ => continue,
                };
                driven.settled = true;
                ready.extend(driven.output.flush_frames().into_iter().map(Ok));
                ready.push_back(Err(error));
            }
        },
    )
    .boxed()
}

/// isGeminiVertexTerminalStreamChunk: a client chunk carrying `[DONE]`, a terminal
/// Responses or Claude event, or a finish reason.
pub(super) fn is_terminal_chunk(chunk: &[u8]) -> bool {
    chunk.split(|b| *b == b'\n').any(|line| {
        let trimmed = crate::gostr::trim_space(line);
        if trimmed == b"data: [DONE]" || trimmed == b"[DONE]" {
            return true;
        }
        let Some(payload) = sse::json_payload(line) else {
            return false;
        };
        let kind = gj::get(payload, "type").bytes();
        if matches!(
            kind.as_ref(),
            b"response.completed" | b"response.incomplete" | b"response.done" | b"message_stop"
        ) {
            return true;
        }
        [
            "choices.0.finish_reason",
            "response.choices.0.finish_reason",
            "candidates.0.finishReason",
            "response.candidates.0.finishReason",
        ]
        .iter()
        .any(|path| {
            let reason = gj::get(payload, *path);
            reason.exists() && !crate::gostr::trim_space(&reason.bytes()).is_empty()
        })
    })
}

/// A driven [`Output`]; dropped before its outcome settled (end of the upstream, an
/// error or a stop), it is a client that went away mid-stream.
struct Driven {
    output: Output,
    settled: bool,
}

impl Drop for Driven {
    fn drop(&mut self) {
        if !self.settled {
            self.output.client_dropped();
        }
    }
}

impl Driven {
    fn line(&mut self, line: &[u8]) -> Emit {
        let Some(payload) = sse::json_payload(line) else {
            return Emit::default();
        };
        if let Some(error) = antigravity_error_event(payload, &Default::default()) {
            self.output
                .capture
                .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
            return Emit {
                out: Vec::new(),
                stop: Some(error),
            };
        }
        self.output.translate(payload)
    }
}

/// Go v8.0.27 (4e4dede4): an `error` object ends an Antigravity answer with its code (502
/// outside 400 to 599) and the payload as the message.
pub(crate) fn antigravity_error_event(payload: &[u8], headers: &http::HeaderMap) -> Option<ExecError> {
    let error = gj::get(payload, "error");
    if !error.exists() {
        return None;
    }
    let status = u16::try_from(error.get("code").int())
        .ok()
        .filter(|code| (400..=599).contains(code))
        .unwrap_or(502);
    let mut error = crate::antigravity::upstream_error(status, headers, Bytes::copy_from_slice(payload));
    error.reported_error = crate::reported_error::ReportedError::gemini(payload, status);
    Some(error)
}

/// The Antigravity stream loop's line handling before a payload is used (Go v8.0.27,
/// 4e4dede4): [`join_payload`] over every scanned line.
pub(crate) fn antigravity_payloads(
    lines: ExecStream,
) -> impl futures_util::Stream<Item = Result<Bytes, ExecError>> + Send + 'static {
    lines
        .scan(Vec::<u8>::new(), |pending, item| {
            let out = match item {
                Ok(line) => join_payload(pending, &line).map(Ok),
                Err(error) => Some(Err(error)),
            };
            std::future::ready(Some(out))
        })
        .filter_map(std::future::ready)
}

/// Joins split payloads and filters non-terminal usage before a payload is used.
/// An empty response envelope is metadata, not part of the answer.
pub(crate) fn join_payload(pending: &mut Vec<u8>, line: &[u8]) -> Option<Bytes> {
    let filtered = sse::filter_sse_usage_metadata(line);
    let frame = if pending.is_empty() {
        if let Some(payload) = sse::json_payload(&filtered)
            && !gj::valid(payload)
        {
            *pending = payload.to_vec();
            return None;
        }
        filtered
    } else {
        let mut piece = crate::gostr::trim_space(&filtered);
        if let Some(rest) = piece.strip_prefix(b"data:") {
            piece = crate::gostr::trim_space(rest);
        }
        if !piece.is_empty() {
            pending.push(b'\n');
            pending.extend_from_slice(piece);
        }
        // A pending object can only become valid when a piece ends in `}`.
        if !piece.ends_with(b"}") || !gj::valid(pending) {
            return None;
        }
        std::mem::take(pending)
    };
    if let Some(payload) = sse::json_payload(&frame) {
        let response = gj::get(payload, "response");
        if matches!(response.raw(), [b'{', inner @ .., b'}'] if crate::gostr::trim_space(inner).is_empty())
            && !gj::get(payload, "error").exists()
        {
            return None;
        }
    }
    Some(Bytes::from(frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_payloads_skip_empty_envelopes_after_joining() {
        let mut pending = Vec::new();
        assert!(join_payload(&mut pending, br#"data: {"response": {"#).is_none());
        assert!(join_payload(&mut pending, br#" }, "metadata": {}}"#).is_none());
        assert!(pending.is_empty());
        for payload in [
            br#"data: {"response":{}, "error":{"code":429}}"#.as_slice(),
            br#"data: {"response":{"promptFeedback":{"blockReason":"SAFETY"}}}"#,
            br#"data: {"response":{"usageMetadata":{"totalTokenCount":5}}}"#,
            br#"data: {"response":null}"#,
            br#"data: {"response":[]}"#,
            br#"data: {"candidates":[]}"#,
        ] {
            assert!(join_payload(&mut pending, payload).is_some(), "{payload:?}");
        }
    }
}
