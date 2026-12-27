//! Translating Antigravity's chunks into the client's stream.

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

/// Turns Go stream chunks into the bytes the client's route handler writes.
pub(crate) struct Output {
    pub(super) translator: Box<dyn StreamTranslator>,
    pub(super) client: Format,
    /// A Gemini client asked for `alt`: chunks are written bare.
    pub(super) raw: bool,
    /// The attempt's request capture, for errors a stream loop finds in a payload.
    pub(super) capture: CaptureSink,
    /// A terminal chunk, or an upstream payload with a finish reason, was already produced.
    delivered: bool,
    /// Antigravity's reasoning replay commit (see [`Output::with_replay`]).
    pub(super) replay: Option<crate::antigravity_replay::StreamCommit>,
}

impl Output {
    pub(crate) fn new(req: &ExecRequest, translated: &[u8]) -> Self {
        let client = req.response_format;
        let ctx = ResponseCtx {
            model: &req.model,
            original_request: original_request(req),
            translated_request: translated,
        };
        let translator = crate::xlate::stream_translator(client, Format::Antigravity, &ctx)
            .expect("a pair for every Antigravity client");
        Self {
            translator,
            client,
            raw: alt(req).is_some(),
            capture: req.capture().clone(),
            delivered: false,
            replay: None,
        }
    }

    /// Antigravity: commits the reasoning replay at a clean end, and on any other end
    /// once the terminal chunk went out.
    pub(crate) fn with_replay(mut self, commit: crate::antigravity_replay::StreamCommit) -> Self {
        self.replay = Some(commit);
        self
    }

    /// The client went away before the stream ended: Go's scanner error, unless a terminal
    /// chunk was already produced.
    // ponytail: Go fails only when the cancellation interrupts the upstream read; one
    // that finds the executor handing a chunk to a client that stopped reading returns
    // quietly. That race is not modelled: every drop before the end is the read case.
    // Upgrade path: track the stream's await point.
    pub(super) fn client_dropped(&self) {
        if !self.delivered {
            self.capture.record(CaptureEvent::ResponseError("context canceled"));
        }
    }

    /// End of the stream: the tool-input finalization, then `[DONE]` through the
    /// translator, then the client side's pending frames.
    pub(crate) fn end_with_done(&mut self) -> Emit {
        let mut emit = self.finalize();
        if emit.stop.is_some() {
            return emit;
        }
        if !emit.then(self.translate(b"[DONE]")) {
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
        self.finalize()
    }

    /// One Go `TranslateStream` call, framed for the client, then
    /// helps.StopApplyPatchStream: an apply_patch failure ends the stream after the
    /// event's frames.
    pub(crate) fn translate(&mut self, payload: &[u8]) -> Emit {
        let mut out = match self.translator.event(payload) {
            Ok(out) => out,
            Err(_) => return self.failed(),
        };
        self.frame(&mut out);
        self.post_process(&mut out);
        if !self.delivered {
            let finished = ["candidates.0.finishReason", "response.candidates.0.finishReason"]
                .iter()
                .any(|path| !crate::gostr::trim_space(&gj::get(payload, *path).bytes()).is_empty());
            self.delivered = finished || out.iter().any(|chunk| is_terminal_chunk(chunk));
            if let Some(replay) = &mut self.replay {
                replay.terminal = self.delivered;
            }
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
    /// without the usage post-processing of translated chunks.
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

    /// Responses usage details on translated chunks.
    fn post_process(&mut self, out: &mut [Bytes]) {
        if self.client == Format::OpenAIResponse {
            for chunk in out.iter_mut() {
                *chunk = Bytes::from(crate::openai_compat_payload::ensure_responses_usage_details(chunk));
            }
        }
    }
}
