//! Driving upstream lines and their per protocol state.

use super::*;

/// One scanned upstream line in, client items out; `end` runs once at EOF or before a
/// scanner error is reported.
pub(crate) trait LineState: Send + 'static {
    fn line(&mut self, line: &[u8]) -> Emit;
    fn end(&mut self) -> Emit;
    /// `end` before a scanner error is reported; executors that skip the synthetic
    /// terminal after a read error override it.
    fn end_after_error(&mut self) -> Emit {
        self.end()
    }
    /// Client frames still pending when a terminal error is written.
    fn flush(&mut self) -> Vec<Bytes>;
    /// The [`Output`] whose [`Output::fail_on_client_drop`] rule applies, if any.
    fn output(&self) -> Option<&Output> {
        None
    }
}

/// Runs `state` over `lines`. A stop is terminal; a scanner error is reported after the
/// end-of-stream items, like Go's `scanner.Err()` check. Pending client frames are
/// flushed before any terminal error (Go's Responses handler flushes its framer before
/// writing the error).
pub(crate) fn drive<S: LineState>(lines: ExecStream, state: S) -> ExecStream {
    futures_util::stream::unfold(
        (
            lines,
            Driven { state, settled: false },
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
                let state = &mut driven.state;
                let emit = match &scanned {
                    Some(Ok(line)) => state.line(line),
                    Some(Err(_)) => {
                        driven.settled = true;
                        state.end_after_error()
                    }
                    None => {
                        driven.settled = true;
                        state.end()
                    }
                };
                ready.extend(emit.out.into_iter().map(Ok));
                let error = match (emit.stop, scanned) {
                    (Some(error), _) | (None, Some(Err(error))) => error,
                    _ => continue,
                };
                driven.settled = true;
                ready.extend(state.flush().into_iter().map(Ok));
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

/// A driven [`LineState`]; dropped before its outcome settled (end of the upstream, an
/// error or a stop), it is a client that went away mid-stream.
struct Driven<S: LineState> {
    state: S,
    settled: bool,
}

impl<S: LineState> Drop for Driven<S> {
    fn drop(&mut self) {
        if !self.settled
            && let Some(output) = self.state.output()
        {
            output.client_dropped();
        }
    }
}

/// The streamGenerateContent loop of Gemini and Antigravity upstreams: usage filtering
/// and the JSON payload of each line through the translator; at EOF the tool-input
/// finalization, then `[DONE]`. Antigravity lines come through [`antigravity_payloads`],
/// already filtered.
struct GeminiLines {
    pub(super) output: Output,
    pub(super) upstream: Format,
}

impl LineState for GeminiLines {
    fn line(&mut self, line: &[u8]) -> Emit {
        if self.upstream != Format::Antigravity {
            // Go observes the response model and (since 7f2f17d7) the usage on the raw
            // line, before the filter hides non-terminal usageMetadata.
            self.output.usage.response_line(self.upstream, line);
            self.output.observe_finish_signal(line);
            let filtered = sse::filter_sse_usage_metadata(line);
            return match sse::json_payload(&filtered) {
                Some(payload) => self.output.translate(payload),
                None => Emit::default(),
            };
        }
        // A payload joined from several lines; its usage is not observed (Go reads usage
        // from each scanned line, and no part of a split payload parses alone).
        let assembled = line.contains(&b'\n');
        if !assembled {
            self.output.usage.response_line(self.upstream, line);
        }
        let Some(payload) = sse::json_payload(line) else {
            return Emit::default();
        };
        // Go v8.0.27 (4e4dede4): an `error` object ends the stream with its code (502
        // outside 400 to 599) and the payload as the message.
        let error = gj::get(payload, "error");
        if error.exists() {
            let code = error.get("code").int();
            let status = u16::try_from(code)
                .ok()
                .filter(|c| (400..=599).contains(c))
                .unwrap_or(502);
            let error =
                crate::antigravity::upstream_error(status, &Default::default(), Bytes::copy_from_slice(payload));
            self.output
                .capture
                .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
            return Emit {
                out: Vec::new(),
                stop: Some(error),
            };
        }
        if assembled {
            self.output.usage.response_model_line(payload);
        }
        self.output.translate(payload)
    }

    fn end(&mut self) -> Emit {
        self.output.end_with_done()
    }

    fn end_after_error(&mut self) -> Emit {
        self.output.end_after_error()
    }

    fn flush(&mut self) -> Vec<Bytes> {
        self.output.flush_frames()
    }

    fn output(&self) -> Option<&Output> {
        Some(&self.output)
    }
}

/// [`GeminiLines`] over `lines` for an `upstream` (Gemini or Antigravity) stream.
pub(crate) fn gemini_lines(lines: ExecStream, output: Output, upstream: Format) -> ExecStream {
    drive(lines, GeminiLines { output, upstream })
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

/// One scanned line with its non-terminal usage filtered, or a JSON payload split over
/// several lines once they join (each later line trimmed and without `data:`,
/// newline-separated) and the joined text parses; `pending` holds its start. A joined
/// payload is one item with newlines in it, which a scanned line never has. Lines that end
/// no pending payload are not validated again, so joining stays linear in the payload's size.
pub(crate) fn join_payload(pending: &mut Vec<u8>, line: &[u8]) -> Option<Bytes> {
    let filtered = sse::filter_sse_usage_metadata(line);
    if pending.is_empty() {
        return match sse::json_payload(&filtered) {
            Some(payload) if !gj::valid(payload) => {
                *pending = payload.to_vec();
                None
            }
            _ => Some(Bytes::from(filtered)),
        };
    }
    let mut piece = crate::gostr::trim_space(&filtered);
    if let Some(rest) = piece.strip_prefix(b"data:") {
        piece = crate::gostr::trim_space(rest);
    }
    if !piece.is_empty() {
        pending.push(b'\n');
        pending.extend_from_slice(piece);
    }
    // The pending text starts with `{` and its pieces are trimmed, so it can
    // only become valid with a piece that ends in `}`.
    (piece.ends_with(b"}") && gj::valid(pending)).then(|| Bytes::from(std::mem::take(pending)))
}

/// The terminator executors append to a scanned line to pass it as one translator
/// event. The translators split events like bufio.ScanLines, which drops one `\r`
/// before each `\n`, so `\r\n` hands them the line exactly as Go's scanner returned it
/// (including a trailing `\r` of its own).
pub(crate) const LINE_END: &[u8] = b"\r\n";

pub(crate) fn line_event(line: &[u8]) -> Vec<u8> {
    [line, LINE_END].concat()
}

/// The Interactions request body (Go 2d5351b3's shared helpers, as the Gemini and Vertex
/// executors build it): Interactions clients as they are, others translated; the
/// target model, thinking, input-ID repair, `stream` and the payload rules.
pub(crate) fn interactions_body(req: &ExecRequest, cfg: &Config) -> Result<Bytes, ExecError> {
    let target = parse_suffix(&req.model).model_name;
    let (from, to) = (req.source_format, Format::Interactions);
    let resolved = resolved(req);
    let compat = resolved.as_ref().is_some_and(|r| r.is_compat);
    // Interactions clients are sent as they are, without the registry normalizer.
    let (original_translated, mut body) = if from == Format::Interactions {
        (original_request(req).to_vec(), req.body.to_vec())
    } else {
        translate_pair(req, cfg, to, &target, compat)?
    };
    if gj::get(&body, "model").exists() && !target.is_empty() {
        body = payload::set_str_if_different(body, "model", &target);
    }
    // applyGeminiInteractionsThinking: the Gemini applier family for the target.
    body = apply_thinking(req, body, from, to, "gemini", resolved.as_ref())?;
    body = payload::sanitize_interactions_input_ids(body);
    if req.stream {
        body = payload::set_bool_if_different(body, "stream", true);
    }
    body = Barrier {
        executor: "",
        model: &target,
        protocol: "interactions",
        root: "",
        original: &original_translated,
    }
    .apply(cfg, req, body)?;
    Ok(Bytes::from(body))
}

/// applyGeminiInteractionsRequestHeaders, then applyGeminiInteractionsRevisionHeader.
pub(crate) fn interactions_revision(headers: &mut GoHeaders, req: &ExecRequest) {
    if headers.get("Api-Revision").is_none_or(str::is_empty)
        && let Some(revision) = req
            .headers
            .get("Api-Revision")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
    {
        headers.set("Api-Revision", revision);
    }
    if headers.get("Api-Revision").is_none_or(str::is_empty) {
        headers.set("Api-Revision", INTERACTIONS_REVISION);
    }
}

/// Sends an Interactions request and answers it: the translated body, or the
/// Interactions stream loop.
pub(crate) async fn interactions_exchange(
    req: &ExecRequest,
    credential: &Credential,
    provider: &str,
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
    body: Bytes,
) -> Result<ExecResponse, ExecError> {
    let to = Format::Interactions;
    let capture = req.capture();
    let upstream = send_captured(
        capture,
        credential,
        provider,
        client,
        url,
        headers,
        body.clone(),
        req.stream,
    )
    .await?;
    if !req.stream {
        let (response_headers, data) = read_then_check(capture, upstream).await?;
        req.usage.response_body(to, &data);
        let out = translate_non_stream(req, to, &body, &data)?;
        return Ok(ExecResponse {
            status: 200,
            headers: response_headers,
            body: ResponseBody::Buffered(out),
        });
    }
    if !(200..300).contains(&upstream.status) {
        return Err(error_from(capture, upstream).await);
    }
    let response_headers = upstream.headers.clone();
    let output = Output::new(req, to, &body).fail_on_client_drop(DropRule::Always);
    let lines = captured_lines(proxy::lines(upstream.body, MAX_LINE), capture.clone());
    let stream = interactions_lines(lines, output);
    Ok(ExecResponse {
        status: 200,
        headers: response_headers,
        body: ResponseBody::Stream(stream),
    })
}

/// The Interactions stream loop. The translator groups the lines into SSE frames at
/// blank lines (`stream::Framed`): Interactions clients get each frame as sent, others
/// its translated payload. At EOF the pending frame is emitted (Go's final emitFrame),
/// then the tool-input finalization. With usage reporting on, the loop also keeps Go's
/// frame so each frame's payload reaches the reporter (Go's emitFrame observation).
struct InteractionsLines {
    pub(super) output: Output,
    pub(super) frame: Option<Vec<u8>>,
}

impl InteractionsLines {
    /// emitFrame's `ObserveResponseModel(payload)` and `ParseInteractionsStreamUsage`.
    fn report_frame(&mut self) {
        if let Some(frame) = &mut self.frame {
            let payload = crate::xlate::stream::interactions_frame_payload(frame);
            frame.clear();
            if !payload.is_empty() {
                self.output.usage.response_line(Format::Interactions, &payload);
            }
        }
    }
}

impl LineState for InteractionsLines {
    fn line(&mut self, line: &[u8]) -> Emit {
        if self.frame.is_some() {
            if line.trim_ascii().is_empty() {
                self.report_frame();
            } else if let Some(frame) = &mut self.frame {
                if !frame.is_empty() {
                    frame.push(b'\n');
                }
                frame.extend_from_slice(line);
            }
        }
        self.output.translate(&line_event(line))
    }

    fn end(&mut self) -> Emit {
        self.report_frame();
        let mut emit = self.output.translate(b"\n");
        if emit.stop.is_none() && !emit.then(self.output.finalize()) {
            emit.then(self.output.finish());
        }
        emit
    }

    fn flush(&mut self) -> Vec<Bytes> {
        self.output.flush_frames()
    }

    fn output(&self) -> Option<&Output> {
        Some(&self.output)
    }
}

fn interactions_lines(lines: ExecStream, output: Output) -> ExecStream {
    let frame = output.usage.enabled().then(Vec::new);
    drive(lines, InteractionsLines { output, frame })
}
