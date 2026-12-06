// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/openai_compat_exec.rs
//! The OpenAI-compatible executor over the internal stream (`docs/EXECUTION-CONTRACT.md`):
//! Responses generation tries `/responses`, with Chat used only for a missing endpoint.
//! Other generation goes to `/chat/completions`; native compact uses `/responses/compact`.
//!
//! The executor adjusts its own encoded upload for the relay, never the client body, in Go's
//! order: the upstream model, the model suffix's thinking, the configured compatibility
//! rewrites, the prompt cache key, `stream_options`, and the payload rules last.

use crate::codec::chat::request::{ChatCapability, Egress as ChatEgress};
use crate::codec::chat::response::Ingress as ChatIngress;
use crate::codec::document::{Document, Value};
use crate::codec::responses::request::{Egress as ResponsesEgress, ResponsesCapability};
use crate::codec::responses::response::Ingress as ResponsesIngress;
use crate::codec::{self, BodyMode, Capability, Media, Operation, RequestEgress, RequestView};
use crate::exec::{ExecError, FailureScope};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{self, ModelCaps, RequestThinking, parse_suffix};
use bytes::Bytes;
use ck_config::gostr::GoStr;
use ck_stream::{ScratchLease, Writer};

use crate::openai_compat::{self as compat, OpenAICompatExecutor};
use crate::openai_compat_http as wire;
use crate::openai_compat_http::GoHeaders;
use crate::openai_compat_payload as payload;
use crate::types::{Attempt, Counted, Execute, Request, Streams, Upstream};
use crate::upstream::{record_answer, record_failure, record_send};
use sha2::{Digest, Sha256};

use crate::native_responses::{self, Target, Wire};

/// The capability key of OpenAI-compatible relays.
pub const DESTINATION: &str = "openai-compat";

/// The Chat generation path under a relay's base URL.
pub(crate) const CHAT_PATH: &str = "/chat/completions";

const RESPONSES_PATH: &str = "/responses";

/// The native compact path under a relay's base URL.
const COMPACT_PATH: &str = "/responses/compact";

/// Chat generation, its token count, the Responses native compact, and image generation and
/// edits (`openai_compat_media`).
pub struct RelayCapability;

impl Capability for RelayCapability {
    fn destination(&self) -> &'static str {
        DESTINATION
    }

    fn admits(&self, operation: Operation) -> bool {
        operation.is_text() || matches!(operation, Operation::Media(Media::ImageGenerate | Media::ImageEdit))
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        match view.operation {
            Operation::Generate => ChatCapability.validate(view),
            // A count is valid exactly when the generation it projects is.
            Operation::CountTokens => ChatCapability.validate(RequestView {
                operation: Operation::Generate,
                ..view
            }),
            Operation::Compact => ResponsesCapability.validate(view),
            Operation::Media(Media::ImageGenerate) => {
                crate::media_exec::check_images(view, crate::codec::images::Destination::OpenAi)
            }
            Operation::Media(Media::ImageEdit) => crate::media_exec::check_images(
                view,
                crate::openai_compat_media::edit_destination(view.document, crate::openai_compat_media::CHECK_BOUNDARY),
            ),
            Operation::Media(_) | Operation::AlphaSearch => Err(codec::Error::Unsupported),
        }
    }
}

/// Model-specific relay semantics, selected before any attempt sends bytes.
pub struct ModelCapability {
    glm: bool,
}

impl ModelCapability {
    fn new(attempt: &Attempt<'_>) -> Self {
        let (model, _) = thinking::split_suffix(attempt.model);
        Self {
            glm: thinking::glm::is_model(model),
        }
    }
}

impl Capability for ModelCapability {
    fn destination(&self) -> &'static str {
        if self.glm { "glm-chat" } else { DESTINATION }
    }

    fn admits(&self, operation: Operation) -> bool {
        if self.glm {
            operation.is_text()
        } else {
            RelayCapability.admits(operation)
        }
    }

    fn validate(&self, view: RequestView<'_>) -> codec::Result<()> {
        if view.operation == Operation::Generate && source(view.document)? == Format::OpenAIResponse.as_str() {
            return crate::codec::responses::request::validate::validate(view, self.destination());
        }
        self.validate_chat(view)
    }
}

impl ModelCapability {
    fn validate_chat(&self, view: RequestView<'_>) -> codec::Result<()> {
        if self.glm {
            crate::codec::chat::request::GlmCapability.validate(view)
        } else {
            RelayCapability.validate(view)
        }
    }
}

/// The response decoder of the upstream protocol the operation used. Boxed: the producer
/// task moves it once, and the variants differ in size.
pub enum RelayIngress {
    Chat(Box<ChatIngress>),
    Responses(Box<ResponsesIngress>),
    NativeStream(Box<ResponsesIngress>),
    Anthropic(Box<crate::claude::ClaudeIngress>),
    Media(crate::media_exec::MediaIngress),
}

impl codec::ResponseIngress for RelayIngress {
    fn accepted_native_stream(&self) -> Option<codec::AcceptedNativeStream> {
        matches!(self, Self::NativeStream(_)).then_some(codec::AcceptedNativeStream(()))
    }
    fn explicit_protocol_error(&self) -> Option<codec::ExplicitProtocolError> {
        match self {
            Self::NativeStream(ingress) => ingress.explicit_protocol_error(),
            _ => None,
        }
    }
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        match self {
            Self::Chat(ingress) => ingress.flush_deadline(),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.flush_deadline(),
            Self::Anthropic(ingress) => ingress.flush_deadline(),
            Self::Media(ingress) => ingress.flush_deadline(),
        }
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.flush(owner),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.flush(owner),
            Self::Anthropic(ingress) => ingress.flush(owner),
            Self::Media(ingress) => ingress.flush(owner),
        }
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.advance(owner, bytes),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.advance(owner, bytes),
            Self::Anthropic(ingress) => ingress.advance(owner, bytes),
            Self::Media(ingress) => ingress.advance(owner, bytes),
        }
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.finish(owner),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.finish(owner),
            Self::Anthropic(ingress) => ingress.finish(owner),
            Self::Media(ingress) => ingress.finish(owner),
        }
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        match self {
            Self::Chat(ingress) => ingress.fail(owner, status, scope),
            Self::Responses(ingress) | Self::NativeStream(ingress) => ingress.fail(owner, status, scope),
            Self::Anthropic(ingress) => ingress.fail(owner, status, scope),
            Self::Media(ingress) => ingress.fail(owner, status, scope),
        }
    }
}

impl Execute for OpenAICompatExecutor {
    type Capability = ModelCapability;
    type Ingress = RelayIngress;

    fn capability(&self, attempt: &Attempt<'_>) -> ModelCapability {
        ModelCapability::new(attempt)
    }

    async fn execute(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<RelayIngress>, ExecError> {
        if let Operation::Media(media) = request.validated().view().operation {
            return crate::openai_compat_media::images(attempt, request, streams, self.route(attempt)?, media).await;
        }
        let route = self.route(attempt)?;
        if source(request.validated().view().document).map_err(encoding)? == Format::OpenAIResponse.as_str() {
            return self.responses(attempt, request, streams, route).await;
        }
        relay_chat(attempt, request, streams, route).await
    }

    async fn count_tokens(
        &self,
        _attempt: &Attempt<'_>,
        _request: &mut Request<'_>,
        _streams: Streams<'_>,
    ) -> Result<Counted<RelayIngress>, ExecError> {
        Err(crate::pipeline::local_count_refused())
    }

    async fn compact(
        &self,
        attempt: &Attempt<'_>,
        request: &mut Request<'_>,
        streams: Streams<'_>,
    ) -> Result<Upstream<RelayIngress>, ExecError> {
        let route = self.route(attempt)?;
        let egress = ResponsesEgress {
            destination: DESTINATION,
            upstream_stream: false,
        };
        let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
        let relay = Relay::new(attempt, request)?;
        let body = relay.responses(upload, route.compat.as_ref(), Operation::Compact)?;
        let ingress = ResponsesIngress::new(
            streams.response,
            attempt.identity,
            Operation::Compact,
            BodyMode::Buffered,
            compat::MAX_LINE as u64,
        )
        .map_err(encoding)?;
        let upstream = send(
            &route,
            attempt,
            request,
            (COMPACT_PATH, "application/json"),
            &relay.base_model,
            body,
            false,
        )
        .await?;
        Ok(Upstream {
            status: upstream.status,
            headers: upstream.headers,
            body: upstream.body,
            ingress: RelayIngress::Responses(Box::new(ingress)),
        })
    }
}

impl OpenAICompatExecutor {
    async fn responses(
        &self,
        attempt: &Attempt<'_>,
        request: &Request<'_>,
        streams: Streams<'_>,
        route: Route,
    ) -> Result<Upstream<RelayIngress>, ExecError> {
        let relay = Relay::new(attempt, request)?;
        let validated = request.validated();
        let stream = streaming(validated.view().document).map_err(encoding)?;
        let mut headers = request_headers(&route, attempt, request, "application/json");
        let endpoint = compat::endpoint(&route.base_url, RESPONSES_PATH);
        let identity = native_responses::identity(attempt, &endpoint, &headers);
        let known = |key: &[u8; 32]| self.chat_routes.lock().unwrap().contains(key);
        // A learned route normally avoids encoding Responses at all. With payload rules,
        // the model can differ per request; key that case on the model actually sent.
        let default_key = (!crate::payload::Rules::of(attempt.cfg).has_rules())
            .then(|| discovery_key(identity.clone(), &relay.base_model));
        if default_key.as_ref().is_some_and(known) {
            return responses_to_chat(attempt, request, streams, route).await;
        }
        let egress = ResponsesEgress {
            destination: validated.destination(),
            upstream_stream: stream,
        };
        let start = native_responses::input_start(request);
        let (encoded, mark) = if let Some(start) = start {
            egress.encode_native(&validated, streams.request, start)
        } else {
            egress.encode(&validated, streams.request).map(|lease| (lease, None))
        }
        .map_err(encoding)?;
        let upload = copy(&encoded)?;
        let input_hash = mark.map(|_| Sha256::digest(gj::get(&upload, "input").raw()));
        let mut body = relay.responses(upload, route.compat.as_ref(), Operation::Generate)?;
        let model = gj::get(&body, "model").str().into_owned();
        let key = default_key.unwrap_or_else(|| discovery_key(identity, &model));
        if default_key.is_none() && known(&key) {
            return responses_to_chat(attempt, request, streams, route).await;
        }
        let wire = Wire::prepare(
            request,
            attempt,
            Target {
                endpoint: &endpoint,
                headers: &headers,
                provider: route
                    .compat
                    .as_ref()
                    .map_or(attempt.credential.provider.as_str(), |c| c.name.as_str()),
                model: &model,
                entry_enabled: route.compat.as_ref().is_none_or(|c| c.native_continuation),
                explicit_off: false,
            },
            &mut body,
            None,
            |input| {
                if input_hash? != Sha256::digest(input) {
                    return None;
                }
                native_responses::native_delta(input, mark?)
            },
        )
        .map_err(encoding)?;
        // The gateway's generated Accept differs by framing, not by checkpoint identity.
        stream_headers(&mut headers, stream);
        let upstream = post(&route, attempt, request, RESPONSES_PATH, &model, body, headers).await?;
        if (200..300).contains(&upstream.status) {
            let mode = if stream {
                BodyMode::Streaming
            } else {
                BodyMode::Buffered
            };
            let mut ingress = ResponsesIngress::new(
                streams.response,
                attempt.identity,
                Operation::Generate,
                mode,
                compat::MAX_LINE as u64,
            )
            .map_err(encoding)?;
            wire.observe(request.native, &mut ingress, stream);
            return Ok(Upstream {
                status: upstream.status,
                headers: upstream.headers,
                body: upstream.body,
                ingress: if stream {
                    RelayIngress::NativeStream(Box::new(ingress))
                } else {
                    RelayIngress::Responses(Box::new(ingress))
                },
            });
        }
        if !matches!(upstream.status, 404 | 405 | 501) {
            let (status, headers, body) = wire::read_error_body(upstream).await;
            if wire.refused(request.native, status, &body) {
                return Err(ExecError::local(
                    400,
                    FailureScope::Request,
                    "upstream rejected native continuation",
                ));
            }
            return Err(compat::status_error(status, headers, body, true));
        }
        let limit = crate::proxy::MAX_ERROR_BODY;
        let body = crate::proxy::read_all(upstream.body, limit, false).await;
        let complete = body.as_ref().is_ok_and(|body| body.len() < limit);
        let error = compat::status_error(upstream.status, upstream.headers, body.unwrap_or_default(), true);
        if !complete || !endpoint_absent(&error, &model) {
            return Err(error);
        }
        {
            let mut routes = self.chat_routes.lock().unwrap();
            const CAPACITY: usize = 4096;
            if routes.len() == CAPACITY && !routes.contains(&key) {
                routes.clear();
            }
            routes.insert(key);
        }
        if !request.can_resend() {
            return Err(error);
        }
        responses_to_chat(attempt, request, streams, route).await
    }

    /// The relay's own route: the credential's base URL and key, and its compatibility config.
    fn route(&self, attempt: &Attempt<'_>) -> Result<Route, ExecError> {
        let credential = attempt.credential;
        let (base_url, key) = compat::credentials(credential);
        if base_url.is_empty() {
            return Err(compat::missing_base_url());
        }
        Ok(Route {
            client: self.client(credential, attempt.cfg),
            base_url,
            key,
            api_auth: true,
            compat: payload::resolve_compat(credential, attempt.cfg),
        })
    }
}

/// Where a relay request goes: the HTTP client, the base URL and bearer key, and the
/// compatibility config, which another executor's route (Vertex `endpoints/openapi`) has not.
pub(crate) struct Route {
    pub client: wreq::Client,
    pub base_url: String,
    pub key: String,
    pub api_auth: bool,
    pub compat: Option<payload::Compat>,
}

fn discovery_key(mut key: Sha256, model: &str) -> [u8; 32] {
    native_responses::hash_part(&mut key, model);
    key.finalize().into()
}

fn endpoint_absent(error: &ExecError, model: &str) -> bool {
    use crate::classify::{self, CompactClass};
    if classify::compact_class(error) != CompactClass::Unsupported
        || classify::explicit_model_not_found(&classify::error_text(error), model)
    {
        return false;
    }
    // A request-parameter error or evidence of generation is not a missing endpoint.
    [("error.param", "error.code"), ("param", "code")]
        .into_iter()
        .all(|(param, code)| {
            gj::get(&error.body, param).str().is_empty()
                && matches!(
                    gj::get(&error.body, code).str().as_ref(),
                    "" | "not_found"
                        | "endpoint_not_found"
                        | "route_not_found"
                        | "method_not_allowed"
                        | "not_implemented"
                )
        })
        && !["usage", "response", "output"]
            .into_iter()
            .any(|field| gj::get(&error.body, field).exists())
}

async fn responses_to_chat(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    streams: Streams<'_>,
    route: Route,
) -> Result<Upstream<RelayIngress>, ExecError> {
    ModelCapability::new(attempt)
        .validate_chat(request.validated().view())
        .map_err(encoding)?;
    relay_chat(attempt, request, streams, route).await
}

async fn relay_chat(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    streams: Streams<'_>,
    route: Route,
) -> Result<Upstream<RelayIngress>, ExecError> {
    let upstream = chat(attempt, request, streams, route).await?;
    Ok(Upstream {
        status: upstream.status,
        headers: upstream.headers,
        body: upstream.body,
        ingress: RelayIngress::Chat(Box::new(upstream.ingress)),
    })
}

/// A Chat generation on `route`, encoded with the Chat request egress for [`DESTINATION`].
pub(crate) async fn chat(
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    streams: Streams<'_>,
    route: Route,
) -> Result<Upstream<ChatIngress>, ExecError> {
    let document = request.validated().view().document;
    let stream = streaming(document).map_err(encoding)?;
    let egress = ChatEgress {
        destination: request.validated().destination(),
        upstream_stream: stream,
    };
    let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
    let relay = Relay::new(attempt, request)?;
    let body = relay.chat(upload, stream, route.compat.as_ref())?;
    let mode = if stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let ingress = ChatIngress::reading(
        streams.response,
        streams.published,
        attempt.identity,
        Operation::Generate,
        mode,
        compat::MAX_LINE as u64,
    )
    .map_err(encoding)?
    .with_glm(thinking::glm::is_model(&relay.base_model));
    let upstream = send(
        &route,
        attempt,
        request,
        (CHAT_PATH, "application/json"),
        &relay.base_model,
        body,
        stream,
    )
    .await?;
    Ok(Upstream {
        status: upstream.status,
        headers: upstream.headers,
        body: upstream.body,
        ingress,
    })
}

/// Posts `body` to `path` under the route's base URL with its key and the credential's custom
/// headers, recording the request-side facts of `model`'s call (contract G4); a non-2xx answer
/// is the attempt's failure with the upstream's status and body as received.
pub(crate) async fn send(
    route: &Route,
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    (path, content_type): (&str, &str),
    model: &str,
    body: Vec<u8>,
    stream: bool,
) -> Result<wire::Upstream, ExecError> {
    let mut headers = request_headers(route, attempt, request, content_type);
    stream_headers(&mut headers, stream);
    let mut upstream = post(route, attempt, request, path, model, body, headers).await?;
    if (200..300).contains(&upstream.status) {
        return Ok(upstream);
    }
    upstream.body = crate::pipeline::bounded_reply(upstream.body, request.reply_limit);
    let (status, headers, body) = wire::read_error_body(upstream).await;
    Err(compat::status_error(status, headers, body, true))
}

fn request_headers(route: &Route, attempt: &Attempt<'_>, request: &Request<'_>, content_type: &str) -> GoHeaders {
    let mut headers = crate::openai_compat_headers::base_headers(&route.key, content_type, route.api_auth);
    let session = crate::session::cpa_session_id(request.client.session);
    for (name, value) in crate::headers::custom_headers(
        &attempt.credential.attributes,
        request.client.headers,
        session.as_deref(),
    ) {
        headers.set(&name, value);
    }
    if route.api_auth {
        headers.set("User-Agent", compat::USER_AGENT);
    }
    headers
}

fn stream_headers(headers: &mut GoHeaders, stream: bool) {
    if stream {
        headers.set("Accept", "text/event-stream");
        headers.set("Cache-Control", "no-cache");
    }
}

async fn post(
    route: &Route,
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    path: &str,
    model: &str,
    body: Vec<u8>,
    headers: GoHeaders,
) -> Result<wire::Upstream, ExecError> {
    let url = compat::endpoint(&route.base_url, path);
    // Refused before anything is sent, so the key never reaches a host the url crate
    // reads differently from Go (`openai_compat::chat_with`).
    crate::xai_url::new_request(&url)?;
    if let Some(error) = crate::xai_url::transport_refusal(&url) {
        return Err(error);
    }
    let usage = request.client.usage;
    if usage.enabled() {
        let target = if matches!(path, COMPACT_PATH | RESPONSES_PATH) {
            Format::OpenAIResponse
        } else {
            Format::OpenAI
        };
        usage.request(target, &body);
    }
    usage.upstream_model(model);
    let body = Bytes::from(body);
    let provider = &attempt.credential.provider;
    record_send(
        usage,
        true,
        attempt.credential,
        provider,
        &url,
        (headers.pairs(), &body),
    );
    let upstream = wire::send(&route.client, &url, headers, body)
        .await
        .inspect_err(|error| record_failure(usage, error))?;
    Ok(wire::Upstream {
        body: record_answer(usage, true, upstream.status, &upstream.headers, upstream.body),
        ..upstream
    })
}

/// What `prepare` returns: the body, the payload-rule baseline and the client's model.
type Prepared = (Vec<u8>, Option<Vec<u8>>, String);

/// What the upload adjustments read besides the upload itself.
struct Relay<'r> {
    attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    /// The upstream model without its thinking suffix.
    base_model: String,
    /// The client's protocol, named as payload rules and cache keys name it.
    source: &'static str,
}

impl<'r> Relay<'r> {
    fn new(attempt: &'r Attempt<'r>, request: &'r Request<'r>) -> Result<Self, ExecError> {
        Ok(Self {
            attempt,
            request,
            base_model: parse_suffix(attempt.model).model_name.trim().to_owned(),
            source: source(request.validated().view().document).map_err(encoding)?,
        })
    }

    /// A `/chat/completions` body.
    fn chat(&self, upload: Vec<u8>, stream: bool, compat: Option<&payload::Compat>) -> Result<Vec<u8>, ExecError> {
        let (mut body, original, requested) = self.prepare(upload, Format::OpenAI)?;
        if payload::excludes_images(compat, &self.base_model, &requested) {
            body = payload::normalize_tool_results_text_only(body);
        }
        let mct = payload::uses_max_completion_tokens(compat, &self.base_model, &requested);
        body = payload::normalize_max_tokens(body, mct);
        self.prompt_cache_key(compat, &mut body);
        if stream {
            payload::set_bool_if_different(&mut body, "stream_options.include_usage", true);
        }
        Ok(self.rules(Format::OpenAI, original, &requested, body))
    }

    fn responses(
        &self,
        upload: Vec<u8>,
        compat: Option<&payload::Compat>,
        operation: Operation,
    ) -> Result<Vec<u8>, ExecError> {
        let target = Format::OpenAIResponse;
        let (mut body, original, requested) = self.prepare(upload, target)?;
        if payload::excludes_images(compat, &self.base_model, &requested) {
            body = payload::normalize_tool_results_text_only(body);
        }
        if operation == Operation::Compact {
            body = payload::sanitize_reasoning_encrypted_content(body);
            return Ok(self.rules(target, original, &requested, body));
        }
        self.prompt_cache_key(compat, &mut body);
        let mut body = self.rules(target, original, &requested, body);
        // The gateway owns background execution and local turn IDs. Until native binding
        // is supported, the full-history route forwards only an explicit store veto.
        gj::delete(&mut body, "background");
        gj::delete(&mut body, "previous_response_id");
        if gj::get(&body, "store").raw() != b"false" {
            gj::delete(&mut body, "store");
        }
        Ok(payload::sanitize_reasoning_encrypted_content(body))
    }

    /// Sets the upstream model and applies the suffix's thinking. Returns the body, the
    /// payload-rule baseline (`Rules::baseline` of the upload with the upstream model) and the
    /// client's model.
    fn prepare(&self, mut upload: Vec<u8>, target: Format) -> Result<Prepared, ExecError> {
        let requested = gj::get(&upload, "model").str().trim().to_owned();
        let requested = if requested.is_empty() {
            self.attempt.model.trim().to_owned()
        } else {
            requested
        };
        payload::set_str_if_different(&mut upload, "model", &self.base_model);
        let baseline = crate::payload::Rules::of(self.attempt.cfg).baseline("", &upload);
        let caps = self.attempt.resolved_model.map(|r| ModelCaps::from(&r.info));
        let body = thinking::apply_request_thinking(
            &RequestThinking {
                payload: None,
                original: None,
                model: self.attempt.model,
                // The upload is already in the target protocol.
                from: target.as_str(),
                to: target.as_str(),
                provider: &self.attempt.credential.provider,
                resolved: caps.as_ref().map(Some),
                has_request_transformer: false,
                updates_changed: false,
            },
            upload,
        )
        .map_err(|e| ExecError::local(400, FailureScope::Request, e.message))?;
        Ok((body, baseline, requested))
    }

    /// `applyPromptCacheKey`: the request's own key, else a Claude Code session's, else one
    /// derived from the provider session.
    fn prompt_cache_key(&self, compat: Option<&payload::Compat>, body: &mut Vec<u8>) {
        if !compat.is_some_and(|c| c.support_prompt_cache_key) {
            return;
        }
        let explicit = gj::get(body, "prompt_cache_key").str().trim().to_owned();
        let model = gj::get(body, "model").str().trim().to_owned();
        let client = &self.request.client;
        let key = if explicit.is_empty() {
            (self.source == Format::Claude.as_str())
                .then(|| payload::claude_code_prompt_cache(&model, body, client.headers))
                .flatten()
                .or_else(|| {
                    let sessions = (client.execution_session, client.derived_session);
                    session_cache_key(&self.attempt.credential.provider, &model, self.source, sessions)
                })
        } else {
            Some(explicit)
        };
        if let Some(key) = key {
            payload::set_str_if_different(body, "prompt_cache_key", &key);
        }
    }

    /// The configured payload rules, the last change to the body.
    fn rules(&self, target: Format, original: Option<Vec<u8>>, requested: &str, body: Vec<u8>) -> Vec<u8> {
        let rules = crate::payload::Rules::of(self.attempt.cfg);
        crate::payload::apply(
            &rules,
            &crate::payload::Request {
                target_executor: "",
                model: &self.base_model,
                requested_model: requested,
                protocol: target.as_str(),
                from_protocol: self.source,
                root: "",
                original: original.as_deref().unwrap_or_default(),
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            body,
        )
    }
}

/// The prompt cache key of a provider session: a stable UUID over the provider, the model, the
/// client protocol and [`provider_session_uuid`]; `None` without a session.
pub(crate) fn session_cache_key(
    provider: &str,
    model: &str,
    source: &str,
    sessions: (Option<&str>, Option<&str>),
) -> Option<String> {
    let session = provider_session_uuid(provider, sessions)?;
    let identity = format!(
        "cli-proxy-api:openai-compat:prompt-cache\0{}\0{}\0{}\0{session}",
        provider.trim().go_lower(),
        model.go_lower(),
        source.trim().go_lower()
    );
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string())
}

/// `helps.ProviderSessionUUID`: the execution session, else the derived session identity,
/// as a provider-scoped stable UUID.
fn provider_session_uuid(provider: &str, (execution, derived): (Option<&str>, Option<&str>)) -> Option<String> {
    let nonempty = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let (kind, value) = match nonempty(execution) {
        Some(execution) => ("execution-session", execution),
        None => ("derived-session", nonempty(derived)?),
    };
    let provider = provider.trim().go_lower();
    if provider.is_empty() {
        return None;
    }
    let identity = format!("cli-proxy-api\0{provider}\0{kind}\0{value}");
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string())
}

/// The client's protocol, as `Format` names it.
fn source(doc: &Document) -> codec::Result<&'static str> {
    let x = doc.required(doc.root(), "x_ck")?;
    let protocol = doc.required(x, "original_protocol")?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name)? {
            return Ok(format.as_str());
        }
    }
    Err(codec::Error::Schema)
}

/// Whether the upstream streams: as the client's `stream` member says. A Gemini client
/// states it only in its route, which the request handle does not carry, so it streams.
fn streaming(doc: &Document) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(source(doc)? == Format::Gemini.as_str()),
    }
}

/// The encoded upload as one body; the HTTP client takes ownership of it.
fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A failure before anything was sent (contract §9): storage rows by the inner error;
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
