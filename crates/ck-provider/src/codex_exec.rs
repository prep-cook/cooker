//! The Codex executor over the internal stream: generation
//! goes to `/responses` and a native compact to `/responses/compact` through the Responses
//! request egress, and a token count is local (the Codex backend has no count endpoint).
//!
//! The executor adjusts its own encoded upload, never the client body, in Go's order: the
//! Codex backend's required members (`codex_upload`), the model suffix's thinking, the Codex
//! body rules (`codex_request::shape_body`), the reasoning replay of Claude clients, the
//! prompt cache key, the input ids, and the payload rules last. Generation always streams
//! upstream, as the backend requires; the client's own `stream` only picks Go's rule set.
//! Upstream events pass through the Codex event rules (`codex_events`) into the Responses
//! response ingress. The HTTP transport, headers and quota snapshots are the old path's
//! (`CodexExecutor::open`, `codex_request::http_headers`). A Responses WebSocket turn
//! (`codex_ws::turns`) shapes its frame here too, for [`Call::Websocket`].

use crate::rawjson;
use std::sync::Arc;

use crate::codec::document::{Document, Value};
use crate::codec::images;
use crate::codec::responses::request::{CodexCapability as CodexRequests, Egress};
use crate::codec::responses::response::Ingress;
use crate::codec::{self, BodyMode, Capability, Media, Operation, RequestEgress, RequestView, ResponseIngress};
use crate::exec::{ExecError, FailureScope, UsageSink};
use crate::format::Format;
use ck_stream::{ScratchLease, Writer};

use crate::codex::{CodexExecutor, ErrorBody};
use crate::codex_capture::Wire;
use crate::codex_events::{self as events, Backend, Events};
use crate::codex_replay::Scope;
use crate::codex_request::{self as request, Call, Settings, View};
use crate::codex_response::SCANNER_MAX_LINE;
use crate::codex_shape::{self, ClientBody, ClientFacts, Inbound};
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};

/// The capability key of Codex credentials.
pub const DESTINATION: &str = "codex";

/// Responses generation, its token count, and the Responses native compact; Alpha Search
/// for a credential that may serve it (`CodexExecutor::alpha_allowed`); image generation and
/// edits (`codex_media`).
#[derive(Clone, Copy, Default)]
pub struct CodexCapability {
    alpha: bool,
    images: crate::codex_media::Route,
}

impl Capability for CodexCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn admits(&self, operation: Operation) -> bool {
        operation.is_text()
            || (self.alpha && operation == Operation::AlphaSearch)
            || matches!(operation, Operation::Media(Media::ImageGenerate | Media::ImageEdit))
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        match view.operation {
            Operation::Generate | Operation::Compact => CodexRequests.validate(view),
            // A count is valid exactly when the generation it projects is.
            Operation::CountTokens => CodexRequests.validate(RequestView {
                operation: Operation::Generate,
                ..view
            }),
            Operation::AlphaSearch => crate::codec::search::check_request(view.document),
            Operation::Media(Media::ImageGenerate | Media::ImageEdit) => {
                // The tool's main model does not change what the body can express.
                let target = if self.images.direct(view.document)? {
                    images::Destination::OpenAi
                } else {
                    images::Destination::Codex("")
                };
                crate::media_exec::check_images(view, target)
            }
            Operation::Media(_) => Err(codec::Error::Unsupported),
        }
    }
}

impl Execute for CodexExecutor {
    type Capability = CodexCapability;
    type Ingress = CodexIngress;

    fn capability(&self, attempt: &Attempt<'_>) -> CodexCapability {
        CodexCapability {
            alpha: self.alpha_allowed(attempt.credential, attempt.cfg),
            images: crate::codex_media::Route::of(attempt),
        }
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<CodexIngress>, ExecError> {
        match request.validated().view().operation {
            Operation::AlphaSearch => return self.alpha(attempt, request, streams).await,
            Operation::Media(media) => return self.serve_images(attempt, request, streams, media).await,
            _ => {}
        }
        crate::codex_siwc::require_token(attempt.credential)?;
        let stream = streaming(request.validated().view().document).map_err(encoding)?;
        let upload = encode(&request.validated(), streams.request, true)?;
        let shaped = Shape::new(attempt, request, &upload)?;
        let call = if stream { Call::Stream } else { Call::NonStream };
        let scratch = streams.response.allocator();
        let ingress = generation(streams.response, attempt)?;
        self.generate_http(&shaped, upload, call, scratch, ingress).await
    }

    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<CodexIngress>, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }

    async fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<CodexIngress>, ExecError> {
        crate::codex_siwc::require_token(attempt.credential)?;
        let upload = encode(&request.validated(), streams.request, false)?;
        let shaped = Shape::new(attempt, request, &upload)?;
        let ingress = Ingress::new(
            streams.response,
            attempt.identity,
            Operation::Compact,
            BodyMode::Buffered,
            SCANNER_MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let (view, settings) = shaped.view();
        let mut body = shaped.compact(upload, &view, &settings)?;
        let upstream = self
            .post_shaped(&view, &settings, &mut body, Call::Compact, request.client.usage)
            .await
            .map_err(crate::codex::compact_error)?;
        let restored = events::compaction(upstream.body, body.optimized);
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: Box::pin(futures_util::TryStreamExt::map_err(
                restored,
                crate::codex::compact_error,
            )),
            ingress: CodexIngress::Responses(Box::new(ingress)),
        })
    }
}

impl CodexExecutor {
    /// Generation over HTTP: `upload` shaped by `shape` for `call`, posted, its events
    /// read through the Codex rules into `ingress`.
    pub(crate) async fn generate_http(
        &self,
        shape: &Shape<'_>,
        upload: Vec<u8>,
        call: Call,
        scratch: Writer,
        ingress: CodexIngress,
    ) -> Result<Upstream<CodexIngress>, ExecError> {
        let (view, settings) = shape.view();
        let mut body = shape.generate(upload, &view, &settings, call, &self.replay)?;
        let upstream = self
            .post_shaped(&view, &settings, &mut body, call, shape.request.client.usage)
            .await?;
        let replay = Some((self.replay.clone(), body.scope));
        let mut rules = Events::new(
            scratch,
            body.optimized,
            Backend::Codex {
                model_level_cooling: settings.model_level_cooling,
            },
            replay,
        );
        // A WebSocket turn that fell back to HTTP stays on its connection's account.
        if settings.bootstrap_buffering && call == Call::Stream && shape.request.client.execution_session.is_none() {
            rules = rules.holding(settings.bootstrap_timeout);
        }
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: events::body(upstream.body, rules),
            ingress,
        })
    }

    /// Posts a shaped body with the old path's headers and transport. A non-2xx answer is
    /// the attempt's failure, classified as Go does. The request-side facts and the upstream
    /// exchange go to `usage`; response usage is the canonical stream's. The transport
    /// takes `body.text`, which is left empty.
    async fn post_shaped(
        &self,
        view: &View<'_>,
        settings: &Settings,
        body: &mut Shaped<'_>,
        call: Call,
        usage: &UsageSink,
    ) -> Result<crate::proxy::Upstream, ExecError> {
        let generate = call != Call::Compact;
        let headers = request::http_headers(
            view,
            settings,
            body.headers,
            &body.text,
            &body.base_model,
            body.cache.as_deref(),
            generate,
        );
        let (path, error_body) = match call {
            Call::Stream => ("responses", ErrorBody::Strict),
            Call::NonStream => ("responses", ErrorBody::Lossy),
            _ => ("responses/compact", ErrorBody::Lossy),
        };
        let url = format!("{}/{path}", view.base_url);
        report(usage, generate, &body.text);
        // The request log masks credentials in the captured headers.
        let wire = Wire::new(usage.capture(), view.credential);
        usage.round_trip_started();
        let mut upstream = self
            .open(
                view,
                settings,
                url,
                headers,
                std::mem::take(&mut body.text),
                &body.scope,
                &wire,
                error_body,
                Some(usage),
            )
            .await?;
        upstream.body = observed(upstream.body, usage.clone(), wire);
        Ok(upstream)
    }
}

/// The response decoder of the operation the attempt ran. Boxed: the producer task moves it
/// once, and the variants differ in size.
pub enum CodexIngress {
    Responses(Box<Ingress>),
    Alpha(Box<crate::codec::search::Ingress>),
    Images(Box<images::Ingress>),
}

impl ResponseIngress for CodexIngress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Responses(ingress) => ingress.flush_deadline(),
            Self::Alpha(ingress) => ingress.flush_deadline(),
            Self::Images(ingress) => ingress.flush_deadline(),
        }
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Responses(ingress) => ingress.flush(owner),
            Self::Alpha(ingress) => ingress.flush(owner),
            Self::Images(ingress) => ingress.flush(owner),
        }
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        match self {
            Self::Responses(ingress) => ingress.advance(owner, bytes),
            Self::Alpha(ingress) => ingress.advance(owner, bytes),
            Self::Images(ingress) => ingress.advance(owner, bytes),
        }
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Responses(ingress) => ingress.finish(owner),
            Self::Alpha(ingress) => ingress.finish(owner),
            Self::Images(ingress) => ingress.finish(owner),
        }
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        match self {
            Self::Responses(ingress) => ingress.fail(owner, status, scope),
            Self::Alpha(ingress) => ingress.fail(owner, status, scope),
            Self::Images(ingress) => ingress.fail(owner, status, scope),
        }
    }
}

/// The Responses ingress of one streamed generation on `response`, behind the Codex event
/// rules (`codex_events`), which classify its failure events.
pub(crate) fn generation(response: &mut ck_stream::Writer, attempt: &Attempt<'_>) -> Result<CodexIngress, ExecError> {
    let mut ingress = Ingress::new(
        response,
        attempt.identity,
        Operation::Generate,
        BodyMode::Streaming,
        SCANNER_MAX_LINE as u64,
    )
    .map_err(encoding)?;
    ingress.classified_failures();
    Ok(CodexIngress::Responses(Box::new(ingress)))
}

/// A finished upstream body and what sending it and reading its answer need.
pub(crate) struct Shaped<'r> {
    pub(crate) text: String,
    headers: &'r http::HeaderMap,
    pub(crate) base_model: String,
    pub(crate) cache: Option<String>,
    /// The `collaboration` namespace was renamed upstream.
    pub(crate) optimized: bool,
    scope: Scope,
}

/// What the Codex body rules read from one attempt, with the facts of its encoded upload
/// as the client-side body.
pub(crate) struct Shape<'r> {
    attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    facts: ClientFacts,
    source: Format,
    requested: String,
}

impl<'r> Shape<'r> {
    pub(crate) fn new(attempt: &'r Attempt<'r>, request: &'r Request<'r>, upload: &[u8]) -> Result<Self, ExecError> {
        let requested = rawjson::get(&String::from_utf8_lossy(upload), "model")
            .str()
            .trim()
            .to_owned();
        let mut shape = Self {
            attempt,
            request,
            facts: ClientFacts::default(),
            source: source(request.validated().view().document).map_err(encoding)?,
            requested,
        };
        let facts = ClientFacts::read(&shape.inbound_over(ClientBody::Whole(upload)));
        shape.facts = facts;
        Ok(shape)
    }

    pub(crate) fn inbound(&self) -> Inbound<'_> {
        self.inbound_over(ClientBody::Read(&self.facts))
    }

    fn inbound_over<'a>(&'a self, client_body: ClientBody<'a>) -> Inbound<'a> {
        let client = &self.request.client;
        Inbound {
            model: self.attempt.model,
            requested_model: &self.requested,
            source: self.source,
            response: self.source,
            client_body,
            headers: client.headers,
            request_path: client.route,
            resolved: self.attempt.resolved_model,
            execution_session: client.execution_session,
            derived_session: client.derived_session,
            principal: &client.caller.principal,
        }
    }

    /// The credential's view with the request's explicit session, and its settings.
    pub(crate) fn view(&self) -> (View<'r>, Settings) {
        let session = crate::session::cpa_session_id(self.request.client.session);
        let view = View::for_request(self.attempt.credential, self.attempt.cfg).with_session(session);
        let settings = Settings::scoped(self.attempt.cfg, &view);
        (view, settings)
    }

    /// The model suffix's thinking on `body`, already in `target`'s protocol and edited in place.
    fn think(&self, body: Vec<u8>, target: Format) -> Result<String, ExecError> {
        let caps = self
            .attempt
            .resolved_model
            .map(|r| crate::thinking::ModelCaps::from(&r.info));
        let thought = crate::thinking::apply_request_thinking(
            &crate::thinking::RequestThinking {
                payload: None,
                original: None,
                model: self.attempt.model,
                from: target.as_str(),
                to: target.as_str(),
                provider: "codex",
                resolved: caps.as_ref().map(Some),
                has_request_transformer: false,
                updates_changed: false,
            },
            body,
        )
        .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))?;
        String::from_utf8(thought)
            .map_err(|_| ExecError::local(400, FailureScope::Request, "request body is not valid UTF-8 JSON"))
    }

    /// A `/responses` body: Go's stream and non-stream rules, the replay, the prompt cache
    /// key, the input ids and the payload rules. A WebSocket frame body takes the same steps
    /// with the WebSocket rules and never continues upstream state: the request carries the
    /// expanded history, so `previous_response_id` goes.
    pub(crate) fn generate(
        &self,
        upload: Vec<u8>,
        view: &View<'_>,
        settings: &Settings,
        call: Call,
        replay: &Arc<crate::codex_replay::Cache>,
    ) -> Result<Shaped<'r>, ExecError> {
        let body = crate::codex_upload::require(upload);
        let baseline = settings.payload.baseline("", &body).unwrap_or_default();
        let mut thought = self.think(body, Format::Codex)?;
        if call == Call::Websocket {
            thought = crate::codex_json::delete(thought, "previous_response_id");
        }
        let inbound = self.inbound();
        let shaped = codex_shape::shape_body(&inbound, view, settings, call, thought, baseline);
        let (body, scope) = if self.source == Format::Claude {
            let client = &self.request.client;
            let session = codex_shape::replay_session(shaped.body.as_bytes(), client.headers, client.execution_session);
            let owner = codex_shape::replay_owner(&client.caller.principal, &self.attempt.credential.id);
            let scope = Scope::of(self.attempt.model, shaped.body.as_bytes(), &session, &owner);
            crate::codex_replay::insert(replay, scope, shaped.body)
        } else {
            (shaped.body, Scope::default())
        };
        self.finish(
            view,
            &inbound,
            settings,
            &shaped.finalize,
            body,
            (shaped.optimized, scope),
        )
    }

    /// A `/responses/compact` body: the upload is already the Responses request compact sends.
    fn compact(&self, upload: Vec<u8>, view: &View<'_>, settings: &Settings) -> Result<Shaped<'r>, ExecError> {
        let baseline = settings.payload.baseline("", &upload).unwrap_or_default();
        let thought = self.think(upload, Format::OpenAIResponse)?;
        let inbound = self.inbound();
        let shaped = codex_shape::shape_body(&inbound, view, settings, Call::Compact, thought, baseline);
        self.finish(
            view,
            &inbound,
            settings,
            &shaped.finalize,
            shaped.body,
            (shaped.optimized, Scope::default()),
        )
    }

    /// The prompt cache key, the input ids and the payload rules; a WebSocket body gets the
    /// SIWC WebSocket rules between the last two, as the old WebSocket path applies them.
    fn finish(
        &self,
        view: &View<'_>,
        inbound: &Inbound<'_>,
        settings: &Settings,
        finalize: &request::Finalizer,
        body: String,
        (optimized, scope): (bool, Scope),
    ) -> Result<Shaped<'r>, ExecError> {
        let (body, cache) = codex_shape::prompt_cache_for(inbound, body, None, false);
        let mut body = request::sanitize_input_ids(body);
        if finalize.call == Call::Websocket && view.siwc {
            body = request::siwc_body(
                body,
                Call::Websocket,
                inbound.explicit_instructions(),
                crate::thinking::has_thinking_suffix(self.attempt.model),
            );
        }
        let text = finalize.finish(inbound, settings, body)?;
        Ok(Shaped {
            text,
            headers: self.request.client.headers,
            base_model: request::base_model(self.attempt.model),
            cache,
            optimized,
            scope,
        })
    }
}

/// The upload request egress encodes for this destination, as one body.
pub(crate) fn encode(
    request: &codec::ValidatedRequest<'_>,
    stream: &mut ck_stream::Writer,
    upstream_stream: bool,
) -> Result<Vec<u8>, ExecError> {
    let egress = Egress {
        destination: DESTINATION,
        upstream_stream,
    };
    copy(&egress.encode(request, stream).map_err(encoding)?)
}

/// The client's protocol, as `Format` names it.
pub(crate) fn source(doc: &Document) -> codec::Result<Format> {
    let x = doc.required(doc.root(), "x_ck")?;
    let protocol = doc.required(x, "original_protocol")?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name)? {
            return Ok(format);
        }
    }
    Err(codec::Error::Schema)
}

/// Whether the client streams, which picks Go's stream or non-stream body rules: as its
/// `stream` member says. A Gemini client states it only in its route, which the request
/// handle does not carry, so it counts as streaming.
pub(crate) fn streaming(doc: &Document) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(source(doc)? == Format::Gemini),
    }
}

/// The request-side usage facts of a body sent upstream: the body, for the reasoning
/// effort (as the old path reports it: Codex for generation, Responses for compact), and
/// the model the upstream is expected to serve.
pub(crate) fn report(usage: &UsageSink, generate: bool, body: &str) {
    if !usage.enabled() {
        return;
    }
    let format = if generate {
        Format::Codex
    } else {
        Format::OpenAIResponse
    };
    usage.request(format, body.as_bytes());
    usage.upstream_model(rawjson::get(body, "model").str());
}

/// `body` marking its first byte for `usage` and captured as it arrives.
pub(crate) fn observed(body: crate::types::Body, usage: UsageSink, wire: Wire) -> crate::types::Body {
    let logs = usage.capture().logs_responses();
    let mut first = true;
    Box::pin(futures_util::StreamExt::inspect(body, move |chunk| {
        if let Ok(chunk) = chunk
            && !chunk.is_empty()
        {
            if std::mem::take(&mut first) {
                usage.first_byte();
            }
            if logs {
                wire.chunk(chunk);
            }
        }
    }))
}

/// The encoded upload as one body; the HTTP client takes ownership of it.
pub(crate) fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A failure before anything was sent: a storage failure maps by its inner error;
/// anything else is a gateway defect, since the request passed this destination's fence.
pub(crate) fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_)) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        codec::Error::Storage(ck_stream::Error::Gone) => ExecError::local(410, FailureScope::Request, "stream.gone"),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}
