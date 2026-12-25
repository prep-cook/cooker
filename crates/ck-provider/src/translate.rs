//! Executor-side use of the fixed translation contract, after provider restoration.

use std::collections::VecDeque;

use crate::exec::{ExecError, ExecRequest, ExecResponse, ExecStream, FailureScope, Operation, ResponseBody};
use crate::format::Format;
use crate::xlate::{Pair, RequestCtx, ResponseCtx, StreamTranslator};
use bytes::{Bytes, BytesMut};
use futures_util::StreamExt;

use crate::openai_compat_payload::ensure_responses_usage_details;

/// `TranslateRequestWithAPIKeyModelCompatibilityForExecutor` to Claude for `model` (the
/// base model, without a thinking suffix), through the shared Codex client rewrites
/// ([`crate::codex_client::translate_request`]): Codex integer tool types, the Responses
/// orphan-delegation and multi-agent v2 rewrites, Go's `...WithCompat` translators for an
/// is-compat model, else `sdktranslator.TranslateRequest` (a registered pair with the
/// summary pipeline, or Go's top-level model rewrite). Streaming translation whenever
/// the client is not Claude.
pub(crate) fn request(
    req: &ExecRequest,
    codex: crate::wire_codex_client::Settings,
    model: &str,
    is_compat: bool,
    tool_search: bool,
) -> Result<Bytes, ExecError> {
    translate_body(req, &req.body, codex, model, is_compat, tool_search)
}

/// Go `originalTranslated` from `TranslateRequestPairWithAPIKeyModelCompatibility`: the
/// client's original payload translated like the working one (`translated`), which
/// payload rules read for `original` conditions. Without the `max_tokens` the
/// translator synthesized for a client that sent no limit
/// (`stripTranslatedDefaultMaxTokens`, 0d18d3b3), so a `payload.default` rule for
/// `max_tokens` still applies.
pub(crate) fn original(
    req: &ExecRequest,
    translated: &Bytes,
    codex: crate::wire_codex_client::Settings,
    model: &str,
    is_compat: bool,
    tool_search: bool,
) -> Result<Bytes, ExecError> {
    // Go reuses the translation when both payloads are the same slice; equal bytes
    // translate identically.
    let (payload, original) = if req.original_body.is_empty() || req.original_body == req.body {
        (&req.body, translated.clone())
    } else {
        // Only the working payload is sent, so a baseline refusal alone is ignored
        // (TranslateRequestPairWithAPIKeyModelCompatibilityAndUpdateIntent).
        // ponytail: Go keeps the refused baseline's partial translation; the working
        // translation stands in. Payload rules read the baseline for `original`
        // conditions and to gate `default`/`default-raw` on field existence, so a field
        // only the working body sets (such as `max_tokens`) suppresses a default Go would
        // apply. No server path sends distinct bodies that refuse only the baseline today.
        // Return the partial body with translator errors if one does.
        match translate_body(req, &req.original_body, codex, model, is_compat, tool_search) {
            Ok(original) => (&req.original_body, original),
            Err(_) => (&req.body, translated.clone()),
        }
    };
    let limits: &[&str] = match req.source_format {
        Format::OpenAI => &["max_tokens", "max_completion_tokens"],
        Format::OpenAIResponse => &["max_output_tokens"],
        Format::Gemini => &["generationConfig.maxOutputTokens"],
        _ => return Ok(original),
    };
    if original.is_empty()
        || limits.iter().any(|path| {
            let limit = crate::json::get(payload, *path);
            limit.exists() && limit.kind != crate::json::Kind::Null
        })
    {
        return Ok(original);
    }
    Ok(crate::json::delete_changed(&original, "max_tokens").map_or(original, Bytes::from))
}

/// The payload-config baseline when its translation was refused: the working
/// translation, since Go ignores a refusal only the baseline hits (as `original` does).
// ponytail: Go keeps the refused baseline's partial translation; see `original` for what
// that changes. Upgrade by returning the partial body with translator errors.
pub(crate) fn baseline_or_working(original: Result<Vec<u8>, ExecError>, working: &[u8]) -> Vec<u8> {
    original.unwrap_or_else(|_| working.to_vec())
}

/// The count_tokens rule baseline (868e137): the client's original payload translated
/// like the working one, else the working translation (`translated`). Go counts with a
/// failed translation's partial body; this refuses with its error.
pub(crate) fn count_original(
    req: &ExecRequest,
    translated: &Bytes,
    codex: crate::wire_codex_client::Settings,
    model: &str,
    is_compat: bool,
    tool_search: bool,
) -> Result<Bytes, ExecError> {
    // Equal bytes translate alike except for generated tool-call IDs (a call without an
    // `id` gets a random one in each translation, claude_chat_request.rs `tool_use`),
    // which no rule can match on. Reusing the translation keeps a large count from
    // holding a second copy.
    if req.original_body.is_empty() || req.original_body == req.body {
        return Ok(translated.clone());
    }
    translate_body(req, &req.original_body, codex, model, is_compat, tool_search)
}

fn translate_body(
    req: &ExecRequest,
    body: &[u8],
    codex: crate::wire_codex_client::Settings,
    model: &str,
    is_compat: bool,
    tool_search: bool,
) -> Result<Bytes, ExecError> {
    let ctx = RequestCtx {
        model,
        stream: req.stream || req.source_format != Format::Claude,
        tool_search,
    };
    let client = crate::codex_client::Client {
        headers: &req.headers,
        settings: codex,
        target_executor: "claude",
        is_compat,
    };
    crate::codex_client::translate_request(req.source_format, Format::Claude, &ctx, body, &client)
        .map(Bytes::from)
        .map_err(error)
}

/// `tool_search` is the request's pinned `upstream.claude.tool-search`.
pub(crate) async fn response(
    req: ExecRequest,
    translated: Bytes,
    mut response: ExecResponse,
    tool_search: bool,
) -> Result<ExecResponse, ExecError> {
    let pair = crate::xlate::pair(req.response_format, Format::Claude);
    if pair.is_none() && req.response_format != Format::Claude {
        return Err(ExecError::local(
            501,
            FailureScope::Request,
            "Claude response translation pair is not registered",
        ));
    }
    if let Some(pair) = pair {
        response.body = transform(pair, req, translated, response.body, tool_search).await?;
    }
    Ok(response)
}

async fn transform(
    pair: &'static Pair,
    req: ExecRequest,
    translated: Bytes,
    body: ResponseBody,
    tool_search: bool,
) -> Result<ResponseBody, ExecError> {
    let context = ResponseCtx {
        model: &req.model,
        original_request: &req.original_body,
        translated_request: &translated,
        tool_search,
    };
    // EnsureResponsesUsageDetails on every translated Responses payload.
    let responses = req.response_format == Format::OpenAIResponse && req.operation == Operation::Generate;
    if req.stream && req.operation == Operation::Generate {
        match body {
            ResponseBody::Stream(stream) => Ok(ResponseBody::Stream(streaming(
                stream,
                (pair.stream)(&context),
                responses,
                req.usage.clone(),
            ))),
            ResponseBody::Buffered(_) => Err(ExecError::local(
                502,
                FailureScope::Request,
                "Claude upstream did not send an event stream",
            )),
        }
    } else {
        let body = match body {
            ResponseBody::Buffered(body) => body,
            ResponseBody::Stream(mut stream) => {
                let mut body = BytesMut::new();
                while let Some(event) = stream.next().await {
                    body.extend_from_slice(&event?);
                }
                body.freeze()
            }
        };
        if req.operation == Operation::CountTokens {
            let transform = pair.count_tokens.ok_or_else(|| {
                ExecError::local(501, FailureScope::Request, "Claude count translation is not registered")
            })?;
            return Ok(ResponseBody::Buffered(Bytes::from(
                transform(&context, &body).map_err(error)?,
            )));
        }
        // ApplyPatchTranslationError or an empty translation: Go's sanitized 502, whose
        // deferred TrackFailure publishes no tokens.
        let out = (pair.non_stream)(&context, &body)
            .ok()
            .filter(|out| !out.is_empty())
            .ok_or_else(|| {
                publish_apply_patch_failure(&req.usage);
                apply_patch_error()
            })?;
        Ok(ResponseBody::Buffered(Bytes::from(if responses {
            ensure_responses_usage_details(&out)
        } else {
            out
        })))
    }
}

/// Go `reporter.PublishFailure(statusErr{502, ApplyPatchUpstreamErrorMessage})`: the
/// rejection publishes no tokens, even after stream usage was seen.
fn publish_apply_patch_failure(usage: &crate::exec::UsageSink) {
    usage.publish_failure(502, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR);
}

/// helps.ApplyPatchUpstreamErrorMessage with Go's 502 `statusErr`: a plain status error,
/// so the conductor classifies it by status (it is not request-scoped) and fails over.
fn apply_patch_error() -> ExecError {
    ExecError::local(
        502,
        crate::upstream::scope_for(502),
        crate::xlate::APPLY_PATCH_UPSTREAM_ERROR,
    )
}

/// The state of one translated stream.
struct Streaming {
    upstream: ExecStream,
    translator: Box<dyn StreamTranslator>,
    responses: bool,
    usage: crate::exec::UsageSink,
    ready: VecDeque<Bytes>,
    error: Option<ExecError>,
    done: bool,
}
impl Streaming {
    fn emit(&mut self, events: Vec<Bytes>) {
        let usage = self.responses && !self.translator.tool_input_failed();
        self.ready.extend(events.into_iter().map(|e| {
            if usage {
                Bytes::from(ensure_responses_usage_details(&e))
            } else {
                e
            }
        }));
    }

    /// Ends the stream with `error`, after the Responses frame still being joined
    /// (Go's responsesSSEFramer.Flush).
    fn fail(&mut self, error: ExecError) {
        let pending = self.translator.flush_frames();
        self.ready.extend(pending);
        self.error = Some(error);
        self.done = true;
    }

    /// The transport ended: `None` cleanly, else with its error.
    fn end(&mut self, transport: Option<ExecError>) {
        self.done = true;
        let finalized = self.translator.finalize_tool_input();
        self.emit(finalized);
        if self.translator.tool_input_failed() {
            publish_apply_patch_failure(&self.usage);
            return self.fail(apply_patch_error());
        }
        if let Some(error) = transport {
            return self.fail(error);
        }
        match self.translator.finish() {
            Ok(events) => self.emit(events),
            Err(e) => self.fail(stream_error(e)),
        }
    }
}

/// The next translated event, reading upstream events until one yields output.
async fn next_event(mut state: Streaming) -> Option<(Result<Bytes, ExecError>, Streaming)> {
    loop {
        if let Some(event) = state.ready.pop_front() {
            return Some((Ok(event), state));
        }
        if let Some(error) = state.error.take() {
            return Some((Err(error), state));
        }
        if state.done {
            return None;
        }
        match state.upstream.next().await {
            Some(Ok(event)) => match state.translator.event(&event) {
                Ok(events) => {
                    state.emit(events);
                    if state.translator.tool_input_failed() {
                        publish_apply_patch_failure(&state.usage);
                        state.error = Some(apply_patch_error());
                        state.done = true;
                    }
                }
                Err(e) => state.fail(stream_error(e)),
            },
            Some(Err(error)) => state.end(Some(error)),
            None => state.end(None),
        }
    }
}

/// Go's translated stream loop (claude_executor_stream.go): each upstream event goes
/// through the translator; Responses frames get usage details unless apply_patch input
/// failed, and a failure ends the stream with a 502 after that event's frames
/// (StopApplyPatchStream). When the transport ends, cleanly or not, tool input is
/// finalized first (EndApplyPatchStream); a failure there replaces any transport error.
/// An apply_patch failure publishes no tokens (RecordApplyPatchStreamFailure); other
/// failures keep the stream usage seen so far.
fn streaming(
    upstream: ExecStream,
    translator: Box<dyn StreamTranslator>,
    responses: bool,
    usage: crate::exec::UsageSink,
) -> ExecStream {
    let state = Streaming {
        upstream,
        translator,
        responses,
        usage,
        ready: VecDeque::new(),
        error: None,
        done: false,
    };
    futures_util::stream::unfold(state, next_event).boxed()
}

/// A response translator rejecting upstream data: a bad gateway, never the client's fault,
/// classified by status like Go's plain `statusErr`.
fn stream_error(error: crate::xlate::Error) -> ExecError {
    ExecError::local(502, crate::upstream::scope_for(502), error.to_string())
}

fn error(error: crate::xlate::Error) -> ExecError {
    ExecError::local(400, FailureScope::Request, error.to_string())
}

#[cfg(test)]
mod tests;
