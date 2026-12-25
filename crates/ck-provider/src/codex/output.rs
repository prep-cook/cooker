//! Upstream events and bodies translated into the client format.

use super::*;

/// Upstream body as framed SSE events, whatever its declared content type (Go scans lines).
pub(crate) fn events(body: ResponseBody) -> ExecStream {
    match body {
        ResponseBody::Stream(stream) => stream,
        ResponseBody::Buffered(bytes) => {
            let mut framer = crate::xlate::sse::Framer::default();
            let mut events = framer.push(&bytes).unwrap_or_default();
            events.extend(framer.finish());
            futures_util::stream::iter(events.into_iter().map(Ok)).boxed()
        }
    }
}

fn translate_error(error: crate::xlate::Error) -> ExecError {
    ExecError::local(502, FailureScope::Request, error.to_string())
}

/// The client body for a buffered response (`TranslateNonStream`): the registered pair,
/// else Go's identity. A translator failure (Go's apply_patch tool-input error) or empty
/// output is Go's 502 `ApplyPatchUpstreamErrorMessage`.
pub(super) fn non_stream_output(
    req: &ExecRequest,
    translated: &str,
    completed: &str,
    upstream: Format,
) -> Result<Bytes, ExecError> {
    let out = match crate::xlate::pair(req.response_format, upstream) {
        Some(pair) => {
            let ctx = crate::xlate::ResponseCtx {
                model: &req.model,
                original_request: &req.original_body,
                translated_request: translated.as_bytes(),
                tool_search: false,
            };
            (pair.non_stream)(&ctx, completed.as_bytes()).unwrap_or_default()
        }
        None => completed.as_bytes().to_vec(),
    };
    if out.is_empty() {
        return Err(ExecError::local(
            502,
            FailureScope::Request,
            crate::xlate::APPLY_PATCH_UPSTREAM_ERROR,
        ));
    }
    let out = String::from_utf8_lossy(&out).into_owned();
    let out = if req.response_format == Format::OpenAIResponse {
        response::ensure_usage_details(out)
    } else {
        out
    };
    Ok(Bytes::from(out))
}

/// The client stream (`TranslateStreamWithClaudeInputTokens`): translated, with Go's
/// usage details for OpenAI Responses clients and the input-token estimate for Claude
/// clients.
pub(super) fn client_stream(req: &ExecRequest, translated: &str, upstream: ExecStream) -> ExecStream {
    translate_stream(req, translated, upstream)
}

/// One translated stream: the upstream events still to read and the client frames ready to go.
struct Translation {
    upstream: ExecStream,
    translator: Box<dyn crate::xlate::StreamTranslator>,
    /// Claude clients' `message_start` input-token estimate.
    claude: crate::gemini_stream::ClaudeInputTokens,
    responses_client: bool,
    ready: std::collections::VecDeque<Bytes>,
    /// The terminal error, written after the frames it flushed.
    failed: Option<ExecError>,
    done: bool,
}

impl Translation {
    /// The next client frame, the terminal error, or the end.
    async fn next(&mut self) -> Option<Result<Bytes, ExecError>> {
        loop {
            if let Some(event) = self.ready.pop_front() {
                return Some(Ok(event));
            }
            if let Some(error) = self.failed.take() {
                return Some(Err(error));
            }
            if self.done {
                return None;
            }
            self.translate_next().await;
        }
    }

    /// Reads one upstream event, or the end of the stream, and queues what it translates to.
    async fn translate_next(&mut self) {
        let result = match self.upstream.next().await {
            Some(Ok(event)) => self.translator.event(&event).map_err(translate_error),
            Some(Err(error)) => Err(error),
            None => {
                self.done = true;
                self.translator.finish().map_err(translate_error)
            }
        };
        match result {
            Ok(mut events) => {
                if !self.translator.tool_input_failed() {
                    self.claude.apply(&mut events);
                    if self.responses_client {
                        events = events.into_iter().map(response::ensure_usage_details_chunk).collect();
                    }
                }
                self.ready.extend(events);
            }
            Err(error) => {
                // Go's responsesSSEFramer flushes the pending client frame before a
                // terminal error is written.
                self.ready.extend(self.translator.flush_frames());
                self.failed = Some(error);
                self.done = true;
            }
        }
    }
}

/// Streaming translation for non-Codex clients; identity for Codex clients. Go keeps
/// streaming after an apply_patch tool-input failure (Codex supports the tool natively)
/// but skips the usage and input-token touch-ups for those chunks.
fn translate_stream(req: &ExecRequest, translated: &str, upstream: ExecStream) -> ExecStream {
    let responses_client = req.response_format == Format::OpenAIResponse;
    let Some(pair) = crate::xlate::pair(req.response_format, Format::Codex) else {
        return if responses_client {
            upstream
                .map(|chunk| chunk.map(response::ensure_usage_details_chunk))
                .boxed()
        } else {
            upstream
        };
    };
    let ctx = crate::xlate::ResponseCtx {
        model: &req.model,
        original_request: &req.original_body,
        translated_request: translated.as_bytes(),
        tool_search: false,
    };
    let translator = (pair.stream)(&ctx);
    let original = if req.original_body.is_empty() {
        req.body.clone()
    } else {
        req.original_body.clone()
    };
    let claude =
        crate::gemini_stream::ClaudeInputTokens::new(req.source_format, Format::Codex, req.response_format, original);
    futures_util::stream::unfold(
        Translation {
            upstream,
            translator,
            claude,
            responses_client,
            ready: Default::default(),
            failed: None,
            done: false,
        },
        |mut st| async move { st.next().await.map(|item| (item, st)) },
    )
    .boxed()
}
