//! Source: crates/ck-exec/src/aistudio.rs@546ca49d (upload shaping, relay transport and
//! errors); the contract shape follows crates/ck-exec/src/gemini_exec.rs@546ca49d.
//!
//! AI Studio over the internal stream (`docs/EXECUTION-CONTRACT.md`). The Gemini request
//! egress encodes the upload; the executor then shapes it as the old route shaped its
//! translation (the model suffix's thinking, Gemini's default safety settings for a client
//! of another protocol, the image aspect ratio, no `session_id`, a leading and, for a
//! generation, a trailing user turn, upper-case thinking levels, a count without generation
//! fields), the payload rules last, and relays it to the browser session the credential
//! names. The relay's answer becomes Gemini upstream bytes for the Gemini response ingress:
//! a buffered answer as one JSON body, a streamed one as one SSE event per relay chunk.

use bytes::Bytes;
use futures_util::StreamExt;

use crate::aistudio::{
    AiStudioExecutor, PROVIDER, capture_metadata, capture_request, endpoint, header_map, http_request,
    non_stream_captured, normalize_thinking_level, plain_error, status_error,
};
use crate::codec::gemini::request::{Egress, GeminiCapability};
use crate::codec::gemini::response::{Framing, Ingress};
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView};
use crate::exec::{CaptureEvent, CaptureSink, ExecError, FailureScope};
use crate::format::Format;
use crate::gemini::{self as g, MAX_LINE};
use crate::gemini_exec::{Call, copy, encoding, streaming};
use crate::gemini_payload as payload;
use crate::json as gj;
use crate::thinking;
use crate::types::{Attempt, Body, Counted, Execute, Request, Streams, Upstream};
use crate::wsrelay::{self, StreamEvent};

/// The capability key is distinct from Gemini because Compact reaches an explicit refusal.
const DESTINATION: &str = "aistudio";
const WIRE_FORMAT: &str = "gemini";

pub struct AiStudioCapability;
impl Capability for AiStudioCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }
    fn validate(&self, request: RequestView<'_>) -> codec::Result<()> {
        if request.operation == Operation::Compact {
            // Dispatch the refusal through Execute so the client gets the baseline 501.
            Ok(())
        } else {
            GeminiCapability.validate(request)
        }
    }
}

impl Execute for AiStudioExecutor {
    type Capability = AiStudioCapability;
    type Ingress = Ingress;
    fn capability(&self, _attempt: &Attempt<'_>) -> AiStudioCapability {
        AiStudioCapability
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let stream = upstream_streams(request)?;
        let egress = Egress {
            destination: DESTINATION,
            upstream_stream: stream,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let call = Call::new(attempt, request, "", crate::google_wire::model_name)?;
        let body = shape(attempt, request, &call, upload, false)?;
        let client = &request.client;
        client.usage.request(Format::Gemini, &body);
        let action = if stream {
            "streamGenerateContent"
        } else {
            "generateContent"
        };
        let url = endpoint(&call.base_model, action, client.alt.unwrap_or_default());
        let session = crate::session::cpa_session_id(client.session);
        let custom = crate::headers::custom_headers(&attempt.credential.attributes, client.headers, session.as_deref());
        let relayed = http_request(url, Bytes::from(body), custom);
        let capture = client.usage.capture().clone();
        let credential = attempt.credential;
        let anthropic = client_format(request)? == Format::Claude;
        if !stream {
            let answer = non_stream_captured(&self.relay, &capture, credential, &relayed).await?;
            if !(200..300).contains(&answer.status) {
                return Err(status_error(answer.status, answer.body));
            }
            let framing = if crate::gostr::trim_space(&answer.body).starts_with(b"[") {
                Framing::JsonArray
            } else {
                Framing::Json
            };
            let ingress = Ingress::with_framing(
                streams.response,
                attempt.identity,
                Operation::Generate,
                framing,
                MAX_LINE as u64,
            )
            .map_err(encoding)?
            .for_anthropic_client(anthropic)
            .preserve_candidate_index_presence();
            return Ok(Upstream {
                status: 200,
                headers: header_map(&answer.headers),
                body: futures_util::stream::once(async move { Ok(Bytes::from(answer.body)) }).boxed(),
                ingress,
            });
        }
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::Generate,
            BodyMode::Streaming,
            MAX_LINE as u64,
        )
        .map_err(encoding)?
        .for_anthropic_client(anthropic)
        .preserve_candidate_index_presence();
        let fail = |message: String| {
            capture.record(CaptureEvent::ResponseError(&message));
            plain_error(message)
        };
        capture_request(&capture, credential, &relayed);
        let mut events = self.relay.stream(&credential.id, &relayed).await.map_err(fail)?;
        let first = events
            .recv()
            .await
            .ok_or_else(|| fail("wsrelay: stream closed before start".into()))?;
        if first.status > 0 && !(200..300).contains(&first.status) {
            return Err(refused_start(&capture, first, &mut events).await);
        }
        let headers = header_map(&first.headers);
        let state = Events {
            first: Some(first),
            events,
            ended: false,
            capture,
            metadata_logged: false,
        };
        Ok(Upstream {
            status: 200,
            headers,
            body: state.into_body(),
            ingress,
        })
    }

    /// `CountTokens`: no custom headers and no alt; a missing or zero count is an error.
    async fn count_tokens(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Counted<Ingress>, ExecError> {
        let egress = Egress {
            destination: DESTINATION,
            upstream_stream: false,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let call = Call::new(attempt, request, "", crate::google_wire::model_name)?;
        let body = shape(attempt, request, &call, upload, true)?;
        let relayed = http_request(endpoint(&call.base_model, "countTokens", ""), body.into(), Vec::new());
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::CountTokens,
            BodyMode::Buffered,
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let capture = request.client.usage.capture().clone();
        let answer = non_stream_captured(&self.relay, &capture, attempt.credential, &relayed).await?;
        if !(200..300).contains(&answer.status) {
            return Err(status_error(answer.status, answer.body));
        }
        if gj::get(&answer.body, "totalTokens").int() <= 0 {
            return Err(plain_error("wsrelay: totalTokens missing in response"));
        }
        Ok(Counted::Upstream(Upstream {
            status: 200,
            headers: http::HeaderMap::new(),
            body: futures_util::stream::once(async move { Ok(Bytes::from(answer.body)) }).boxed(),
            ingress,
        }))
    }

    /// The old route's answer to `/responses/compact`.
    async fn compact(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        Err(g::status_err(501, "/responses/compact not supported"))
    }
}

/// Whether the browser streams: as the Gemini route's action says when the client named
/// one, else as the request's `stream` member says.
fn upstream_streams(request: &Request<'_>) -> Result<bool, ExecError> {
    match request.client.streaming {
        Some(stream) => Ok(stream),
        None => streaming(request.validated().view().document).map_err(encoding),
    }
}

/// The old route's `translateRequest` after its translation, on the encoded upload: the
/// suffix's thinking, the upstream model where the body names one, Gemini's default safety
/// settings for another protocol's client, then the AI Studio cleanup, the payload rules last.
fn shape(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    call: &Call<'_>,
    upload: Vec<u8>,
    count: bool,
) -> Result<Vec<u8>, ExecError> {
    let source = client_format(request)?;
    let mut upload = upload;
    let original = request.client.original;
    // The Chat and Claude pairs named the model in the upload; Gemini and Responses did not.
    if matches!(source, Format::OpenAI | Format::Claude) {
        gj::set_str(&mut upload, "model", &call.base_model);
    }
    if source != Format::Gemini {
        // Cross-format pairs add Gemini defaults only when the caller supplied no policy.
        upload = payload::attach_default_safety_settings(upload, "safetySettings");
        // The old pair applied the caller's summary intent before model-aware shaping.
        let summary = thinking::extract_translated_summary_config(original, source.as_str(), WIRE_FORMAT);
        upload = thinking::apply_summary_config_for_model(&upload, WIRE_FORMAT, &call.base_model, summary);
    } else {
        upload = payload::normalize_contents(&upload);
    }
    let baseline = call.baseline("", &upload);
    // As on the old route, apply model-aware thinking and its suffix after translation.
    let body = thinking::apply_thinking_with_source_payload(
        &upload,
        original,
        original,
        attempt.model,
        source.as_str(),
        Format::Gemini.as_str(),
        PROVIDER,
        true,
    )
    .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))?;
    let mut body = body;
    body = payload::fix_image_aspect_ratio(&call.base_model, body);
    body = payload::delete(body, "session_id");
    body = payload::ensure_leading_user_content(body, "contents");
    if !count {
        body = payload::ensure_trailing_user_content(body, "contents");
    }
    body = normalize_thinking_level(body);
    if count {
        for path in ["generationConfig", "tools", "safetySettings"] {
            body = payload::delete(body, path);
        }
    }
    Ok(call.rules("", baseline.as_deref().unwrap_or_default(), body))
}

/// The client's protocol, as `Format` names it.
fn client_format(request: &Request<'_>) -> Result<Format, ExecError> {
    let doc = request.validated().view().document;
    let protocol = doc
        .required(doc.root(), "x_ck")
        .and_then(|x| doc.required(x, "original_protocol"))
        .map_err(encoding)?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name).map_err(encoding)? {
            return Ok(format);
        }
    }
    Err(encoding(crate::codec::Error::Schema))
}

/// A first relay event with a non-2xx status: the attempt's failure, with every payload until
/// the stream ends (or its first error's text when it carried none).
async fn refused_start(
    capture: &CaptureSink,
    first: StreamEvent,
    events: &mut tokio::sync::mpsc::Receiver<StreamEvent>,
) -> ExecError {
    capture_metadata(capture, first.status, &first.headers);
    if !first.payload.is_empty() {
        capture.record(CaptureEvent::ResponseChunk(&first.payload));
    }
    let mut body = first.payload.clone();
    if first.kind != wsrelay::STREAM_END {
        while let Some(event) = events.recv().await {
            if let Some(error) = &event.error {
                capture.record(CaptureEvent::ResponseError(error));
                if body.is_empty() {
                    body.extend_from_slice(error.as_bytes());
                }
                break;
            }
            if !event.payload.is_empty() {
                capture.record(CaptureEvent::ResponseChunk(&event.payload));
            }
            body.extend_from_slice(&event.payload);
            if event.kind == wsrelay::STREAM_END {
                break;
            }
        }
    }
    status_error(first.status, body)
}

/// The relay events of a streamed answer as Gemini SSE bytes (Go's `processEvent`): each
/// chunk is one whole event, a relayed 2xx answer the last one, and a relay error or a
/// relayed non-2xx answer the terminal failure.
struct Events {
    first: Option<StreamEvent>,
    events: tokio::sync::mpsc::Receiver<StreamEvent>,
    ended: bool,
    capture: CaptureSink,
    /// Go's `metadataLogged`: the first status-bearing event's metadata only.
    metadata_logged: bool,
}

impl Events {
    fn into_body(self) -> Body {
        futures_util::stream::unfold(self, |mut state| async move {
            while !state.ended {
                let event = match state.first.take() {
                    Some(first) => Some(first),
                    None => state.events.recv().await,
                };
                if let Some(item) = state.process(event) {
                    return Some((item, state));
                }
            }
            None
        })
        .boxed()
    }

    /// The bytes or failure `event` yields, if any.
    fn process(&mut self, event: Option<StreamEvent>) -> Option<Result<Bytes, ExecError>> {
        // The relay ends every stream with a terminal event; a vanished one ends it too.
        let Some(event) = event else {
            self.ended = true;
            return None;
        };
        if let Some(error) = event.error {
            self.capture.record(CaptureEvent::ResponseError(&error));
            self.ended = true;
            return Some(Err(plain_error(format!("wsrelay: {error}"))));
        }
        let status_event = matches!(event.kind.as_str(), wsrelay::STREAM_START | wsrelay::HTTP_RESPONSE);
        if status_event && !self.metadata_logged && event.status > 0 {
            capture_metadata(&self.capture, event.status, &event.headers);
            self.metadata_logged = true;
        }
        match event.kind.as_str() {
            wsrelay::STREAM_CHUNK if !event.payload.is_empty() => {
                self.capture.record(CaptureEvent::ResponseChunk(&event.payload));
                sse_event(event.payload).map(Ok)
            }
            wsrelay::STREAM_END => {
                self.ended = true;
                None
            }
            wsrelay::HTTP_RESPONSE => {
                if !event.payload.is_empty() {
                    self.capture.record(CaptureEvent::ResponseChunk(&event.payload));
                }
                self.ended = true;
                // Go 5ec31442: a relayed non-2xx answer ends the stream with its status.
                if !(200..300).contains(&event.status) {
                    let error = status_error(event.status, event.payload);
                    self.capture
                        .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
                    return Some(Err(error));
                }
                sse_event(event.payload).map(Ok)
            }
            _ => None,
        }
    }
}

/// The relay can send bare JSON or already-framed SSE; give the Gemini scanner complete
/// frames, preserving every event when the relay includes more than one in a chunk.
fn sse_event(payload: Vec<u8>) -> Option<Bytes> {
    let text = crate::gostr::trim_space(&payload);
    if text.is_empty() || text == b"[DONE]" {
        return None;
    }
    if text.starts_with(b"{") || text.starts_with(b"[") {
        return Some(Bytes::from([b"data: ".as_slice(), text, b"\n\n"].concat()));
    }
    if payload.ends_with(b"\n\n") || payload.ends_with(b"\r\n\r\n") {
        Some(payload.into())
    } else {
        Some(Bytes::from([text, b"\n\n"].concat()))
    }
}
