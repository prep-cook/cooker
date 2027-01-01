//! The OpenAI-compatible executor over the internal stream:
//! Responses generation tries `/responses`, with Chat used only for a missing endpoint.
//! Other generation goes to `/chat/completions`; native compact uses `/responses/compact`.
//!
//! The executor adjusts its own encoded upload for the relay, never the client body, in Go's
//! order: the upstream model, the model suffix's thinking, the configured compatibility
//! rewrites, the prompt cache key, `stream_options`, and the payload rules before final wire fixes.

use crate::codec::chat::request::{ChatCapability, Egress as ChatEgress};
use crate::codec::chat::response::Ingress as ChatIngress;
use crate::codec::document::Document;
use crate::codec::images::response::sent_tool;
use crate::codec::responses::request::{Egress as ResponsesEgress, ResponsesCapability};
use crate::codec::responses::response::Ingress as ResponsesIngress;
use crate::codec::{self, BodyMode, Capability, Media, Operation, RequestEgress, RequestView};
use crate::exec::{ExecError, FailureScope, copy, encoding, source, streaming};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::{self, ModelCaps, RequestThinking, parse_suffix};
use bytes::Bytes;
use ck_config::gostr::GoStr;
use ck_stream::Writer;

use crate::openai_compat::{self as compat, OpenAICompatExecutor};
use crate::openai_compat_headers::request_headers;
use crate::openai_compat_http as wire;
use crate::openai_compat_http::GoHeaders;
use crate::openai_compat_payload as payload;
use crate::responses_compaction::request as compaction;
use crate::types::{Attempt, Counted, Execute, NativeAttempt, Request, Streams, Upstream};
use crate::upstream::{record_answer, record_failure, record_send};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::native_responses::{self, Target, Wire};

mod capability;
pub use capability::{ModelCapability, RelayCapability, RelayIngress};
mod deepseek;
mod relay;
use relay::Relay;

/// The capability key of OpenAI-compatible relays.
pub const DESTINATION: &str = "openai-compat";

/// The Chat generation path under a relay's base URL.
pub(crate) const CHAT_PATH: &str = "/chat/completions";

const RESPONSES_PATH: &str = "/responses";

/// The native compact path under a relay's base URL.
const COMPACT_PATH: &str = "/responses/compact";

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
        let doc = request.validated().view().document;
        if compaction::summary_operation(doc).map_err(encoding)?.is_none()
            && source(doc).map_err(encoding)? == Format::OpenAIResponse
        {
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
        let relay = Relay::new(attempt, request, &route.base_url)?;
        let body = relay.responses(upload, route.compat.as_deref(), Operation::Compact)?;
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
        let relay = Relay::new(attempt, request, &route.base_url)?;
        let validated = request.validated();
        let stream = streaming(validated.view().document).map_err(encoding)?;
        let mut headers = request_headers(&route, attempt.credential, &request.client, "application/json");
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
        // The lease lives until this function ends, so its scratch frames stay counted.
        let (encoded, mark) = encode_responses(request, streams.request, stream)?;
        let upload = copy(&encoded)?;
        let input_hash = mark.map(|_| Sha256::digest(gj::get(&upload, "input").raw()));
        let mut body = relay.responses(upload, route.compat.as_deref(), Operation::Generate)?;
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
                entry_enabled: route.compat.as_deref().is_none_or(|c| c.native_continuation),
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
        let image_tool = sent_tool(&body);
        let upstream = post(&route, attempt, request, RESPONSES_PATH, &model, body, headers).await?;
        if (200..300).contains(&upstream.status) {
            return native_answer(upstream, streams.response, attempt, request, wire, stream, image_tool);
        }
        if !matches!(upstream.status, 404 | 405 | 501) {
            return Err(refusal(upstream, &wire, request.native).await);
        }
        let error = absent_endpoint(upstream, &model).await?;
        self.learn_chat_route(key);
        if !request.can_resend() {
            return Err(error);
        }
        responses_to_chat(attempt, request, streams, route).await
    }

    /// Sends this route and model straight to Chat from now on.
    fn learn_chat_route(&self, key: [u8; 32]) {
        let mut routes = self.chat_routes.lock().unwrap();
        const CAPACITY: usize = 4096;
        if routes.len() == CAPACITY && !routes.contains(&key) {
            routes.clear();
        }
        routes.insert(key);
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
    pub compat: Option<Arc<payload::Compat>>,
}

/// The Responses upload and, for a native continuation, where its new input starts.
fn encode_responses(
    request: &Request<'_>,
    writer: &mut Writer,
    stream: bool,
) -> Result<(ck_stream::ScratchLease, Option<usize>), ExecError> {
    let validated = request.validated();
    let egress = ResponsesEgress {
        destination: validated.destination(),
        upstream_stream: stream,
    };
    let start = native_responses::input_start(request);
    if let Some(start) = start {
        egress.encode_native(&validated, writer, start)
    } else {
        egress.encode(&validated, writer).map(|lease| (lease, None))
    }
    .map_err(encoding)
}

/// A successful Responses answer, observed for native continuation.
fn native_answer(
    upstream: wire::Upstream,
    writer: &mut Writer,
    attempt: &Attempt<'_>,
    request: &Request<'_>,
    wire: Wire,
    stream: bool,
    image_tool: Option<String>,
) -> Result<Upstream<RelayIngress>, ExecError> {
    let mode = if stream {
        BodyMode::Streaming
    } else {
        BodyMode::Buffered
    };
    let mut ingress = ResponsesIngress::generation(writer, attempt.identity, mode, compat::MAX_LINE as u64, image_tool)
        .map_err(encoding)?;
    wire.observe(request.native, &mut ingress, stream);
    Ok(Upstream {
        status: upstream.status,
        headers: upstream.headers,
        body: upstream.body,
        ingress: if stream {
            RelayIngress::NativeStream(Box::new(ingress))
        } else {
            RelayIngress::Responses(Box::new(ingress))
        },
    })
}

/// The error of an upstream that has the endpoint and refused the request.
async fn refusal(upstream: wire::Upstream, wire: &Wire, native: Option<&NativeAttempt>) -> ExecError {
    let (status, headers, body) = wire::read_error_body(upstream).await;
    if wire.refused(native, status, &body) {
        return ExecError::local(400, FailureScope::Request, "upstream rejected native continuation");
    }
    compat::status_error(status, headers, body)
}

/// The error of a 404, 405 or 501 when it shows a missing endpoint; any other fails here.
async fn absent_endpoint(upstream: wire::Upstream, model: &str) -> Result<ExecError, ExecError> {
    let limit = crate::proxy::MAX_ERROR_BODY;
    let body = crate::proxy::read_all(upstream.body, limit, false).await;
    let complete = body.as_ref().is_ok_and(|body| body.len() < limit);
    let error = compat::status_error(upstream.status, upstream.headers, body.unwrap_or_default());
    if !complete || !endpoint_absent(&error, model) {
        return Err(error);
    }
    Ok(error)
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
    let view = request.validated().view();
    ModelCapability::new(attempt)
        .validate_chat(view)
        .map_err(|error| chat_refusal(view.document, error))?;
    relay_chat(attempt, request, streams, route).await
}

/// The error of a Responses request the Chat route cannot carry; the client is told which
/// hosted tool it forced.
fn chat_refusal(document: &Document, error: codec::Error) -> ExecError {
    if !matches!(error, codec::Error::Unsupported | codec::Error::Schema) {
        return encoding(error);
    }
    let reason = match crate::codec::chat::request::tools::forced_hosted(document) {
        Ok(Some(tool)) => format!("tool_choice: the provider has no `{tool}` tool"),
        _ => format!("the provider cannot take this request over Chat Completions: {error}"),
    };
    ExecError::local(400, FailureScope::Request, reason)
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
    let summary = compaction::summary_operation(document).map_err(encoding)?;
    let client_stream = streaming(document).map_err(encoding)?;
    let stream = client_stream && summary.is_none();
    let egress = ChatEgress {
        destination: request.validated().destination(),
        upstream_stream: stream,
    };
    let upload = copy(&egress.encode(&request.validated(), streams.request).map_err(encoding)?)?;
    let relay = Relay::new(attempt, request, &route.base_url)?;
    let body = relay.chat(upload, stream, route.compat.as_deref())?;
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
    .with_glm(thinking::glm::is_model(&relay.base_model))
    .with_tools(codec::client_tools::ClientTools::of(document).map_err(encoding)?);
    let ingress = if let Some(operation) = summary {
        compaction::check_summary_upload(&body, BodyMode::Buffered)?;
        ingress.with_summary(codec::summary::Summary::new(
            &relay.base_model,
            client_stream,
            operation,
        ))
    } else {
        ingress
    };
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
/// headers, recording the request-side facts of `model`'s call; a non-2xx answer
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
    let mut headers = request_headers(route, attempt.credential, &request.client, content_type);
    stream_headers(&mut headers, stream);
    let mut upstream = post(route, attempt, request, path, model, body, headers).await?;
    if (200..300).contains(&upstream.status) {
        return Ok(upstream);
    }
    upstream.body = crate::pipeline::bounded_reply(upstream.body, request.reply_limit);
    let (status, headers, body) = wire::read_error_body(upstream).await;
    Err(compat::status_error(status, headers, body))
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
    // reads differently from Go.
    crate::endpoint_url::new_request(&url)?;
    if let Some(error) = crate::endpoint_url::transport_refusal(&url) {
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
