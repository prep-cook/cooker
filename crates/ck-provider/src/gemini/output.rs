//! Translating upstream chunks into the client's stream.

use super::*;

/// Client items, and the terminal error that ends the stream after them.
#[derive(Default)]
pub(crate) struct Emit {
    pub(crate) out: Vec<Bytes>,
    pub(crate) stop: Option<ExecError>,
}

impl Emit {
    /// Appends `next`; returns whether the stream stopped.
    pub(crate) fn then(&mut self, next: Emit) -> bool {
        self.out.extend(next.out);
        self.stop = next.stop;
        self.stop.is_some()
    }
}

/// Go's `TranslateStream` without a registered transform: the payload as one chunk.
/// Only Gemini upstreams reach it (a Codex client); every client format that takes the
/// native Interactions path has a registered Interactions pair. Executors that pass
/// scanned lines as [`line_event`]s get the line back without the terminator.
struct Unregistered {
    options: crate::xlate::stream::StreamOptions,
}

impl StreamTranslator for Unregistered {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        let line = if self.options.whole_events {
            event
        } else {
            event.strip_suffix(LINE_END).unwrap_or(event)
        };
        Ok(vec![match self.options.chunk {
            Some(hook) => Bytes::from(hook(line)),
            None => Bytes::copy_from_slice(line),
        }])
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(Vec::new())
    }
}

/// Turns Go stream chunks into the bytes the client's route handler writes.
pub(crate) struct Output {
    pub(super) translator: Box<dyn StreamTranslator>,
    pub(super) client: Format,
    /// A Gemini client asked for `alt`: chunks are written bare.
    pub(super) raw: bool,
    pub(super) claude: ClaudeInputTokens,
    /// The attempt's usage reporter; stream loops feed it what Go's reporter sees.
    pub(crate) usage: UsageSink,
    /// The attempt's request capture, for errors a stream loop finds in a payload.
    pub(super) capture: CaptureSink,
    /// helps.CaptureTranslatedClaudeStreamError: watch translated Claude chunks for an
    /// `error` event (Gemini, Vertex and AI Studio streams).
    pub(super) claude_errors: bool,
    /// The first such event as a 502, ending the stream once the upstream is drained.
    pub(super) retained: Option<ExecError>,
    /// See [`Output::fail_on_client_drop`].
    pub(super) drop_rule: DropRule,
    /// See [`Output::require_finish_signal`]: `Some(seen)` when the rule applies.
    pub(super) finish_signal: Option<bool>,
    /// Antigravity's reasoning replay commit (see [`Output::with_replay`]).
    pub(super) replay: Option<crate::antigravity_replay::StreamCommit>,
}

/// What a stream records when the client goes away before it ended.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum DropRule {
    /// Nothing here; the server's end-of-attempt record (a success) stands.
    #[default]
    Off,
    /// Go's Gemini and Interactions scanners: the canceled request fails the pending
    /// upstream read with `context canceled`, published as a 499 failure without usage.
    Always,
    /// Vertex (Go dbc4aad9): the same, unless a terminal chunk was already produced.
    BeforeTerminal { delivered: bool },
    /// Antigravity: as Vertex, but an upstream payload with a finish reason is terminal
    /// too, and the failure keeps the usage seen so far (Go's deferred
    /// `streamUsage.PublishFailure`).
    Antigravity { delivered: bool },
}

impl Output {
    pub(crate) fn new(req: &ExecRequest, upstream: Format, translated: &[u8]) -> Self {
        Self::with_options(
            req,
            upstream,
            translated,
            crate::xlate::stream::StreamOptions::default(),
        )
    }

    /// [`Output::new`] for an executor that drives the translator with `options`.
    pub(crate) fn with_options(
        req: &ExecRequest,
        upstream: Format,
        translated: &[u8],
        options: crate::xlate::stream::StreamOptions,
    ) -> Self {
        let client = req.response_format;
        let ctx = ResponseCtx {
            model: &req.model,
            original_request: original_request(req),
            translated_request: translated,
            tool_search: false,
        };
        let translator = crate::xlate::stream_with(client, upstream, &ctx, options)
            .unwrap_or_else(|| Box::new(Unregistered { options }));
        Self {
            translator,
            client,
            raw: alt(req).is_some(),
            // A canonical attempt accounts the answer's usage, so no estimate may enter it.
            claude: match options.reported_usage {
                true => ClaudeInputTokens::new(req.source_format, upstream, client, Bytes::new()).disabled(),
                false => ClaudeInputTokens::new(req.source_format, upstream, client, original_request(req).clone()),
            },
            usage: req.usage.clone(),
            capture: req.capture().clone(),
            claude_errors: false,
            retained: None,
            drop_rule: DropRule::Off,
            finish_signal: None,
            replay: None,
        }
    }

    /// Go 4f2e5270 (Gemini and Vertex): a Claude client's stream that ends without a
    /// finish reason or block reason on any upstream line fails with a 502 instead of
    /// translating `[DONE]`. Lines are fed to [`Output::observe_finish_signal`].
    pub(crate) fn require_finish_signal(mut self) -> Self {
        if self.client == Format::Claude {
            self.finish_signal = Some(false);
        }
        self
    }

    /// geminiStreamHasFinishSignal on the raw line's JSON payload.
    pub(crate) fn observe_finish_signal(&mut self, line: &[u8]) {
        if self.finish_signal != Some(false) {
            return;
        }
        let Some(payload) = sse::json_payload(line) else {
            return;
        };
        let seen = [
            "candidates.#.finishReason",
            "response.candidates.#.finishReason",
            "promptFeedback.blockReason",
            "response.promptFeedback.blockReason",
        ]
        .iter()
        .any(|path| {
            gj::get(payload, *path)
                .array()
                .iter()
                .any(|item| !crate::gostr::trim_space(&item.bytes()).is_empty())
        });
        self.finish_signal = Some(seen);
    }

    /// Antigravity: commits the reasoning replay at a clean end, and on any other end
    /// once the [`DropRule::Antigravity`] terminal chunk went out.
    pub(crate) fn with_replay(mut self, commit: crate::antigravity_replay::StreamCommit) -> Self {
        self.replay = Some(commit);
        self
    }

    /// Go's scanner error when the client goes away mid-stream: a drop before the
    /// stream ended publishes `context canceled` (499) and logs it as the response
    /// error, as `rule` says.
    // ponytail: Go fails only when the cancellation interrupts the upstream read; one
    // that finds the executor handing a chunk to a client that stopped reading returns
    // quietly and publishes a success. That race is not modelled: every drop before
    // the end is the read case. Upgrade path: track the stream's await point.
    pub(crate) fn fail_on_client_drop(mut self, rule: DropRule) -> Self {
        self.drop_rule = rule;
        self
    }

    /// Go 7f2f17d7: a translated Claude `error` event is forwarded, then ends the stream
    /// with a 502 carrying its payload and the usage seen so far.
    pub(crate) fn with_claude_stream_errors(mut self) -> Self {
        self.claude_errors = self.client == Format::Claude;
        self
    }

    /// The client went away before the stream ended (see [`Output::fail_on_client_drop`]).
    pub(super) fn client_dropped(&self) {
        let (fail, with_usage) = match self.drop_rule {
            DropRule::Off => (false, false),
            DropRule::Always => (true, false),
            DropRule::BeforeTerminal { delivered } => (!delivered, false),
            DropRule::Antigravity { delivered } => (!delivered, true),
        };
        if fail {
            // Go's RecordAPIResponseError and PublishFailure of the scanner error.
            self.capture.record(CaptureEvent::ResponseError("context canceled"));
            if with_usage {
                self.usage.publish_failure_with_usage(499, "context canceled");
            } else {
                self.usage.publish_failure(499, "context canceled");
            }
        }
    }

    /// helps.StopTranslatedClaudeStream: the retained error, published with the usage
    /// seen so far.
    pub(crate) fn stop_retained(&mut self, emit: &mut Emit) -> bool {
        if emit.stop.is_some() {
            return true;
        }
        let Some(error) = self.retained.take() else {
            return false;
        };
        self.usage
            .publish_failure_with_usage(error.status, &String::from_utf8_lossy(&error.body));
        emit.stop = Some(error);
        true
    }

    /// helps.TranslatedClaudeStreamErrorPayload over translated chunks.
    fn capture_claude_error(&mut self, out: &[Bytes]) {
        if !self.claude_errors || self.retained.is_some() {
            return;
        }
        let payload = out
            .iter()
            .flat_map(|chunk| chunk.split(|b| *b == b'\n'))
            .find_map(|line| {
                crate::gemini_stream::json_payload(line).filter(|p| *gj::get(p, "type").bytes() == *b"error")
            });
        if let Some(payload) = payload {
            self.retained = Some(status_err(502, Bytes::copy_from_slice(payload)));
        }
    }

    /// The Claude `message_start` estimate over `original` instead of the client's
    /// original request (Antigravity estimates its cleaned request).
    pub(crate) fn with_claude_original(mut self, original: Bytes) -> Self {
        self.claude = self.claude.with_original(original);
        self
    }

    /// helps.EndApplyPatchStream, then the client side's pending frames: the end of a
    /// stream that feeds no `[DONE]`.
    pub(crate) fn end(&mut self) -> Emit {
        let mut emit = self.finalize();
        if !self.stop_retained(&mut emit) {
            emit.then(self.finish());
        }
        emit
    }

    /// End of a Gemini-upstream stream: the tool-input finalization, then `[DONE]`
    /// through the translator, then the client side's pending frames.
    pub(crate) fn end_with_done(&mut self) -> Emit {
        let mut emit = self.finalize();
        if self.stop_retained(&mut emit) {
            return emit;
        }
        if self.finish_signal == Some(false) {
            let error = status_err(502, "upstream stream closed before finishReason");
            let message = String::from_utf8_lossy(&error.body).into_owned();
            self.capture.record(CaptureEvent::ResponseError(&message));
            self.usage.publish_failure_with_usage(error.status, &message);
            emit.stop = Some(error);
            return emit;
        }
        if !emit.then(self.translate(b"[DONE]")) && !self.stop_retained(&mut emit) {
            if let Some(replay) = &mut self.replay {
                replay.commit();
            }
            emit.then(self.finish());
        }
        emit
    }

    /// End of a stream after a read error (Go 5ec31442): the tool-input finalization
    /// only, so a truncated stream never reads as a completed one.
    pub(crate) fn end_after_error(&mut self) -> Emit {
        let mut emit = self.finalize();
        self.stop_retained(&mut emit);
        emit
    }

    /// One Go `TranslateStreamWithClaudeInputTokens` call, framed for the client, then
    /// helps.StopApplyPatchStream: an apply_patch failure ends the stream after the
    /// event's frames.
    pub(crate) fn translate(&mut self, payload: &[u8]) -> Emit {
        let mut out = match self.translator.event(payload) {
            Ok(out) => out,
            Err(_) => return self.failed(),
        };
        self.frame(&mut out);
        self.post_process(&mut out);
        self.capture_claude_error(&out);
        match &mut self.drop_rule {
            DropRule::BeforeTerminal { delivered } if !*delivered => {
                *delivered = out.iter().any(|chunk| is_terminal_chunk(chunk));
            }
            DropRule::Antigravity { delivered } if !*delivered => {
                let finished = ["candidates.0.finishReason", "response.candidates.0.finishReason"]
                    .iter()
                    .any(|path| !crate::gostr::trim_space(&gj::get(payload, *path).bytes()).is_empty());
                *delivered = finished || out.iter().any(|chunk| is_terminal_chunk(chunk));
                if let Some(replay) = &mut self.replay {
                    replay.terminal = *delivered;
                }
            }
            _ => {}
        }
        let emit = self.checked(out);
        // Go commits the replay before the completion goes out (c997cbb5).
        if self.client == Format::OpenAIResponse
            && let Some(replay) = &mut self.replay
            && emit.out.iter().any(|chunk| {
                chunk.split(|b| *b == b'\n').any(|line| {
                    sse::json_payload(line).is_some_and(|p| *gj::get(p, "type").bytes() == *b"response.completed")
                })
            })
        {
            replay.commit_if_terminal();
        }
        emit
    }

    /// helps.EndApplyPatchStream: the translator's tool-input finalization when the
    /// upstream transport ends, before any synthetic `[DONE]`. Go writes these chunks
    /// without the usage and token post-processing of translated chunks.
    pub(super) fn finalize(&mut self) -> Emit {
        let mut out = self.translator.finalize_tool_input();
        self.frame(&mut out);
        self.checked(out)
    }

    /// End of stream: frames the client side still holds (the handler's final flush).
    pub(super) fn finish(&mut self) -> Emit {
        let mut out = match self.translator.finish() {
            Ok(out) => out,
            Err(_) => return self.failed(),
        };
        self.frame(&mut out);
        self.post_process(&mut out);
        self.checked(out)
    }

    /// `responsesSSEFramer.Flush` before a terminal error.
    pub(crate) fn flush_frames(&mut self) -> Vec<Bytes> {
        let mut out = self.translator.flush_frames();
        self.frame(&mut out);
        self.post_process(&mut out);
        out
    }

    fn checked(&mut self, out: Vec<Bytes>) -> Emit {
        if self.translator.tool_input_failed() {
            let mut emit = self.failed();
            emit.out = out;
            return emit;
        }
        Emit { out, stop: None }
    }

    /// A translation failure: the stream ends with a 502, and the replay never commits.
    pub(super) fn failed(&mut self) -> Emit {
        if let Some(replay) = &mut self.replay {
            replay.failed = true;
        }
        Emit {
            out: Vec::new(),
            stop: Some(bad_gateway()),
        }
    }

    /// Gemini clients: translators frame chunks as SSE `data:` events; with `alt` the Go
    /// handler writes the chunk itself.
    pub(super) fn frame(&self, out: &mut Vec<Bytes>) {
        if self.client == Format::Gemini {
            for chunk in out.iter_mut() {
                let bare = chunk
                    .strip_prefix(b"data: ")
                    .and_then(|c| c.strip_suffix(b"\n\n"))
                    .map_or_else(|| chunk.clone(), Bytes::copy_from_slice);
                *chunk = if self.raw {
                    bare
                } else {
                    let mut framed = Vec::with_capacity(bare.len() + 8);
                    framed.extend_from_slice(b"data: ");
                    framed.extend_from_slice(&bare);
                    framed.extend_from_slice(b"\n\n");
                    Bytes::from(framed)
                };
            }
        }
        out.retain(|c| !c.is_empty());
    }

    /// Responses usage details and the Claude input-token estimate on translated chunks.
    fn post_process(&mut self, out: &mut [Bytes]) {
        if self.client == Format::OpenAIResponse {
            for chunk in out.iter_mut() {
                *chunk = Bytes::from(crate::openai_compat_payload::ensure_responses_usage_details(chunk));
            }
        }
        self.claude.apply(out);
    }
}
