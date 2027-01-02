//! AI Studio over the internal stream. The Gemini request egress encodes the upload; the
//! executor then shapes it (the model suffix's thinking, Gemini's default safety settings for a client
//! of another protocol, the image aspect ratio, no `session_id`, a leading and, for a
//! generation, a trailing user turn, upper-case thinking levels, a count without generation
//! fields), the payload rules last, and relays it to the browser session the credential
//! names. The relay's answer becomes Gemini upstream bytes for the Gemini response ingress:
//! a buffered answer as one JSON body, a streamed one as whole SSE events. An answer the
//! relay cut off fails, after the usage it had reported whole is published.

use bytes::Bytes;
use ck_stream::Writer;
use futures_util::StreamExt;

use crate::aistudio::{
    AiStudioExecutor, PROVIDER, capture_metadata, capture_request, endpoint, header_map, http_request,
    non_stream_captured, normalize_thinking_level, plain_error, status_error,
};
use crate::codec::client_tools::ClientTools;
use crate::codec::gemini::request::{Egress, GeminiCapability};
use crate::codec::gemini::response::{Framing, Ingress};
use crate::codec::{self, BodyMode, Capability, Operation, RequestEgress, RequestView, ResponseIngress};
use crate::exec::{CaptureEvent, CaptureSink, ExecError, FailureScope, copy, encoding, source, streaming};
use crate::format::Format;
use crate::gemini::{self as g, MAX_LINE};
use crate::gemini_exec::Call;
use crate::gemini_payload as payload;
use crate::json as gj;
use crate::proxy::MAX_ERROR_BODY;
use crate::thinking;
use crate::types::{Attempt, Body, Counted, Execute, Request, Streams, Upstream};
use crate::wsrelay::{self, HttpRequest, StreamEvent};

mod framer;
use framer::{Framer, event_data, sse_event};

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
        let anthropic = source(request.validated().view().document).map_err(encoding)? == Format::Claude;
        let tools = ClientTools::of(request.validated().view().document).map_err(encoding)?;
        client.usage.mark_sent();
        let mut upstream = if stream {
            self.streaming(attempt, streams.response, capture, &relayed).await?
        } else {
            self.buffered(attempt, streams.response, &capture, &relayed, request.reply_limit)
                .await?
        };
        upstream.ingress = upstream
            .ingress
            .for_anthropic_client(anthropic)
            .preserve_candidate_index_presence()
            .with_tools(tools, call.foreign());
        Ok(upstream)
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
        let answer = non_stream_captured(
            &self.relay,
            &capture,
            attempt.credential,
            &relayed,
            request.reply_limit,
            &mut Vec::new(),
        )
        .await?;
        if !(200..300).contains(&answer.status) {
            return Err(status_error(answer.status, &answer.headers, answer.body));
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

    /// AI Studio has no compaction: the refusal of `/responses/compact`.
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

/// Go's `translateRequest` after its translation, on the encoded upload: the suffix's
/// thinking, the upstream model where the body names one, Gemini's default safety settings
/// for another protocol's client, then the AI Studio cleanup, the payload rules last.
fn shape(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    call: &Call<'_>,
    upload: Vec<u8>,
    count: bool,
) -> Result<Vec<u8>, ExecError> {
    let source = source(request.validated().view().document).map_err(encoding)?;
    let mut upload = upload;
    let original = request.client.original;
    // The Chat and Claude pairs named the model in the upload; Gemini and Responses did not.
    if matches!(source, Format::OpenAI | Format::Claude) {
        gj::set_str(&mut upload, "model", &call.base_model);
    }
    if source != Format::Gemini {
        // Another protocol's client gets the Gemini defaults only when it supplied no policy.
        upload = payload::attach_default_safety_settings(upload, "safetySettings");
        // The caller's summary intent goes in before the model-aware shaping below reads it.
        let summary = thinking::extract_translated_summary_config(original, source.as_str(), WIRE_FORMAT);
        upload = thinking::apply_summary_config_for_model(&upload, WIRE_FORMAT, &call.base_model, summary);
    } else {
        upload = payload::normalize_contents(&upload);
    }
    let baseline = call.baseline("", &upload);
    // Model-aware thinking and its suffix apply to the encoded upload.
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
    call.rules("", baseline.as_deref().unwrap_or_default(), body)
        .map(normalize_thinking_level)
}

impl AiStudioExecutor {
    /// The relay's whole answer behind one JSON (or JSON array) ingress.
    async fn buffered(
        &self,
        attempt: &Attempt<'_>,
        response: &mut Writer,
        capture: &CaptureSink,
        relayed: &HttpRequest,
        reply_limit: Option<usize>,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let mut received = Vec::new();
        let relay = &self.relay;
        let answer = non_stream_captured(relay, capture, attempt.credential, relayed, reply_limit, &mut received).await;
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                publish_usage(attempt, response, &reported_usage(&received));
                return Err(error);
            }
        };
        if !(200..300).contains(&answer.status) {
            // What was streamed before the status counts first, then the failing body.
            let mut usage = reported_usage(&received);
            if usage.is_empty() {
                usage = reported_usage(&answer.body);
            }
            publish_usage(attempt, response, &usage);
            return Err(status_error(answer.status, &answer.headers, answer.body));
        }
        let framing = if crate::gostr::trim_space(&answer.body).starts_with(b"[") {
            Framing::JsonArray
        } else {
            Framing::Json
        };
        let ingress = Ingress::with_framing(
            response,
            attempt.identity,
            Operation::Generate,
            framing,
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        Ok(Upstream {
            status: 200,
            headers: header_map(&answer.headers),
            body: futures_util::stream::once(async move { Ok(Bytes::from(answer.body)) }).boxed(),
            ingress,
        })
    }

    /// The relay's events behind the SSE ingress, once the browser has started the answer.
    async fn streaming(
        &self,
        attempt: &Attempt<'_>,
        response: &mut Writer,
        capture: CaptureSink,
        relayed: &HttpRequest,
    ) -> Result<Upstream<Ingress>, ExecError> {
        let ingress = Ingress::new(
            response,
            attempt.identity,
            Operation::Generate,
            BodyMode::Streaming,
            MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let fail = |message: String| {
            capture.record(CaptureEvent::ResponseError(&message));
            plain_error(message)
        };
        capture_request(&capture, attempt.credential, relayed);
        let mut events = self.relay.stream(&attempt.credential.id, relayed).await.map_err(fail)?;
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
            framer: Framer::default(),
            failure: None,
            begun: false,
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
}

/// The whole `usageMetadata` objects at the top level of a cut-off answer (a JSON object or an
/// array of them), each as a Gemini body of its own.
fn reported_usage(received: &[u8]) -> Vec<Vec<u8>> {
    let mut bodies = Vec::new();
    let mut keep = |usage: gj::Res<'_>| {
        if usage.is_object() && gj::valid(usage.raw()) {
            bodies.push([b"{\"usageMetadata\":".as_slice(), usage.raw(), b"}"].concat());
        }
    };
    let text = crate::gostr::trim_space(received);
    if text.starts_with(b"[") {
        gj::parse(received).each(|_, body| {
            keep(body.get("usageMetadata"));
            true
        });
    } else if text.starts_with(b"{") {
        keep(gj::get(received, "usageMetadata"));
    }
    bodies
}

/// Publishes the usage `bodies` of a failed buffered answer, without completing the response.
fn publish_usage(attempt: &Attempt<'_>, response: &mut Writer, bodies: &[Vec<u8>]) {
    if bodies.is_empty() {
        return;
    }
    // An unfinished array publishes each whole element and no `done`.
    let published = Ingress::with_framing(
        response,
        attempt.identity,
        Operation::Generate,
        Framing::JsonArray,
        MAX_LINE as u64,
    )
    .and_then(|mut ingress| ingress.advance(response, &[b"[".as_slice(), &bodies.join(&b','), b","].concat()));
    if let Err(error) = published {
        tracing::warn!(%error, "aistudio: the usage of a failed answer was not published");
    }
}

/// A first relay event with a non-2xx status: the attempt's failure, with every payload until
/// the stream ends (or its first error's text when it carried none) or the error-body limit.
pub(crate) async fn refused_start(
    capture: &CaptureSink,
    first: StreamEvent,
    events: &mut tokio::sync::mpsc::Receiver<StreamEvent>,
) -> ExecError {
    capture_metadata(capture, first.status, &first.headers);
    if !first.payload.is_empty() {
        capture.record(CaptureEvent::ResponseChunk(&first.payload));
    }
    let mut body = first.payload;
    body.truncate(MAX_ERROR_BODY);
    if first.kind != wsrelay::STREAM_END {
        while body.len() < MAX_ERROR_BODY
            && let Some(event) = events.recv().await
        {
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
            let room = MAX_ERROR_BODY - body.len();
            body.extend_from_slice(&event.payload[..event.payload.len().min(room)]);
            if event.kind == wsrelay::STREAM_END {
                break;
            }
        }
    }
    status_error(first.status, &first.headers, body)
}

/// The relay events of a streamed answer as Gemini SSE bytes (Go's `processEvent`): the
/// chunks' events, a relayed 2xx answer the last one, and a relay error or a relayed non-2xx
/// answer the terminal failure.
struct Events {
    first: Option<StreamEvent>,
    events: tokio::sync::mpsc::Receiver<StreamEvent>,
    framer: Framer,
    /// The terminal failure, once the usage published before it is out.
    failure: Option<ExecError>,
    /// Bytes of the answer are out.
    begun: bool,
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
                    state.begun |= item.as_ref().is_ok_and(|bytes| !bytes.is_empty());
                    return Some((item, state));
                }
            }
            state.failure.take().map(|error| (Err(error), state))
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
            return Some(self.fail(plain_error(format!("wsrelay: {error}"))));
        }
        let status_event = matches!(event.kind.as_str(), wsrelay::STREAM_START | wsrelay::HTTP_RESPONSE);
        if status_event && !self.metadata_logged && event.status > 0 {
            capture_metadata(&self.capture, event.status, &event.headers);
            self.metadata_logged = true;
        }
        match event.kind.as_str() {
            wsrelay::STREAM_CHUNK if !event.payload.is_empty() => {
                self.capture.record(CaptureEvent::ResponseChunk(&event.payload));
                // Empty for a held fragment: the upstream is active, so its idle time restarts.
                Some(Ok(self.framer.feed(&event.payload).unwrap_or_default()))
            }
            wsrelay::STREAM_END => {
                self.ended = true;
                self.framer.finish().map(Ok)
            }
            wsrelay::HTTP_RESPONSE => {
                if !event.payload.is_empty() {
                    self.capture.record(CaptureEvent::ResponseChunk(&event.payload));
                }
                self.ended = true;
                // Go 5ec31442: a relayed non-2xx answer ends the stream with its status.
                if !(200..300).contains(&event.status) {
                    let error = status_error(event.status, &event.headers, event.payload);
                    self.capture
                        .record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
                    return Some(self.fail(error));
                }
                let framer = &mut self.framer;
                let body = [framer.finish(), framer.feed(&event.payload), framer.finish()];
                let body = body.into_iter().flatten().collect::<Vec<_>>().concat();
                (!body.is_empty()).then(|| Ok(body.into()))
            }
            _ => None,
        }
    }

    /// The stream's failure, after the usage its unfinished event had reported. Before the
    /// first event that usage stays out: a Gemini client would receive it as the start of the
    /// answer, and the request could no longer move to another credential.
    fn fail(&mut self, error: ExecError) -> Result<Bytes, ExecError> {
        let usage = reported_usage(&event_data(self.framer.unfinished()));
        if !self.begun || usage.is_empty() {
            return Err(error);
        }
        self.failure = Some(error);
        Ok(usage.iter().flat_map(|body| sse_event(body)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::refused_start;
    use crate::exec::CaptureSink;
    use crate::proxy::MAX_ERROR_BODY;
    use crate::wsrelay::{STREAM_CHUNK, STREAM_START, StreamEvent};

    #[tokio::test]
    async fn relay_retry_after_applies_to_the_requested_model() {
        let (_tx, mut events) = tokio::sync::mpsc::channel(1);
        let first = StreamEvent {
            kind: crate::wsrelay::STREAM_END.into(),
            status: 429,
            headers: [("Retry-After".into(), vec!["65".into()])].into(),
            ..StreamEvent::default()
        };
        let error = refused_start(&CaptureSink::default(), first, &mut events).await;
        assert_eq!(error.scope, crate::exec::FailureScope::Model);
        assert_eq!(error.retry_after, Some(std::time::Duration::from_secs(65)));
    }

    /// The browser never ends the refusal, so only the limit does.
    #[tokio::test]
    async fn an_endless_refusal_is_cut_at_the_error_body_limit() {
        let (tx, mut events) = tokio::sync::mpsc::channel(1);
        let browser = tokio::spawn(async move {
            let chunk = StreamEvent {
                kind: STREAM_CHUNK.into(),
                payload: vec![b'x'; (1 << 20) + 1],
                ..StreamEvent::default()
            };
            while tx.send(chunk.clone()).await.is_ok() {}
        });
        let first = StreamEvent {
            kind: STREAM_START.into(),
            status: 403,
            ..StreamEvent::default()
        };
        let error = refused_start(&CaptureSink::default(), first, &mut events).await;
        assert_eq!((error.status, error.body.len()), (403, MAX_ERROR_BODY));
        drop(events);
        browser.await.unwrap();
    }
}
