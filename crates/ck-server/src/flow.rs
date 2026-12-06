//! Shared HTTP inference flow: admission, routing, attempts, settlement and delivery.
//!
//! The handler extracts the control key and runs early admission before it reads one body
//! byte; a refusal answers at once. After admission it reads and decodes the body and closes
//! the client fence. Then it resolves the request's session and
//! conversation prefix, matches the route in the registry, builds the candidates and runs the
//! attempts: each pick goes through data control's `Selector`, each attempt is re-fenced for
//! its own target and handed to its own service-owned finalizer, spawned on the server's
//! [`TaskTracker`]. The handler waits only for the attempt's start and its first deliverable
//! byte. A failure before that byte moves to the next candidate (old `dispatch.rs` `run_loop`
//! and `attempt`, with the old retry rounds); none after it does.
//!
//! Each finalizer owns its attempt from the upstream request on: it runs `pipeline::start`,
//! awaits the producer, reads the last canonical usage snapshot with its own reader, settles
//! once through data control with the attempt's own completion, writes the attempt's log
//! line and only then releases its guards (its hold of the request ID and its share of the
//! streams). It does not depend on the HTTP response body: a client that disconnects drops
//! only its reader and its share of the streams, and every finalizer still settles exactly
//! once. The order follows 546ca49d crates/ck-server/src/inference/dispatch/attempt.rs
//! `settle_spawn` (producer end, usage read, one settlement, then release) and
//! inference/streams.rs `Settled` (streams are discarded with `Terminal::Gone` only after
//! settlement); the code is new because the old one is bound to the old `Runtime`.
//!
//! The client's completion waits for the in-memory debit of the attempt that committed
//! (design §6, §8): its finalizer opens that attempt's settlement gate once data control
//! settled it, and delivery passes that gate before it encodes the response's `done` record
//! (the `[DONE]` frame, or the whole buffered body), as the old `Replay` passed the index
//! publication's gate. Ordinary content never waits, the gate never waits for the quota file,
//! and the usage reader never waits for the client, so there is no cycle. An attempt that
//! failed before commitment reports its outcome only after its settlement (old
//! `settle_spawn`), and its result goes back to selection before the next pick.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{FromRequest, Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ck_config::Config;
use ck_config::gostr::GoStr;
use ck_data_control::select::{AcquireError, Candidate, Outcome as Selected, Picked, RouteMatch, Routed, SessionKeys};
use ck_data_control::{
    BoundTarget, DataControl, DataKind, DataRef, KeyRecord, Outcome, Purpose, Refused, RequestContext,
};
use ck_provider::candidate::{self, ProviderCandidate, Rules};
use ck_provider::codec::document::{Document, Value as Node};
use ck_provider::codec::event::{Direction, Identity, Kind, LocalId};
use ck_provider::codec::{self, Operation, OwnedRequest};
#[cfg(test)]
use ck_provider::codec::{BodyMode, ClientCapability, RequestIngress};
use ck_provider::exec::{Caller, UsageSink};
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::format::Format;
use ck_provider::registry::dynamic::{self as registry, Registry};
use ck_provider::types::{Attempt, Client, GeminiWire, NativeAttempt, NativeObservation, Request, ResponseReaders};
use ck_provider::{classify, session, usage_snapshot};
use ck_quota::Usage;
use ck_quota::upstream::{Windows, canonical_model};
use ck_stream::{Read, Reader, Store, Terminal, Writer};
use tokio::sync::{oneshot, watch};

use crate::http::body_limit::Limit;
use crate::http::gojson;
use crate::http::respond;
use crate::inference::dispatch::{Failure, canonical_model_raw, check_route_only, jitter};
use crate::inference::errors;
use crate::log;
use crate::runtime::config_publication::RoutingSnapshot;
use crate::runtime::state::Runtime;

use self::attempt_log::{entry_name, pick_name};

mod attempt_log;
mod client;
mod count_rejection;
use crate::observability::capture::projection::{AttemptFailure, Rejection};
use count_rejection::{CountRejection, Paired};
mod lease;
pub(crate) mod resume;
mod router;
pub(crate) mod websocket;

use crate::inference::responses_state::{self, Publication, StoredTurn, Turn};
use ck_data_control::continuation::HistoryScope;
use ck_provider::codec::provenance;
use client::Egress;
pub(crate) use client::Protocol;
pub(crate) use lease::Lease;
use lease::LeaseResult;
use tokio_util::sync::CancellationToken;

/// `POST /v1/chat/completions`.
pub(crate) async fn chat_completions(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    mut req: axum::extract::Request,
) -> Response {
    use crate::observability::{api::CHAT_OBSERVATION, capture::dispatcher::Snapshot};
    let observation = req
        .extensions_mut()
        .remove::<Snapshot>()
        .and_then(|snapshot| rt.observation.get()?.admit(snapshot));
    let mut response = CHAT_OBSERVATION
        .scope(
            observation.clone(),
            handle(Protocol::Chat, None, rt, caller, headers, limit, req),
        )
        .await;
    if let Some(obs) = observation {
        response.extensions_mut().insert(obs);
    }
    response
}

/// Baseline speech aliases share admission and delivery; keep their actual route in telemetry.
pub(crate) async fn speech(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let protocol = Protocol::Speech {
        tts: req.uri().path() == "/v1/tts",
    };
    handle(protocol, None, rt, caller, headers, limit, req).await
}

/// `POST /v1/images/generations` uses shared admission and media delivery.
pub(crate) async fn images(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let protocol = Protocol::Image {
        mode: if req.uri().path() == "/v1/images/edits" {
            ck_translate::images::Mode::Edit
        } else {
            ck_translate::images::Mode::Generate
        },
        stream: false,
        delivery: ck_translate::images::Delivery::Base64,
    };
    handle(protocol, None, rt, caller, headers, limit, req).await
}

use crate::inference::videos::{self, Route as VideoRoute};

/// Source: crates/ck-server/src/inference/videos.rs::{create,native_post}@546ca49d.
pub(crate) async fn video_create(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let route = match req.uri().path() {
        "/openai/v1/videos" => VideoRoute::OpenAiCreate,
        "/v1/videos/generations" => VideoRoute::NativeGeneration,
        "/v1/videos/edits" => VideoRoute::NativeEdit,
        "/v1/videos/extensions" => VideoRoute::NativeExtend,
        _ => VideoRoute::NativeCreate,
    };
    handle(Protocol::Video(route), None, rt, caller, headers, limit, req).await
}

/// Source: crates/ck-server/src/inference/videos.rs::{retrieve,native_retrieve,content}@546ca49d.
pub(crate) async fn video_poll(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    matched: axum::extract::MatchedPath,
    Path(id): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let route = match matched.as_str() {
        "/openai/v1/videos/{video_id}/content" => VideoRoute::Content,
        "/openai/v1/videos/{video_id}" => VideoRoute::OpenAiPoll,
        _ => VideoRoute::NativePoll,
    };
    handle(Protocol::Video(route), Some(id), rt, caller, headers, limit, req).await
}

/// Source: crates/ck-server/src/inference/xai_deferred.rs::retrieve@546ca49d.
pub(crate) async fn deferred_chat_poll(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle(Protocol::DeferredPoll, Some(id), rt, caller, headers, limit, req).await
}

/// Source: crates/ck-server/src/inference/openai.rs::compact@546ca49d.
pub(crate) async fn responses_compact(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    let codex = req.uri().path() == "/backend-api/codex/responses/compact";
    handle(
        Protocol::ResponsesCompact { codex },
        None,
        rt,
        caller,
        headers,
        limit,
        req,
    )
    .await
}

/// Source: crates/ck-server/src/inference/openai.rs::input_tokens@546ca49d.
pub(crate) async fn responses_input_tokens(
    State(rt): State<Arc<Runtime>>,
    Extension(caller): Extension<Caller>,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle(Protocol::ResponsesCount, None, rt, caller, headers, limit, req).await
}

pub(crate) async fn handle(
    protocol: Protocol,
    path_value: Option<String>,
    rt: Arc<Runtime>,
    caller: Caller,
    headers: HeaderMap,
    limit: Limit,
    req: axum::extract::Request,
) -> Response {
    handle_input(protocol, path_value, rt, caller, headers, Input::Http { limit, req }).await
}

enum Input {
    Http { limit: Limit, req: axum::extract::Request },
    Socket { body: Bytes, turn: SocketTurn },
}

struct SocketTurn {
    pin: Arc<ck_data_control::continuation::SocketKey>,
    execution: Arc<websocket::ExecutionSession>,
    cancel: CancellationToken,
    path: &'static str,
}

async fn handle_input(
    protocol: Protocol,
    path_value: Option<String>,
    rt: Arc<Runtime>,
    caller: Caller,
    headers: HeaderMap,
    mut input: Input,
) -> Response {
    let began = Instant::now();
    let control = &rt.control;
    let snapshot = match &mut input {
        Input::Http { req, .. } => req
            .extensions_mut()
            .remove::<RoutingSnapshot>()
            .expect("inference routes capture a snapshot in client-key middleware"),
        Input::Socket { .. } => rt.routing_snapshot(),
    };
    // Step 1: the control key `require_client_key` matched, in the old candidate order
    // (`crate::net::access`). Its value selects the record; with open access every caller is
    // `Open`. The matched value scopes a legacy key's session identity (old
    // `caller.principal`).
    let Some(record) = snapshot.view.resolve(caller.principal.as_bytes()) else {
        return match &input {
            Input::Http { req, .. } => crate::http::errors::local(req, 401, "Invalid API key"),
            Input::Socket { .. } => respond::error_detail(401, "Invalid API key", "authentication_error"),
        };
    };
    if matches!(protocol, Protocol::Image { .. } | Protocol::ImagePoll)
        && crate::inference::images::disabled(snapshot.view.config())
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let reference = match record {
        KeyRecord::Control(reference) => Some(reference.to_owned()),
        KeyRecord::Open | KeyRecord::Legacy => None,
    };
    let scope = responses_state::scope(record, &caller);
    let access = caller.clone();
    let video_job = match protocol.video_job(path_value.as_deref(), &input) {
        Ok(job) => job,
        Err(response) => return *response,
    };
    // A lookup never authorizes sending to a replacement credential.
    let image_job = path_value.as_deref().filter(|_| protocol == Protocol::ImagePoll);
    let poll = if let Some(id) = video_job {
        rt.executors.video_binding(&access, id).map(|binding| (binding, id))
    } else if let Some(id) = image_job {
        rt.executors.image_binding(&access, id).map(|binding| (binding, id))
    } else if protocol == Protocol::DeferredPoll {
        let id = path_value.as_deref().unwrap_or_default().trim();
        let Some(binding) = rt.executors.chat_binding(&access, id) else {
            return respond::error_detail(
                404,
                "Deferred completion not found or expired.",
                "invalid_request_error",
            );
        };
        Some((binding, id))
    } else {
        None
    };
    // The session and conversation-prefix scope (slice-2-plan §8 D5): a control key's `ref`,
    // a legacy key's value, nobody for open access.
    let caller = match record {
        KeyRecord::Control(reference) => reference.to_owned(),
        KeyRecord::Legacy => caller.principal,
        KeyRecord::Open => String::new(),
    };
    // Steps 2-3: the request ID and early admission, before any body byte is read.
    let request = match control.admit(record) {
        Ok(request) => request,
        Err(Refused::Busy(_)) => {
            log::refused(None, reference.as_deref(), 503, "server_busy");
            return errors::busy();
        }
        Err(Refused::Quota { request, reason }) => {
            let response = errors::quota(reason);
            log::refused(
                Some(request.id()),
                reference.as_deref(),
                response.status().as_u16(),
                refusal_name(reason),
            );
            return response;
        }
    };
    let local = |status: u16, response: Response| {
        log::local(request.id(), reference.as_deref(), status, began);
        response
    };
    // Pin the registry (including provider catalog generations) before a slow upload.
    // Quota and ID refusals above need neither a registry nor a body.
    let registry = rt.registry_for(snapshot.view.config(), snapshot.epoch, &snapshot.credentials);
    if let Some(id) = video_job.or(image_job).filter(|_| poll.is_none()) {
        let failure = protocol.unbound_job(&rt, &registry, &snapshot, id);
        return local(failure.status(), protocol.failure(&failure));
    }

    let form_type = if matches!(
        protocol,
        Protocol::Image {
            mode: ck_translate::images::Mode::Edit,
            ..
        }
    ) {
        match crate::inference::images::edit_content_type(&headers) {
            Ok(form) => form,
            Err(response) => return local(response.status().as_u16(), *response),
        }
    } else {
        None
    };
    // Step 4: the body, bounded by `server.max-request-body-bytes` (`http::body_limit`) and
    // the route's `DefaultBodyLimit`, read and decoded as the old handler did.
    let count_snapshot = match &input {
        Input::Http { req, .. }
            if protocol == Protocol::AnthropicCount
                && reference.is_some()
                && req.method() == Method::POST
                && req.uri().path() == "/v1/messages/count_tokens" =>
        {
            req.extensions().get().copied()
        }
        _ => None,
    };
    let (native_route, native_snapshot) = match &input {
        Input::Http { req, .. }
            if matches!(protocol, Protocol::Responses { codex: false })
                && reference.is_some()
                && req.method() == Method::POST
                && req.uri().path() == "/v1/responses" =>
        {
            (true, req.extensions().get().copied())
        }
        _ => (false, None),
    };
    let (method, alt, gemini_generate_without_alt, body, socket) = match input {
        Input::Http { limit, req } => {
            let method = req.method().clone();
            let alt = protocol.alt(req.uri());
            let gemini_generate_without_alt = protocol.gemini_generate_without_alt(req.uri());
            let body = if video_job.or(image_job).is_some() {
                Bytes::new()
            } else if protocol == Protocol::Video(VideoRoute::OpenAiCreate) {
                match videos::read_openai_create(req, &headers, limit).await {
                    Ok(body) => body,
                    Err((status, reason)) => return local(status, protocol.invalid_body(status, &reason)),
                }
            } else if let Some((_, id)) = &poll {
                // A poll has no client entity. Encode the bound job ID for the request codec.
                Bytes::from(serde_json::json!({"request_id": id}).to_string())
            } else if let Some(content_type) = &form_type {
                use crate::management::api::multipart::{self, Failed};
                let Ok(read) = crate::http::body_limit::Read::from_request(req, &()).await;
                match multipart::body(read, content_type) {
                    Ok(body) => body,
                    Err(Failed::Read(rejection)) => {
                        let response = protocol.read_failed(&rejection);
                        return local(response.status().as_u16(), response);
                    }
                    Err(Failed::Form(status, error)) => return local(status, protocol.invalid_body(status, &error)),
                }
            } else {
                let raw = match Bytes::from_request(req, &()).await {
                    Ok(raw) => raw,
                    Err(rejection) => {
                        let response = protocol.read_failed(&rejection);
                        return local(response.status().as_u16(), response);
                    }
                };
                match crate::inference::openai::decode_body(&headers, raw, limit.0) {
                    Ok(body) => body,
                    Err((status, reason)) => return local(status, protocol.invalid_body(status, &reason)),
                }
            };
            if matches!(protocol, Protocol::Responses { .. }) {
                rt.wake_codex_catalog_for_responses(snapshot.view.config(), &headers);
            }
            (method, alt, gemini_generate_without_alt, body, None)
        }
        Input::Socket { body, turn } => {
            use ck_provider::wire_codex_client::{Settings, prepare_responses_request};
            let settings = Settings::from_config(snapshot.view.config());
            rt.wake_codex_catalog_for_responses(snapshot.view.config(), &headers);
            let body = Bytes::from(prepare_responses_request(&headers, &body, &settings));
            (Method::GET, None, false, body, Some(turn))
        }
    };
    let (url_model, job_pin) = match poll {
        Some((binding, _)) => {
            let model = if video_job.is_some() && binding.model.trim().is_empty() {
                videos::XAI_MODEL.to_owned()
            } else {
                binding.model
            };
            (Some(model), Some(binding.credential))
        }
        None => (path_value.clone(), None),
    };
    let protocol = if protocol == Protocol::Chat
        && ck_provider::json::get(&body, "deferred").kind == ck_provider::json::Kind::True
    {
        Protocol::DeferredCreate
    } else {
        protocol
    };
    let mut video_echo = (protocol == Protocol::Video(VideoRoute::OpenAiPoll)).then(videos::poll_echo);
    let (protocol, body, url_model) = match protocol {
        Protocol::Video(VideoRoute::OpenAiCreate) => match videos::openai_create(&body) {
            Ok(upload) => {
                video_echo = Some(upload.echo);
                (protocol, Bytes::from(upload.body), Some(upload.model.to_owned()))
            }
            Err(response) => return local(response.status().as_u16(), *response),
        },
        Protocol::Video(_) if video_job.is_none() => match videos::native_create(&body) {
            Ok((upload, model)) => (protocol, Bytes::from(upload), Some(model.to_owned())),
            Err(reason) => return local(400, respond::error_detail(400, &reason, "invalid_request_error")),
        },
        Protocol::Speech { .. } => match crate::inference::speech::request(&body) {
            Ok((model, normalized)) => (protocol, Bytes::from(normalized), Some(model.to_owned())),
            Err(message) => return local(400, respond::error_detail(400, &message, "invalid_request_error")),
        },
        Protocol::Image { mode, .. } if form_type.is_some() => {
            match crate::inference::images::form_request(form_type.as_deref().unwrap(), &body, &registry) {
                Ok((model, stream, delivery)) => (Protocol::Image { mode, stream, delivery }, body, Some(model)),
                Err(response) => return local(response.status().as_u16(), *response),
            }
        }
        Protocol::Image { mode, .. } => match crate::inference::images::json_request(mode, &body, &registry) {
            Ok((normalized, model, stream, delivery)) => (
                Protocol::Image { mode, stream, delivery },
                Bytes::from(normalized),
                Some(model),
            ),
            Err(response) => return local(response.status().as_u16(), *response),
        },
        _ => (protocol, body, url_model),
    };
    // The compact handler rewrites only orphan delegation. Unlike Generate, it does not
    // prepare multi-agent tools, and accepts only a nonstreaming upstream exchange.
    let body = if protocol.operation() == Operation::Compact {
        use ck_provider::wire_codex_client::{Settings, rewrite_orphan_delegation_input};
        let settings = Settings::from_config(snapshot.view.config());
        let mut body = Bytes::from(rewrite_orphan_delegation_input(
            &headers,
            &body,
            settings.orphan_delegation,
        ));
        match crate::inference::claude::peek(&body).get("stream") {
            Some(serde_json::Value::Bool(true)) => {
                return local(
                    400,
                    respond::error_detail(
                        400,
                        "Streaming not supported for compact responses",
                        "invalid_request_error",
                    ),
                );
            }
            Some(_) => {
                if let Ok(updated) = ck_provider::json::try_delete(&body, "stream") {
                    body = Bytes::from(updated);
                }
            }
            None => {}
        }
        body
    } else {
        body
    };
    if protocol == Protocol::ResponsesCount
        && ck_provider::json::get(&body, "stream").kind == ck_provider::json::Kind::True
    {
        return local(
            400,
            protocol.invalid_body(400, "the destination does not support the request"),
        );
    }
    let (stream, model, body) = protocol.request(body, url_model);
    let observation = crate::observability::api::CHAT_OBSERVATION
        .try_with(Clone::clone)
        .ok()
        .flatten();
    let call = Call {
        count_snapshot,
        native_snapshot,
        uncatalogued: Default::default(),
        observation,
        gateway_dispatch: ((protocol == Protocol::Chat || native_route && stream)
            && !access.principal.is_empty()
            && socket.is_none())
        .then(crate::observability::api::current_request_id)
        .flatten()
        .map(|correlation| GatewayDispatch {
            correlation,
            ordinal: Default::default(),
        }),
        scope,
        socket,
        job_pin,
        protocol,
        method,
        alt: if stream && protocol == Protocol::Anthropic {
            None
        } else {
            alt
        },
        gemini_generate_without_alt,
        reference,
        caller,
        stream,
        model,
        began,
        access,
        headers,
        body,
    };
    serve(
        &rt,
        request,
        Arc::new(call),
        snapshot,
        registry,
        (video_job.or(image_job), video_echo.as_deref()),
    )
    .await
}

fn refusal_name(reason: ck_quota::Refusal) -> &'static str {
    match reason {
        ck_quota::Refusal::Exhausted => "insufficient_quota",
        ck_quota::Refusal::StorageUnavailable => "quota_storage_unavailable",
        ck_quota::Refusal::NotInitialized => "quota_not_initialized",
    }
}

/// The old handler's `stream` and `model` peek: only `"stream": true` streams, and a model
/// that is not a string routes as the empty name.
fn local_id() -> LocalId {
    LocalId::new(&uuid::Uuid::new_v4().simple().to_string()).expect("32 ASCII digits")
}

/// What request ingress refused, in client wording (old `dispatch/exchange.rs` `refused`).
fn refused(error: codec::Error) -> Failure {
    let error = match error {
        codec::Error::Json
        | codec::Error::Utf8
        | codec::Error::DuplicateKey
        | codec::Error::Truncated
        | codec::Error::Schema
        | codec::Error::MaxTokensRequired
        | codec::Error::Unsupported => {
            ExecError::local(400, FailureScope::Request, format!("Invalid request: {error}"))
        }
        codec::Error::Limit | codec::Error::EventTooLarge => {
            ExecError::local(413, FailureScope::Request, format!("Invalid request: {error}"))
        }
        codec::Error::Storage(error) => stored(&error),
        _ => {
            tracing::error!(target: "ck_dispatch", %error, "request ingress defect");
            ExecError::local(500, FailureScope::Request, "stream.producer_lost")
        }
    };
    Failure::Exec(error)
}

/// A local answer after admission: its status and the response.
type Local = (u16, Response);

/// What the handler knows of a request once its body is read.
#[derive(Default)]
struct Uncatalogued {
    models: Vec<Arc<str>>,
    bytes: usize,
}
impl Uncatalogued {
    fn ordinal(&mut self, model: &Arc<str>) -> Option<u32> {
        if let Some(i) = self.models.iter().position(|s| s == model) {
            return Some(i as u32 + 1);
        }
        if self.models.len() >= 32 || model.len() > 65536 - self.bytes {
            return None;
        }
        self.models.push(model.clone());
        self.bytes += model.len();
        Some(self.models.len() as u32)
    }
}
type Exchange = Arc<crate::observability::capture::dispatcher::Exchange>;

struct GatewayDispatch {
    correlation: String,
    // Gateway invocations, not stream attempt numbers, capture rows or transport sends.
    ordinal: std::sync::atomic::AtomicU32,
}

impl GatewayDispatch {
    #[allow(deprecated, reason = "AtomicU32::try_update is newer than the workspace MSRV")]
    fn invoke(&self, credential: &ck_provider::credential::Credential) -> Option<u32> {
        use std::sync::atomic::Ordering::Relaxed;
        if !matches!(credential.source, ck_provider::credential::Source::Config { .. }) {
            // Do not label an invocation after leaving the static-credential sequence.
            self.ordinal.store(u32::MAX, Relaxed);
            return None;
        }
        self.ordinal
            .fetch_update(Relaxed, Relaxed, |number| number.checked_add(1))
            .ok()
            .map(|number| number + 1)
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
struct ChatRejection {
    correlation: String,
    ordinal: u32,
    rejection: Rejection,
}

#[cfg_attr(not(test), expect(dead_code, reason = "No production reader in this slice"))]
struct NativeTerminal {
    correlation: String,
    ordinal: u32,
    failure: AttemptFailure,
}

struct Call {
    count_snapshot: Option<crate::observability::capture::dispatcher::Snapshot>,
    native_snapshot: Option<crate::observability::capture::dispatcher::Snapshot>,
    uncatalogued: std::sync::OnceLock<Arc<std::sync::Mutex<Uncatalogued>>>,
    observation: Option<Arc<crate::observability::capture::dispatcher::Exchange>>,
    gateway_dispatch: Option<GatewayDispatch>,
    scope: HistoryScope,
    socket: Option<SocketTurn>,
    job_pin: Option<String>,
    protocol: Protocol,
    method: Method,
    alt: Option<String>,
    gemini_generate_without_alt: bool,
    reference: Option<String>,
    /// Who the session and conversation-prefix keys are scoped to (slice-2-plan §8 D5).
    caller: String,
    stream: bool,
    /// The public route name as the client sent it.
    model: String,
    began: Instant,
    /// The authenticated client, for the executors' request context (old `call.caller`).
    access: Caller,
    /// The client's request headers and decoded body, as the executors' request context
    /// reads them (old `Call::headers`, `Call::body`).
    headers: HeaderMap,
    body: Bytes,
}

impl Call {
    fn uncatalogued_model(
        &self,
        rt: &Runtime,
        obs: &crate::observability::capture::dispatcher::Exchange,
        selected: &Arc<str>,
    ) -> Option<u32> {
        if obs.ended.is_cancelled() {
            return None;
        }
        let table = self.uncatalogued.get_or_init(|| {
            let table = Arc::new(std::sync::Mutex::new(Uncatalogued::default()));
            let weak = Arc::downgrade(&table);
            let ended = obs.ended.clone();
            rt.tasks.spawn(async move {
                ended.cancelled().await;
                if let Some(table) = weak.upgrade() {
                    *table.lock().unwrap() = Uncatalogued::default();
                }
            });
            table
        });
        let mut held = table.try_lock().ok()?;
        if obs.ended.is_cancelled() {
            return None;
        }
        held.ordinal(selected)
    }

    // Compact keeps its background marker but answers in the foreground, as in 546ca49d.
    fn buffered_background(&self, turn: Turn) -> bool {
        self.protocol.operation() == Operation::Generate && turn.background && !self.stream
    }

    fn gemini_wire(&self, shown: Option<&str>, provider: &str) -> GeminiWire {
        if self.gemini_generate_without_alt && shown.is_some() && provider == ck_provider::gemini_exec::PROVIDER {
            GeminiWire::ForcedAliasNoAlt
        } else {
            GeminiWire::Canonical
        }
    }

    fn path(&self) -> &'static str {
        self.socket
            .as_ref()
            .map_or_else(|| self.protocol.path(), |socket| socket.path)
    }
}

/// The request stream, shared by the handler and every attempt: discarded with
/// `Terminal::Gone` when the last of them lets go, which is never before every attempt
/// settled (each finalizer holds a share until then).
struct Upload(Writer);

impl Drop for Upload {
    fn drop(&mut self) {
        self.0.finish(Terminal::Gone);
    }
}

/// The target an attempt binds (slice-2-plan §5 `BoundTarget`): ck-provider's candidate and
/// the configured capability of the target's model.
type Target = BoundTarget<Arc<ProviderCandidate>, Option<ck_provider::exec::ResolvedModel>, Arc<str>>;

/// Steps 5 on: the client fence, the session, the route and the candidates, then the
/// attempts (slice-2-plan §3 R1-R10).
async fn serve(
    rt: &Arc<Runtime>,
    request: RequestContext,
    call: Arc<Call>,
    snapshot: RoutingSnapshot,
    registry: Arc<Registry>,
    video: (Option<&str>, Option<&[u8]>),
) -> Response {
    let body = &call.body;
    let id = request.id();
    let protocol = call.protocol;
    let rendered = |failure: Failure| (failure.status(), protocol.failure(&failure));
    let local = |(status, response): Local| {
        log::local(id, call.reference.as_deref(), status, call.began);
        response
    };
    let store = &*rt.streams;
    let request_id = local_id();
    // Step 5: the client fence.
    let mut upload = match store.create() {
        Ok(upload) => upload,
        Err(error) => return local(rendered(Failure::Exec(stored(&error)))),
    };
    let identity = Identity {
        request_id,
        stream_id: local_id(),
        attempt: 0,
        direction: Direction::Request,
    };
    let limit = body.len().max(crate::MAX_REQUEST_BYTES) as u64;
    let mut owned = match protocol.ingress(&mut upload, store, identity, limit, &call, video) {
        Ok(owned) => owned,
        Err(error) => {
            upload.finish(Terminal::Gone);
            let failure = if matches!(protocol, Protocol::Speech { .. }) {
                // Speech normalization already produced a valid document.
                Failure::Exec(codec_stop(error))
            } else {
                refused(error)
            };
            return local(rendered(failure));
        }
    };
    if let Some(obs) = &call.observation {
        obs.request_shape(&owned.document, &call.headers, call.stream);
    }
    let config = snapshot.view.config();
    let turn = if protocol.format() == Format::OpenAIResponse {
        match responses_state::begin(
            rt,
            &call.scope,
            call.socket.as_ref().map(|socket| &*socket.pin),
            &mut upload,
            &mut owned,
            identity,
            config,
        ) {
            Ok(turn) => turn,
            Err(refusal) => {
                upload.finish(Terminal::Gone);
                let response = refusal.response();
                return local((response.status().as_u16(), response));
            }
        }
    } else {
        None
    };
    let prepared = Prepared {
        upload: Arc::new(Upload(upload)),
        owned,
        request_id,
        turn,
        cancel: call.socket.as_ref().map(|socket| socket.cancel.clone()),
    };
    if let Some(turn) = turn
        && call.buffered_background(turn)
    {
        let cancel = rt.response_shutdown.child_token();
        let queued = match responses_state::background(rt, call.scope.clone(), turn, &call.model, cancel.clone()) {
            Ok(queued) => queued,
            Err(refusal) => {
                let response = refusal.response();
                return local((response.status().as_u16(), response));
            }
        };
        let rt = rt.clone();
        rt.tasks.clone().spawn(async move {
            let prepared = Prepared {
                cancel: Some(cancel),
                ..prepared
            };
            let answer = run(&rt, request, call, snapshot, registry, prepared).await;
            drop(answer);
            rt.responses.release(turn.id);
        });
        return queued;
    }
    run(rt, request, call, snapshot, registry, prepared).await
}

struct Prepared {
    upload: Arc<Upload>,
    owned: OwnedRequest,
    request_id: LocalId,
    turn: Option<Turn>,
    cancel: Option<CancellationToken>,
}

async fn run(
    rt: &Arc<Runtime>,
    mut request: RequestContext,
    call: Arc<Call>,
    snapshot: RoutingSnapshot,
    registry: Arc<Registry>,
    prepared: Prepared,
) -> Response {
    let RoutingSnapshot {
        view,
        rules,
        epoch,
        credentials,
        benchmarks,
    } = snapshot;
    let config = view.config().clone();
    let Prepared {
        upload,
        owned,
        request_id,
        turn,
        cancel,
    } = prepared;
    let (headers, body) = (&call.headers, &call.body);
    let protocol = call.protocol;
    let id = request.id();
    let rendered = |failure: Failure| (failure.status(), protocol.failure(&failure));
    let local = |(status, response): Local| {
        log::local(id, call.reference.as_deref(), status, call.began);
        response
    };
    let include_usage = match if protocol == Protocol::Chat {
        include_usage(owned.view().document)
    } else {
        Ok(false)
    } {
        Ok(include_usage) => include_usage,
        Err(error) => return local(rendered(refused(error))),
    };
    request.input = Some(DataRef {
        kind: DataKind::Document,
        purpose: Purpose::Input,
        source: upload.0.id(),
        after: 0,
        generation: upload.0.id(),
    });
    let routing = config.routing();
    // Old `run`: the OAuth alias table of this request's configuration (dispatch.rs:931).
    let aliases = registry::global_aliases(&config);
    // R1: the session (old `scheduling::session::resolve`), unrelated to the request ID.
    let format = protocol.format();
    let resolved = session::resolve(format, headers, body, None, &call.caller);
    let keys = SessionKeys {
        subagent: session::is_subagent_session(
            resolved.id.as_deref().unwrap_or_default(),
            resolved.parent.as_deref().unwrap_or_default(),
        ),
        session: resolved.id.clone(),
        parent: resolved.parent.clone(),
        fork: resolved.fork,
    };
    // Old `route`: an image-only or speech-only model serves only its own routes.
    use crate::inference::dispatch::MediaKind;
    let media = match protocol {
        Protocol::Image { .. } | Protocol::ImagePoll => Some(MediaKind::Images),
        Protocol::Video(_) => Some(MediaKind::Videos),
        Protocol::Speech { .. } => Some(MediaKind::Speech),
        _ => None,
    };
    if let Err(failure) = check_route_only(gojson::trim(canonical_model_raw(&call.model)), media) {
        return local(rendered(failure));
    }
    let router_settings = router::eligible(&call).then(|| crate::inference::model_router::settings(&config));
    let model_router = router_settings
        .as_ref()
        .and_then(|settings| settings.router(&call.model));
    // R2: the route (old `route`): the registry's providers for the name without its
    // thinking suffix, else for the name as sent; or a `load-balancers` entry's targets.
    let (mut route, targets) = if protocol.is_deferred() || call.job_pin.is_some() {
        // Deferred Chat and a pinned media job select xAI, not a public alias.
        (
            RouteMatch {
                model: gojson::trim(&call.model).to_owned(),
                providers: vec![ck_provider::xai::PROVIDER.to_owned()],
                ..RouteMatch::default()
            },
            None,
        )
    } else {
        candidate::route_match(&registry, &credentials, &call.model, config.load_balancers())
    };
    if route.providers.is_empty() && route.load_balancer.is_none() && canonical_model(&call.model) != call.model {
        route.providers = registry.providers(&call.model);
    }
    let unknown = route.providers.is_empty() && route.load_balancer.is_none();
    if unknown && model_router.is_none() {
        return local(rendered(Failure::UnknownModel(call.model.clone())));
    }
    // Old `pickLCP`: with session affinity (always on a `load-balancers` route, §4.2), a
    // request without an explicit session binds by its conversation prefix.
    let lcp = ((routing.session_affinity || route.load_balancer.is_some()) && !resolved.explicit)
        .then(|| session::lcp::lcp_request(format.as_str(), body, &call.caller))
        .flatten();
    // R3: the candidates over this credential set; each pick refreshes them from the store.
    let candidates = build_candidates(
        &registry,
        &aliases,
        &credentials,
        &route,
        targets.as_deref(),
        &rules,
        call.job_pin.as_deref(),
    );
    let routed_header =
        !routing.providers.exclude.is_empty() || !routing.providers.order.is_empty() || route.load_balancer.is_some();
    let routed = Arc::new(Routed {
        routing: Arc::new(routing.clone()),
        route,
        session: keys,
        lcp,
    });
    let mut run = Run {
        rt,
        request: &request,
        admitted: &request,
        routing: routed.routing.clone(),
        private: false,
        router_tokens: None,
        upload: &upload,
        call: &call,
        config: config.clone(),
        rules: rules.clone(),
        registry: registry.clone(),
        targets,
        candidates,
        credentials: call.observation.as_ref().map(|_| credentials.clone()),
        epoch,
        derived_session: resolved.derived.clone(),
        aliases: &aliases,
        request_id,
        include_usage,
        owned: Some(owned),
        turn,
        cancel,
        number: 0,
        selected: None,
    };
    let routed_response = if let (Some(settings), Some((router, suffix))) = (&router_settings, model_router) {
        run.routed_attempts(&routed, router, settings, suffix, &credentials, benchmarks.as_deref())
            .await
    } else {
        None
    };
    let is_router = routed_response.is_some();
    let mut response = match routed_response {
        Some(response) => response,
        None if unknown => return local(rendered(Failure::UnknownModel(call.model.clone()))),
        None => {
            let outcome = run.attempts(&routed, resolved.explicit).await;
            run.render(outcome)
        }
    };
    // Old `traced`: the entry that served, when `routing.providers` or a load balancer is in
    // play, so a config without them answers exactly as before.
    if (routed_header || is_router)
        && let Some(value) = run.selected.as_deref().and_then(|e| HeaderValue::from_str(e).ok())
    {
        response.headers_mut().insert("x-ck-routed-provider", value);
    }
    if run.number == 0 {
        log::local(id, call.reference.as_deref(), response.status().as_u16(), call.began);
    }
    response
}

/// One request's attempts.
struct Run<'a> {
    rt: &'a Arc<Runtime>,
    request: &'a RequestContext,
    admitted: &'a RequestContext,
    routing: Arc<ck_config::routing::Routing>,
    private: bool,
    router_tokens: Option<usize>,
    upload: &'a Arc<Upload>,
    call: &'a Arc<Call>,
    /// The configuration this request runs with (old `run`'s `cfg`).
    config: Arc<Config>,
    /// The provider rules of the same publication (old `run`'s `policy`).
    rules: Arc<Rules>,
    /// The model registry of that configuration and the credential set.
    registry: Arc<Registry>,
    /// The route's `load-balancers` targets.
    targets: Option<Vec<ck_config::routing::Target>>,
    /// The candidates over the credential set of store epoch `epoch`.
    candidates: Arc<[Arc<ProviderCandidate>]>,
    credentials: Option<Arc<Vec<Arc<ck_provider::credential::Credential>>>>,
    epoch: u64,
    /// The derived session of the request (old `ExecRequest::derived_session`).
    derived_session: Option<String>,
    /// The OAuth alias table of the request's configuration (old `aliases`).
    aliases: &'a HashMap<String, Vec<registry::OAuthAlias>>,
    /// The codec request ID of every stream of the request.
    request_id: LocalId,
    include_usage: bool,
    /// The client's document until an attempt takes it; later attempts rebuild it from the
    /// request stream (old `rebuild`).
    owned: Option<OwnedRequest>,
    turn: Option<Turn>,
    cancel: Option<CancellationToken>,
    /// The last attempt's number.
    number: u32,
    /// The entry of the last selected candidate (old `Trace::routed_provider`).
    selected: Option<String>,
}

/// What one selected candidate came to (old `dispatch.rs` `Attempt`).
enum Tried {
    /// Committed: the client's response.
    Done(Response),
    Judged(Option<u32>),
    /// Terminal for the whole request.
    Stop(Paired<ExecError>),
    /// Failed over; try the next candidate.
    Next(Paired<ExecError>),
    /// Dispatch did not start because the chosen credential changed or was revoked.
    Reselect,
    /// Every model of this candidate refused the request before sending; try the next.
    Skip(ExecError),
}

/// What one attempt came to (old `dispatch/attempt.rs` `Ran`). The lease comes back with
/// every failure; a committed attempt's went to its finalizer.
enum Ran {
    Repair(Lease),
    Committed(Response),
    Judged(Option<u32>),
    Unavailable,
    Failed(ExecError, Lease, Option<CountRejection>, Option<ChatRejection>),
    Stop(ExecError, Lease),
    Skip(ExecError, Lease),
}

enum AttemptOutcome {
    Committed(Response),
    Judged(Option<u32>),
    Stop(Paired<Failure>),
    Exhausted(Paired<Failure>),
}

impl Run<'_> {
    /// The candidates a pick chooses from: the store's current credentials that the
    /// request's registry admits for its route (old `select_ranked`, which ran `ready` over
    /// `inner.creds` for each attempt, runtime/state.rs:2467-2478). They are rebuilt with the
    /// request's registry, aliases and rules whenever the credential set changed, so a
    /// removed, disabled or re-tokened credential is never sent to from an earlier copy, and
    /// a credential whose grant blocks it is left out (old `grant_blocks`).
    fn current(&mut self, route: &RouteMatch) -> Vec<Arc<ProviderCandidate>> {
        let store = &self.rt.store;
        if store.epoch() != self.epoch {
            let (epoch, credentials) = store.epoch_snapshot();
            self.candidates = build_candidates(
                &self.registry,
                self.aliases,
                &credentials,
                route,
                self.targets.as_deref(),
                &self.rules,
                self.call.job_pin.as_deref(),
            );
            self.credentials = self.call.observation.as_ref().map(|_| Arc::new(credentials));
            self.epoch = epoch;
        }
        // Baseline WithDisallowFreeAuth: never pick a free Codex plan for a gpt-image tool model.
        let disallow_free = matches!(self.call.protocol, Protocol::Image { .. })
            && crate::inference::images::is_codex_tool_model(&self.call.model);
        self.candidates
            .iter()
            .filter(|c| {
                let credential = &c.credential;
                self.router_admits(c, route)
                    && !(store.grant_blocks(credential)
                        || disallow_free
                            && credential.provider.trim().eq_ignore_ascii_case("codex")
                            && credential
                                .attributes
                                .get("plan_type")
                                .is_some_and(|plan| plan.trim().eq_ignore_ascii_case("free")))
            })
            .cloned()
            .collect()
    }

    /// Old `run_loop` (546ca49d dispatch.rs:921-1216) for one Chat request: rounds of
    /// selection and attempts until one commits, a failure stops the request, or no round
    /// remains; then the round's error, preferring the latest one that reached an upstream.
    async fn attempts(&mut self, routed: &Arc<Routed>, direct_explicit: bool) -> AttemptOutcome {
        let control = self.rt.control.clone();
        let eager_affinity = direct_explicit && self.call.protocol.operation() != Operation::CountTokens;
        let policy = self.routing.clone();
        let routing = &policy;
        let providers = &routed.route.providers;
        let model = &routed.route.model;
        let mut route = routed.route.clone();
        let mut exclude: Vec<String> = Vec::new();
        // Go `preferredExecutionAttemptError`: the latest failure that reached upstream wins
        // over later selection failures.
        let mut upstream: Option<(Paired<ExecError>, String)> = None;
        loop {
            let mut last: Option<Paired<ExecError>> = None;
            // A destination refusal answers only when no candidate failed after sending.
            let mut skipped: Option<ExecError> = None;
            let mut attempted: Vec<String> = Vec::new();
            let pick_failure = loop {
                if self.owner_ended() {
                    return AttemptOutcome::Stop(Failure::Exec(ended(Terminal::Cancelled)).into());
                }
                if routing.max_retry_credentials > 0 && attempted.len() >= routing.max_retry_credentials {
                    break None;
                }
                let selection = ck_data_control::select::Selection {
                    routing,
                    route: &route,
                    session: &routed.session,
                    lcp: routed.lcp.as_ref(),
                    exclude: &exclude,
                };
                let candidates = self.current(&routed.route);
                let picked = match lease::pick_candidate(control.selector(), selection, &candidates, eager_affinity) {
                    Ok(picked) => picked,
                    Err(AcquireError::Cooldown { wait, cause }) => {
                        let provider = if providers.len() == 1 {
                            providers[0].clone()
                        } else {
                            String::new()
                        };
                        break Some(Failure::Cooldown {
                            model: model.clone(),
                            provider,
                            wait,
                            cause,
                        });
                    }
                    Err(AcquireError::Unavailable { retry_after, cause }) => {
                        break Some(Failure::Unavailable {
                            code: if retry_after.is_some() {
                                "auth_unavailable"
                            } else {
                                "auth_not_found"
                            },
                            providers: providers.clone(),
                            model: model.clone(),
                            cause,
                            retry_after,
                        });
                    }
                };
                let candidate = candidates[picked.index].clone();
                exclude.push(candidate.credential.id.clone());
                let previous = self.selected.replace(entry_name(&candidate).to_owned());
                let lease = Lease::new(
                    control.clone(),
                    self.rt.store.clone(),
                    routed.clone(),
                    candidate.clone(),
                    picked,
                    !eager_affinity,
                );
                let c = &candidate.credential;
                let route_model = if self.router_tokens.is_some() {
                    router::attempt_model(&candidate, &route)
                } else {
                    std::borrow::Cow::Borrowed(candidate.route_model.as_str())
                };
                let route_model = route_model.as_ref();
                // R5: the upstream models (old `execution_models`); an alias pool rotates once
                // per selection (Go `nextModelPoolOffset`), and a model cooling on this
                // account is skipped.
                let (mut models, alias, selection_model) = if self.call.job_pin.is_some() {
                    (
                        vec![(route_model.to_owned(), None)],
                        Default::default(),
                        route_model.to_owned(),
                    )
                } else {
                    let (models, alias) = registry::execution_model_rows(self.aliases, c, route_model);
                    (models, alias, registry::selection_model(self.aliases, c, route_model))
                };
                // A force-mapped alias is what the client sees as the response model (old
                // `forced_alias`, 546ca49d dispatch.rs:1406).
                let shown = (alias.force_mapping && !alias.original_alias.is_empty()).then_some(alias.original_alias);
                let pooled = models.len() > 1;
                if pooled {
                    let key = format!(
                        "{}|{}|{}",
                        c.id.trim().go_lower(),
                        registry::provider_key(c),
                        canonical_model(registry::strip_prefix(route_model, c)).go_lower()
                    );
                    let offset = control.next_pool_offset(&key, models.len());
                    models.rotate_left(offset);
                }
                let now = Instant::now();
                models.retain(|(m, _)| {
                    let state = registry::state_model(&selection_model, route_model, m, pooled);
                    self.alias_admitted(&candidate, m) && !control.selector().blocked(&*candidate, &state, now)
                });
                if models.is_empty() {
                    continue;
                }
                let mut sent = false;
                let tried = self
                    .models(lease, &models, &selection_model, pooled, shown.as_deref(), &mut sent)
                    .await;
                if sent {
                    attempted.push(c.id.clone());
                }
                match tried {
                    Tried::Done(response) => return AttemptOutcome::Committed(response),
                    Tried::Judged(grade) => return AttemptOutcome::Judged(grade),
                    Tried::Stop(error) => return AttemptOutcome::Stop(error.failure()),
                    Tried::Skip(error) => skipped = Some(error),
                    Tried::Reselect => {
                        // Nothing was sent: do not exclude the replacement revision or
                        // count this selection against the request's attempt limit.
                        exclude.pop();
                        self.selected = previous;
                    }
                    Tried::Next(error) => {
                        if classify::upstream_attempted(&error.error) {
                            upstream = Some((error.clone(), entry_name(&candidate).to_owned()));
                        }
                        last = Some(error);
                    }
                }
            };
            // The round's error decides retries: an attempt error when there was one, else
            // the selection failure.
            let round_error = match (last.or_else(|| skipped.map(Into::into)), pick_failure) {
                (Some(error), _) => error.failure(),
                (None, Some(failure)) => failure.into(),
                (None, None) => Failure::Unavailable {
                    code: "auth_not_found",
                    providers: providers.clone(),
                    model: model.clone(),
                    cause: None,
                    retry_after: None,
                }
                .into(),
            };
            // Go `shouldRetryAfterErrorWithAttempted` / `isRequestRetryRoundError`.
            let (status, retry_round) = match &round_error.error {
                Failure::Exec(e) => (
                    classify::go_status(e),
                    classify::is_retry_round(e) && !classify::is_request_invalid(e),
                ),
                Failure::Cooldown { .. } => (429, true),
                Failure::Unavailable {
                    retry_after: Some(_), ..
                } => (503, true),
                _ => (0, false),
            };
            if !retry_round || self.private {
                return self.exhausted(round_error, upstream);
            }
            let candidates = self.current(&routed.route);
            let Some(wait) =
                control
                    .selector()
                    .retry_wait(routing, &route, &refs(&candidates), status, &attempted, Instant::now())
            else {
                return self.exhausted(round_error, upstream);
            };
            if !wait.is_zero() {
                tokio::select! {
                    _ = cancelled(self.cancel.as_ref()) => {
                        return AttemptOutcome::Stop(Failure::Exec(ended(Terminal::Cancelled)).into());
                    }
                    _ = self.rt.response_shutdown.cancelled() => {
                        return AttemptOutcome::Stop(Failure::Exec(ended(Terminal::Shutdown)).into());
                    }
                    _ = tokio::time::sleep(jitter(wait, routing.max_retry_interval)) => {}
                }
            }
            route.retry_round += 1;
            exclude.clear();
        }
    }

    fn exhausted(&mut self, failure: Paired<Failure>, upstream: Option<(Paired<ExecError>, String)>) -> AttemptOutcome {
        if let Some((error, provider)) = upstream {
            if self.router_tokens.is_some() {
                self.selected = Some(provider);
            }
            return if self.router_tokens.is_some() && classify::is_request_invalid(&error.error) {
                AttemptOutcome::Stop(error.failure())
            } else {
                AttemptOutcome::Exhausted(error.failure())
            };
        }
        if matches!(&failure.error, Failure::Exec(error) if classify::is_request_invalid(error)) {
            AttemptOutcome::Stop(failure)
        } else {
            AttemptOutcome::Exhausted(failure)
        }
    }

    fn render(&self, outcome: AttemptOutcome) -> Response {
        match outcome {
            AttemptOutcome::Committed(response) => response,
            AttemptOutcome::Stop(failure) | AttemptOutcome::Exhausted(failure) => failure.render(self),
            AttemptOutcome::Judged(_) => unreachable!("private grade cannot be rendered publicly"),
        }
    }

    /// Old `attempt` (546ca49d dispatch.rs:1373-1585) for one selected candidate: its
    /// upstream models in turn, each its own attempt; a failure ends the candidate when it
    /// stops the request, is the last model, or cools the whole credential.
    async fn models(
        &mut self,
        mut lease: Lease,
        models: &[(String, Option<usize>)],
        selection_model: &str,
        pooled: bool,
        shown: Option<&str>,
        sent: &mut bool,
    ) -> Tried {
        let rules = self.rules.clone();
        let rules = &*rules;
        let route_model = lease.candidate.route_model.clone();
        let mut last = None;
        let mut skip = None;
        for (i, (upstream, row)) in models.iter().enumerate() {
            // Go `stateModelForExecution`.
            let state = registry::state_model(selection_model, &route_model, upstream, pooled);
            lease.execution_model = state.clone();
            let result = self.attempt(lease, upstream, *row, shown, false, sent).await;
            let result = match result {
                Ran::Repair(lease) => self.attempt(lease, upstream, *row, shown, true, sent).await,
                result => result,
            };
            let (error, rejection, chat_rejection) = match result {
                Ran::Repair(_) => return Tried::Stop(defective().into()),
                Ran::Committed(response) => return Tried::Done(response),
                Ran::Judged(grade) => return Tried::Judged(grade),
                Ran::Unavailable => {
                    return last
                        .map(Tried::Next)
                        .or_else(|| skip.map(Tried::Skip))
                        .unwrap_or(Tried::Reselect);
                }
                Ran::Stop(error, stopped) => {
                    if stopped.started {
                        let outcome =
                            Selected::Neutral(candidate::classify(&error, &stopped.candidate.credential, rules));
                        stopped.complete(outcome);
                    }
                    return Tried::Stop(error.into());
                }
                Ran::Skip(error, skipped) => {
                    lease = skipped;
                    if i + 1 < models.len() {
                        skip = Some(error);
                        continue;
                    }
                    return last.map_or(Tried::Skip(error), Tried::Next);
                }
                Ran::Failed(error, failed, rejection, chat_rejection) => {
                    lease = failed;
                    (error, rejection, chat_rejection)
                }
            };
            let credential = &lease.candidate.credential;
            let action = rules.error_action(credential, &error);
            // Source: crates/ck-server/src/inference/dispatch.rs@546ca49d. A missing
            // operation endpoint is not evidence that the credential should cool.
            let operation = self.call.protocol.operation();
            let compact = (operation == Operation::Compact).then(|| classify::compact_class(&error));
            let neutral = !action.force_cooldown
                && (compact == Some(classify::CompactClass::Unsupported)
                    || (operation == Operation::CountTokens && classify::is_count_endpoint_missing(&error, upstream)));
            let classified = candidate::classify(&error, credential, rules);
            let outcome = if neutral {
                Selected::Neutral(classified)
            } else {
                Selected::Failure(classified)
            };
            let stop = if self.private || self.call.protocol.is_deferred() || self.call.job_pin.is_some() {
                // A sent job operation must not be replayed against another target.
                true
            } else if action.matched {
                action.stop
            } else if let Some(class) = compact {
                class == classify::CompactClass::ClientFault
            } else {
                classify::is_request_invalid(&error)
            };
            // A credential-wide quota ends this credential's model pool.
            let last_here = stop || i + 1 == models.len() || classify::credential_scoped(&error);
            let error = Paired {
                error,
                neutral: rejection.filter(|_| matches!(&outcome, Selected::Neutral(_))),
            };
            let result = LeaseResult {
                outcome,
                chat_rejection,
                native_terminal: None,
            };
            if last_here {
                lease.complete(result);
                return if stop { Tried::Stop(error) } else { Tried::Next(error) };
            }
            lease.note(&state, &result);
            last = Some(error);
        }
        Tried::Next(last.expect("at least one model was attempted"))
    }

    /// One attempt (old `dispatch/attempt.rs` `run` for the Chat contract arm): its own
    /// fence, response stream, completion and finalizer; then the start and the first
    /// deliverable byte, which commits it. `shown` is the force-mapped alias the client sees
    /// as the response model.
    async fn attempt(
        &mut self,
        mut lease: Lease,
        upstream: &str,
        row: Option<usize>,
        shown: Option<&str>,
        repair: bool,
        sent: &mut bool,
    ) -> Ran {
        let rt = self.rt;
        let store = &*rt.streams;
        let candidate = lease.begin_attempt();
        self.number += 1;
        let number = self.number;
        let identity = Identity {
            request_id: self.request_id,
            stream_id: local_id(),
            attempt: u64::from(number),
            direction: Direction::Response,
        };
        let capability = self
            .router_tokens
            .and_then(|_| self.target_capability(&candidate, upstream));
        let attempt = Attempt {
            credential: &candidate.credential,
            cfg: &self.config,
            model: upstream,
            headers: &self.call.headers,
            resolved_model: capability.as_ref(),
            identity,
        };
        let mut owned = match self.owned.take() {
            Some(owned) => owned,
            None => match rebuild(store, self.upload, self.call.protocol.operation()) {
                Ok(owned) => owned,
                Err(error) => return Ran::Stop(codec_stop(error), lease),
            },
        };
        if self.call.protocol.format() == Format::OpenAIResponse {
            let producer = provenance::Producer {
                provider: &candidate.credential.provider,
                credential: &candidate.credential.id,
            };
            let allowed = provenance::admit(&owned.document, producer).and_then(|admission| match admission {
                provenance::Admission::Keep => Ok(()),
                provenance::Admission::Drop => {
                    provenance::drop_foreign(&mut self.upload.0.allocator(), &mut owned.document, producer)
                }
                provenance::Admission::Refuse => Err(codec::Error::Unsupported),
            });
            if let Err(error) = allowed {
                return Ran::Skip(skip(&error), lease);
            }
            if (self.turn.is_some_and(|turn| turn.background) || self.call.protocol.operation() != Operation::Generate)
                && let Err(error) = responses_state::withdraw_background(&mut owned.document)
            {
                return Ran::Stop(codec_stop(error), lease);
            }
        }
        // R6: this attempt's fence, for its own credential and model.
        let fenced = match owned.fence(|view| rt.executors.refence(&attempt, view)) {
            Ok(fenced) => fenced,
            Err(refusal) => {
                let (error, owned) = *refusal;
                self.owned = Some(owned);
                return match error {
                    codec::Error::Unsupported | codec::Error::Schema | codec::Error::MaxTokensRequired => {
                        Ran::Skip(skip(&error), lease)
                    }
                    error => Ran::Stop(codec_stop(error), lease),
                };
            }
        };
        // The attempt's output, resolved here into the stream handles ck-provider takes.
        let response = match store.create_dependent(&self.upload.0) {
            Ok(response) => response,
            Err(error) => return Ran::Stop(stored(&error), lease),
        };
        let output = DataRef {
            kind: DataKind::Document,
            purpose: Purpose::AttemptOutput,
            source: response.id(),
            after: 0,
            generation: response.id(),
        };
        let readers = (|| {
            Ok::<_, ck_stream::Error>((
                store.reader(output.source, output.after)?,
                store.reader(output.source, output.after)?,
                store.reader(output.source, output.after)?,
                store.egress_reader(output.source, output.after)?,
            ))
        })();
        let (producer, ingress, usage_reader, mut client_reader) = match readers {
            Ok(readers) => readers,
            Err(error) => {
                let mut response = response;
                response.finish(Terminal::Gone);
                return Ran::Stop(stored(&error), lease);
            }
        };
        let mut handle = response.allocator();
        let protocol = self.call.protocol;
        let framing = protocol.framing(self.call.stream, self.call.alt.is_some());
        let egress = match if self.private {
            Ok(None)
        } else if let Some(turn) = self.turn {
            response_egress(
                &mut handle,
                turn,
                protocol.operation(),
                fenced.validated().view(),
                self.call.stream,
                shown,
            )
            .map(Some)
        } else {
            protocol
                .egress(&mut handle, identity, framing, self.include_usage, shown)
                .map(Some)
        } {
            Ok(egress) => egress,
            Err(error) => {
                let mut response = response;
                response.finish(Terminal::Gone);
                return Ran::Stop(codec_stop(error), lease);
            }
        };
        // Each send is its own dispatch (old `lease.redispatch()`, attempt.rs:348).
        lease.redispatch();
        let target = Target {
            candidate: candidate.clone(),
            upstream_model: Arc::from(upstream),
            state_model: lease.execution_model.clone(),
            picked: lease.stamped(),
            capability,
        };
        let bound = rt
            .control
            .attempt_under(self.request, self.admitted, number, target, output);
        let (started_tx, started_rx) = oneshot::channel();
        let (outcome_tx, outcome_rx) = oneshot::channel();
        let (settled_tx, settled_rx) = watch::channel(false);
        let (lease_tx, lease_rx) = oneshot::channel();
        let streams = Arc::new(Streams {
            response: response.allocator(),
            upload: self.upload.clone(),
        });
        let publication = self
            .turn
            .filter(|turn| turn.stored || self.call.socket.is_some())
            .map(|turn| {
                Arc::new(Publication::new(
                    rt,
                    self.call.scope.clone(),
                    StoredTurn {
                        streams: streams.clone(),
                        turn,
                        shown: shown.map(Into::into),
                        provider: candidate.credential.provider.as_str().into(),
                        credential: candidate.credential.id.as_str().into(),
                    },
                    self.call.buffered_background(turn),
                    self.call
                        .socket
                        .as_ref()
                        .filter(|_| !turn.stored)
                        .map(|socket| socket.pin.clone()),
                ))
            });
        let previous = self.turn.and_then(|turn| turn.previous);
        let native = (matches!(self.call.protocol, Protocol::Responses { .. })
            && self.call.socket.is_none()
            && (ck_provider::openai_compat::handles(&candidate.credential.provider)
                || candidate.credential.provider == "xai"))
            .then(|| NativeAttempt {
                allow_storage: !repair && self.turn.is_some_and(|turn| turn.stored),
                session_scope: if candidate.credential.provider == ck_provider::xai::PROVIDER {
                    session::caller_scope(&self.call.caller)
                } else {
                    String::new()
                },
                ..Default::default()
            });
        let native_observation = native.as_ref().map(|state| state.observation.clone());
        let rejected_native = || {
            native_observation.as_ref().is_some_and(|observation| {
                matches!(
                    *observation.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                    NativeObservation::Repair { .. }
                )
            })
        };
        let selected = self.call.observation.as_ref().and_then(|_| {
            Some((
                self.epoch,
                u32::try_from(
                    self.credentials
                        .as_ref()?
                        .iter()
                        .position(|c| Arc::ptr_eq(c, &candidate.credential))?
                        + 1,
                )
                .ok()?,
                u32::try_from(self.registry.ids().position(|id| id == self.call.model)? + 1).ok()?,
                row.and_then(|r| u32::try_from(r + 1).ok()),
            ))
        });
        let native_stream_eligible = self.call.stream
            && !self.private
            && !repair
            && self.turn.is_some_and(|t| !t.background && t.previous.is_none());
        let job = Finalizer {
            native_pick: (self.call.native_snapshot.is_some() && number == 1 && native_stream_eligible)
                .then_some((self.epoch, row)),
            native_stream_eligible,
            selected,
            rt: self.rt.clone(),
            native,
            gemini_wire: self.call.gemini_wire(shown, &candidate.credential.provider),
            previous,
            upload: self.upload.0.allocator(),
            streams,
            publication: publication.clone(),
            cancel: self.cancel.clone(),
            private: self.private,
            http_only: self.router_tokens.is_some(),
            response,
            readers: ResponseReaders { producer, ingress },
            usage_reader,
            fenced,
            attempt: bound,
            identity,
            call: self.call.clone(),
            config: self.config.clone(),
            rules: self.rules.clone(),
            routed: lease.routed.clone(),
            bind_dispatch: lease.bind_on_dispatch && !*sent,
            derived_session: self.derived_session.clone(),
            started: started_tx,
            outcome: outcome_tx,
            settled: settled_tx,
            lease: lease_rx,
            line: attempt_log::line(self, number, lease.picked.pick, &candidate, upstream),
        };
        rt.tasks.spawn(job.run());
        let start = match started_rx.await {
            // Selection and provider execution run on different tasks. A credential may
            // be revoked in between, with no upstream response (or usage) to report.
            Ok(Start::Ended(terminal)) => {
                self.number -= 1;
                return Ran::Stop(ended(terminal), lease);
            }
            Ok(Start::Unavailable) => {
                lease.reported = true;
                self.number -= 1;
                return Ran::Unavailable;
            }
            Ok(Start::Sent(start, lcp)) => {
                lease.picked.lcp = lcp;
                start
            }
            Err(_) => return Ran::Stop(defective(), lease),
        };
        let (streams, upstream_headers, upstream_status, native_exchange) = match start {
            Ok(started) => {
                lease.mark_started(sent);
                started
            }
            // The upstream refused before answering: settled first (old `settle_spawn`).
            Err((error, rejection, chat_rejection)) => {
                let _ = outcome_rx.await;
                if ck_provider::pipeline::refused_local_count(&error) {
                    // An account without a counting endpoint is a neutral skip, not a retry.
                    return Ran::Skip(error, lease);
                }
                lease.mark_started(sent);
                if rejected_native() {
                    return Ran::Repair(lease);
                }
                return match failed(error, lease) {
                    Ran::Failed(error, lease, _, _) if !repair && !self.private && !self.owner_ended() => {
                        let pick =
                            rejection.and_then(|r| CountRejection::at(self, number, &candidate.credential, row, r));
                        Ran::Failed(error, lease, pick, chat_rejection)
                    }
                    other => other,
                };
            }
        };
        let Some(egress) = egress else {
            let grade = router::private_grade(&mut handle, &mut client_reader).await;
            if grade.is_err() {
                handle.finish(Terminal::Cancelled);
            }
            match outcome_rx.await {
                Ok(Ok(())) => {
                    lease.complete(Selected::Success);
                    return Ran::Judged(grade.ok().flatten());
                }
                Ok(Err(error)) => return failed(error, lease),
                Err(_) => return Ran::Stop(defective(), lease),
            }
        };
        // The deferred Chat endpoint used the non-resumable buffered dispatcher in 546ca49d.
        let resumable = !protocol.is_deferred() && self.call.socket.is_none();
        let cursor = resume::Cursor::start(framing);
        let router_precommit = self.router_tokens.is_some() && protocol == Protocol::Chat && self.call.stream;
        let mut delivery = Delivery {
            observation: self.call.observation.clone(),
            handle,
            egress,
            reader: client_reader,
            ended: None,
            gate: Some(settled_rx),
            native: if self.call.stream {
                None
            } else {
                native_observation.clone()
            },
            publication,
            router_precommit,
            units: resumable.then(|| resume::Units::new(framing, cursor)),
            streams,
        };
        let pending = self.call.protocol == Protocol::DeferredPoll && upstream_status == 202;
        match delivery.first().await {
            Ok(first) => {
                // A good first response answers a bounded window's probe now (old
                // `Committed::spawn`); the finalizer reports the producer's outcome.
                lease.accepted();
                let _ = lease_tx.send(lease);
                // The filtered upstream headers sent at commitment (old `attempt.rs` `sent`,
                // `egress::deliver`); the response's own headers win.
                let id = resumable
                    .then(|| {
                        rt.stream_resumes.register(
                            store.limits().header_slots as usize,
                            self.call.scope.clone(),
                            resume::Committed {
                                protocol,
                                framing,
                                identity,
                                include_usage: self.include_usage,
                                router_precommit,
                                turn: self.turn,
                                shown: shown.map(Into::into),
                                streams: delivery.streams.clone(),
                                gate: delivery.gate.clone(),
                            },
                        )
                    })
                    .flatten();
                let mut response = delivery.respond(first, framing);
                if let Some(obs) = native_exchange {
                    response.extensions_mut().insert(obs);
                }
                if resumable {
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                }
                if let Some(id) = id {
                    resume::headers(response.headers_mut(), id, cursor);
                }
                if pending {
                    *response.status_mut() = StatusCode::ACCEPTED;
                }
                if !self.call.protocol.is_deferred() && respond::passthrough_headers(&self.config) {
                    let own = std::mem::replace(
                        response.headers_mut(),
                        respond::filter_upstream_headers(&upstream_headers),
                    );
                    response.headers_mut().extend(own);
                }
                Ran::Committed(response)
            }
            Err(reason) => {
                // An egress defect stops the producer, which would otherwise run on unread.
                if matches!(reason, Uncommitted::Codec(_)) {
                    delivery.handle.finish(Terminal::Cancelled);
                }
                let settled = outcome_rx.await;
                if rejected_native() {
                    return Ran::Repair(lease);
                }
                failed(uncommitted_error(reason, settled), lease)
            }
        }
    }
}

/// The candidates of `route` among `credentials` (R3).
fn build_candidates(
    registry: &Registry,
    aliases: &HashMap<String, Vec<registry::OAuthAlias>>,
    credentials: &[Arc<ck_provider::credential::Credential>],
    route: &RouteMatch,
    targets: Option<&[ck_config::routing::Target]>,
    rules: &Rules,
    job_pin: Option<&str>,
) -> Arc<[Arc<ProviderCandidate>]> {
    if let Some(id) = job_pin {
        // A poll uses its stored upstream model, not an alias that can later be remapped.
        return credentials
            .iter()
            .find(|c| c.id == id && c.provider == ck_provider::xai::PROVIDER)
            .map(|c| {
                Arc::new(ProviderCandidate::new(
                    c.clone(),
                    rules,
                    &route.model,
                    route.model.clone(),
                    Windows::default(),
                ))
            })
            .into_iter()
            .collect();
    }
    candidate::candidates(registry, aliases, credentials, route, targets, rules, &|_| {
        Windows::default()
    })
    .into_iter()
    .map(Arc::new)
    .collect()
}

/// The selection view of `candidates`; built per call, since it is not `Send` across an
/// `.await`.
fn refs(candidates: &[Arc<ProviderCandidate>]) -> Vec<&dyn Candidate> {
    candidates.iter().map(|c| &**c as &dyn Candidate).collect()
}

/// The request document rebuilt from the request stream for a further attempt (old
/// dispatch/attempt.rs `rebuild`; the Responses-only `withdraw_background` does not apply).
fn rebuild(store: &Store, upload: &Upload, operation: Operation) -> codec::Result<OwnedRequest> {
    let mut records = store.reader(upload.0.id(), 0)?;
    let mut owner = upload.0.allocator();
    let (document, media) = codec::chat::request::read_request(&mut owner, &mut records)?;
    Ok(OwnedRequest {
        document,
        media,
        operation,
    })
}

// The attempt failures of 546ca49d crates/ck-server/src/inference/dispatch/attempt.rs
// (`skip` :605-630 without its log, `failed` :638-653, `stored` :656-664, `ended` :667-682,
// `defective` :690-692, `producer_lost` :701-703, `uncommitted_error` :517-529, `stopped`
// :552-562 without the closed-request wait).

/// A destination refusal: neutral for the credential, which selection already excluded.
fn skip(error: &codec::Error) -> ExecError {
    let reason = match error {
        codec::Error::Schema => "the destination's schema refused the request",
        codec::Error::MaxTokensRequired => "max_tokens is required",
        _ => "the destination does not support the request",
    };
    ExecError::local(400, FailureScope::Request, reason)
}

/// A resource failure or defect stops the request; any other attempt failure goes to the
/// error policy.
fn failed(error: ExecError, lease: Lease) -> Ran {
    let stops = error.scope == FailureScope::Request
        && error.headers.is_empty()
        && matches!(
            (error.status, &error.body[..]),
            (503, b"stream.storage_exhausted")
                | (410, b"stream.gone")
                | (500, b"stream.producer_lost")
                | (499 | 503, b"stream.cancelled" | b"stream.shutdown")
        );
    if stops {
        Ran::Stop(error, lease)
    } else {
        Ran::Failed(error, lease, None, None)
    }
}

/// A stream store failure before commitment (old `dispatch/attempt.rs` `stored`).
fn stored(error: &ck_stream::Error) -> ExecError {
    match error {
        ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        ck_stream::Error::Gone => ExecError::local(410, FailureScope::Request, "stream.gone"),
        _ => defective(),
    }
}

/// A request-side codec failure before anything was sent.
fn codec_stop(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(error) => stored(&error),
        _ => defective(),
    }
}

/// The row of a stream that already has `terminal`.
fn ended(terminal: Terminal) -> ExecError {
    match terminal {
        // ponytail: the client status of a cancel or shutdown before commitment is not
        // specified; 499 and 503 name them until the routes switch (D2-3a).
        Terminal::Cancelled | Terminal::ClientDisconnected => {
            ExecError::local(499, FailureScope::Request, "stream.cancelled")
        }
        Terminal::Shutdown => ExecError::local(503, FailureScope::Request, "stream.shutdown"),
        Terminal::Gone => stored(&ck_stream::Error::Gone),
        Terminal::StorageExhausted => stored(&ck_stream::Error::StorageExhausted),
        // A complete answer that gave the client nothing ended before its first payload: the
        // upstream's failure, which fails over.
        Terminal::Done => classify::empty_stream(),
        Terminal::UpstreamError | Terminal::ProducerLost => defective(),
    }
}

/// A gateway defect: 500, never failed over.
fn defective() -> ExecError {
    ExecError::local(500, FailureScope::Request, "stream.producer_lost")
}

/// A producer panic: 502, an attempt failure that may fail over.
fn producer_lost() -> ExecError {
    ExecError::local(502, FailureScope::Transport, "stream.producer_lost")
}

/// The failure of an attempt whose egress returned before its first deliverable byte, from
/// the reason and the producer's settled outcome.
fn uncommitted_error(
    reason: Uncommitted,
    settled: Result<Result<(), ExecError>, oneshot::error::RecvError>,
) -> ExecError {
    match (reason, settled) {
        (Uncommitted::Codec(codec::Error::Storage(error)), _) => stored(&error),
        (Uncommitted::Codec(_), _) => defective(),
        (_, Err(_)) => defective(),
        (_, Ok(Err(error))) => error,
        (Uncommitted::Terminal(terminal), Ok(Ok(()))) => ended(terminal),
        (Uncommitted::Error, Ok(Ok(()))) => defective(),
    }
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/inference/streams/protocol.rs:247-259
/// Chat `stream_options.include_usage`; absent or `null` options are `false`.
fn include_usage(doc: &Document) -> codec::Result<bool> {
    let Some(options) = doc.member(doc.root(), "stream_options")? else {
        return Ok(false);
    };
    if !matches!(doc.node(options)?.value, Node::Object) {
        return Ok(false);
    }
    Ok(match doc.member(options, "include_usage")? {
        Some(flag) => matches!(doc.node(flag)?.value, Node::Bool(true)),
        None => false,
    })
}

/// The streams one attempt keeps: its response stream, discarded with `Terminal::Gone` when
/// the last share drops, which is never before settlement (the finalizer holds a share until
/// it settled), and a share of the request stream.
pub(crate) struct Streams {
    pub(crate) response: Writer,
    upload: Arc<Upload>,
}
impl Streams {
    pub(crate) fn request(&self) -> &Writer {
        &self.upload.0
    }
}

impl Drop for Streams {
    fn drop(&mut self) {
        self.response.finish(Terminal::Gone);
    }
}

type StartedAttempt =
    Result<(Arc<Streams>, HeaderMap, u16, Option<Exchange>), (ExecError, Option<Rejection>, Option<ChatRejection>)>;

enum Start {
    Unavailable,
    Ended(Terminal),
    Sent(StartedAttempt, Option<ck_data_control::lcp::Match>),
}

/// The service-owned finalizer of one attempt.
struct Finalizer {
    native_pick: Option<(u64, Option<usize>)>,
    native_stream_eligible: bool,
    selected: Option<(u64, u32, u32, Option<u32>)>,
    rt: Arc<Runtime>,
    native: Option<NativeAttempt>,
    gemini_wire: GeminiWire,
    previous: Option<ck_data_control::continuation::ResponseId>,
    /// An allocation handle of the request stream, for this attempt's request egress.
    upload: Writer,
    streams: Arc<Streams>,
    publication: Option<Arc<Publication>>,
    cancel: Option<CancellationToken>,
    private: bool,
    http_only: bool,
    response: Writer,
    readers: ResponseReaders,
    usage_reader: Reader,
    fenced: codec::Fenced,
    attempt: ck_data_control::Attempt<Target>,
    identity: Identity,
    /// The request's context for the executor (old `Call`, `ExecRequest` sessions).
    call: Arc<Call>,
    config: Arc<Config>,
    rules: Arc<Rules>,
    routed: Arc<Routed>,
    bind_dispatch: bool,
    derived_session: Option<String>,
    /// The attempt's start: its streams and the upstream's response headers, or the refusal.
    started: oneshot::Sender<Start>,
    outcome: oneshot::Sender<Result<(), ExecError>>,
    /// The settlement gate: opened once the attempt is settled in memory. Dropped unopened
    /// (an unwinding finalizer), it releases its waiters too.
    settled: watch::Sender<bool>,
    /// The lease of an attempt that committed; dropped unsent otherwise.
    lease: oneshot::Receiver<Lease>,
    line: log::Line,
}

fn admit_native(
    rt: &Runtime,
    config: &Arc<Config>,
    snapshot: crate::observability::capture::dispatcher::Snapshot,
    proof: ck_provider::codec::AcceptedNativeStream,
    epoch: u64,
    credential: &Arc<ck_provider::credential::Credential>,
    row: Option<usize>,
) -> Option<(Exchange, std::num::NonZeroU32)> {
    use crate::observability::capture::projection::{OutboundModel, SelectedModel};
    let generation = rt.observed_config_generation(config)?;
    let target = rt.store.observed_slot(epoch, credential)?;
    let model = row
        .and_then(|r| u32::try_from(r.checked_add(1)?).ok())
        .map_or(SelectedModel::Unavailable, |ordinal| SelectedModel::Catalogue {
            ordinal,
        });
    let obs = rt.observation.get()?.admit_native(snapshot, proof)?;
    let n = obs.gateway_attempt(generation, epoch, target, None, model, OutboundModel::Unavailable)?;
    Some((obs, n))
}

impl Finalizer {
    async fn run(self) {
        use std::sync::PoisonError;

        let Finalizer {
            native_pick,
            native_stream_eligible,
            selected,
            rt,
            native,
            gemini_wire,
            previous,
            mut upload,
            streams,
            publication,
            cancel,
            private,
            http_only,
            mut response,
            readers,
            usage_reader,
            fenced,
            attempt,
            identity,
            call,
            config,
            rules,
            routed,
            bind_dispatch,
            derived_session,
            mut started,
            outcome,
            settled: gate,
            lease,
            line,
        } = self;
        #[cfg(test)]
        {
            let gate = rt.before_dispatch.lock().unwrap().take();
            if let Some(gate) = gate {
                let _ = gate.ready.send(());
                let _ = gate.release.await;
            }
        }
        let terminal = if rt.response_shutdown.is_cancelled() {
            Some(Terminal::Shutdown)
        } else if cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
            Some(Terminal::Cancelled)
        } else {
            None
        };
        if let Some(terminal) = terminal {
            response.finish(terminal);
            let _ = started.send(Start::Ended(terminal));
            return;
        }
        let target = &attempt.target;
        // Recheck at dispatch, including each alias-pool send, not only when the
        // handler selected this lease. No network I/O runs under the store lock.
        if !rt.store.can_dispatch(&target.candidate.credential) {
            response.finish(Terminal::Gone);
            let _ = started.send(Start::Unavailable);
            return;
        }
        let operation = call.protocol.operation();
        let mut picked = target.picked.clone();
        let bind = |picked: &mut Picked| {
            rt.control
                .selector()
                .bind_dispatch(routed.selection(&[]), picked, Instant::now())
        };
        if bind_dispatch && operation != Operation::CountTokens {
            bind(&mut picked);
        }
        // An LCP pick's session is the attempt's canonical session (old dispatch.rs:1400).
        let client_session = |picked: &Picked| match &picked.lcp {
            Some(m) => Some(session::bound_session_identity(&m.session)),
            None => routed.session.session.clone(),
        };
        let mut session = client_session(&picked);
        let usage_handle = response.allocator();
        let started_at = Instant::now();
        let mut reported_headers = None;
        let confirmation = std::sync::Mutex::new(None);
        let mut logical = None;
        let mut invocation = None;
        let result = {
            let provider = Attempt {
                credential: &target.candidate.credential,
                cfg: &config,
                model: &target.upstream_model,
                headers: &call.headers,
                resolved_model: target.capability.as_ref(),
                identity,
            };
            // No usage observer: usage comes from the canonical stream (§6).
            let usage = UsageSink::default();
            let client = Client {
                caller: &call.access,
                headers: &call.headers,
                route: call.path(),
                alt: call.alt.as_deref(),
                streaming: (call.protocol != Protocol::Chat).then_some(call.stream),
                session: session.as_deref(),
                execution_session: call
                    .socket
                    .as_ref()
                    .filter(|_| !http_only)
                    .map(|socket| socket.execution.id.as_str()),
                derived_session: derived_session.as_deref(),
                usage: &usage,
                original: &call.body,
            };
            let owner_ended =
                || rt.response_shutdown.is_cancelled() || cancel.as_ref().is_some_and(CancellationToken::is_cancelled);
            let live = || !owner_ended() && call.protocol.can_dispatch(&rt, &call, &target.candidate.credential);
            let storage = |wire_target, confirm: bool| {
                if !confirm {
                    return rt.continuation.may_store(wire_target);
                }
                let mut held = confirmation.lock().unwrap_or_else(PoisonError::into_inner);
                debug_assert!(held.is_none());
                *held = rt.continuation.confirm(wire_target);
                held.is_some()
            };
            let lookup = |key| previous.and_then(|id| rt.responses.native_binding(&call.scope, id, key));
            let mut request = Request::owned(fenced, client)
                .with_gemini_wire(gemini_wire)
                .with_reply_limit(private.then_some(router::REPLY_LIMIT))
                .with_resend_fence(&live)
                .with_native(native.as_ref(), previous.map(|_| &lookup as &_), &storage);
            let start = async {
                if let Some(obs) = &call.observation {
                    if let (Some((generation, target_slot, public, row)), Some(config_generation)) =
                        (selected, rt.observed_config_generation(&config))
                    {
                        let model = match row {
                            Some(ordinal) => {
                                Some(crate::observability::capture::projection::SelectedModel::Catalogue { ordinal })
                            }
                            None => call
                                .uncatalogued_model(&rt, obs, &target.upstream_model)
                                .map(|ordinal| {
                                    crate::observability::capture::projection::SelectedModel::Uncatalogued { ordinal }
                                }),
                        };
                        if let Some(model) = model {
                            logical = obs.attempt(config_generation, generation, target_slot, public, model);
                        } else {
                            obs.discard();
                        }
                    } else {
                        obs.discard();
                    }
                }
                if call.socket.is_some() && !http_only {
                    rt.executors
                        .start_turn(&provider, &mut request, &mut upload, response, readers)
                        .await
                } else {
                    if !private
                        && !http_only
                        && !owner_ended()
                        && let Some(dispatch) = &call.gateway_dispatch
                    {
                        invocation = dispatch.invoke(provider.credential).map(|ordinal| (dispatch, ordinal));
                    }
                    rt.executors
                        .start(&provider, &mut request, &mut upload, response, readers)
                        .await
                        .map(|started| (started, None))
                }
            };
            tokio::select! {
                biased;
                _ = rt.response_shutdown.cancelled() => {
                    streams.response.allocator().finish(Terminal::Shutdown);
                    Err(ended(Terminal::Shutdown))
                }
                _ = cancelled(cancel.as_ref()) => {
                    streams.response.allocator().finish(Terminal::Cancelled);
                    Err(ended(Terminal::Cancelled))
                }
                // Ordinary authenticated Count awaits this reply in the HTTP request itself.
                // Once start wins, producer settlement no longer depends on that receiver.
                _ = started.closed(), if call.protocol == Protocol::AnthropicCount && !call.access.principal.is_empty() => {
                    streams.response.allocator().finish(Terminal::Cancelled);
                    Err(ended(Terminal::Cancelled))
                }
                result = start => result,
            }
        };
        drop(upload);
        // Count adapters may refuse a locally unsupported endpoint after refencing.
        if bind_dispatch
            && operation == Operation::CountTokens
            && !result.as_ref().is_err_and(ck_provider::pipeline::refused_local_count)
        {
            bind(&mut picked);
            session = client_session(&picked);
        }
        let mut failure = None;
        let mut native_exchange = None;
        let mut native_protocol = None;
        let mut result = match result {
            Err(error) => {
                if call.protocol == Protocol::Chat {
                    failure = crate::observability::capture::projection::AttemptFailure::rejected_start(&error);
                }
                let rejection = call
                    .count_snapshot
                    .and_then(|_| match AttemptFailure::rejected_start(&error)? {
                        AttemptFailure::Rejection(proof) => Some(proof),
                        _ => None,
                    });
                let chat_rejection = match (invocation, failure) {
                    (Some((dispatch, ordinal)), Some(AttemptFailure::Rejection(rejection))) if error.status == 429 => {
                        Some(ChatRejection {
                            correlation: dispatch.correlation.clone(),
                            ordinal,
                            rejection,
                        })
                    }
                    _ => None,
                };
                let _ = started.send(Start::Sent(Err((error.clone(), rejection, chat_rejection)), picked.lcp));
                Err(error)
            }
            Ok((begun, transport_cancel)) => {
                reported_headers =
                    crate::observability::usage_record::response_headers(rt.usage_queue(), &begun.headers);
                if let (Some(proof), Some(snapshot), Some((epoch, row))) =
                    (begun.accepted_native_stream, call.native_snapshot, native_pick)
                {
                    native_exchange =
                        admit_native(&rt, &config, snapshot, proof, epoch, &target.candidate.credential, row);
                    logical = native_exchange.as_ref().map(|(_, n)| *n);
                }
                let _ = started.send(Start::Sent(
                    Ok((
                        streams.clone(),
                        begun.headers,
                        begun.status,
                        native_exchange.as_ref().map(|(obs, _)| obs.clone()),
                    )),
                    picked.lcp,
                ));
                drop(begun.stream);
                let accepted_invocation = invocation.filter(|_| {
                    native_stream_eligible
                        && matches!(call.protocol, Protocol::Responses { codex: false })
                        && begun.accepted_native_stream.is_some()
                });
                let mut producer = begun.producer.completion();
                tokio::select! {
                    result = &mut producer => result.map_err(|_| producer_lost()).and_then(|r| r.map_err(|failed| {
                        if (native_exchange.is_some() || accepted_invocation.is_some()) && !rt.response_shutdown.is_cancelled() && !cancel.as_ref().is_some_and(CancellationToken::is_cancelled) {
                            if native_exchange.is_some() {
                                failure = failed.protocol_error.map(AttemptFailure::protocol);
                            }
                            native_protocol = accepted_invocation.zip(failed.protocol_error);
                        }
                        failed.error
                    })),
                    _ = cancelled(cancel.as_ref()) => {
                        if let Some(transport_cancel) = transport_cancel {
                            transport_cancel.cancel().await;
                        }
                        streams.response.allocator().finish(Terminal::Cancelled);
                        producer.await.map_err(|_| producer_lost()).and_then(|r| r.map_err(|failed| failed.error))
                    }
                }
            }
        };
        let mut confirmation = confirmation.into_inner().unwrap_or_else(PoisonError::into_inner);
        let binding = native.as_ref().and_then(|native| {
            let mut observation = native.observation.lock().unwrap_or_else(PoisonError::into_inner);
            match &mut *observation {
                NativeObservation::Repair { missing_echo, rejected } => {
                    if *missing_echo && let Some(lease) = confirmation.take() {
                        lease.ignored();
                    }
                    if let (Some(id), Some(observed)) = (previous, rejected) {
                        rt.responses.invalidate_native(&call.scope, id, observed);
                    }
                    if result.is_ok() {
                        result = Err(ExecError::local(
                            502,
                            FailureScope::Request,
                            "upstream did not confirm native continuation",
                        ));
                    }
                    None
                }
                NativeObservation::Stored(_) if result.is_ok() => {
                    let NativeObservation::Stored(binding) = std::mem::take(&mut *observation) else {
                        unreachable!()
                    };
                    Some(binding)
                }
                _ => None,
            }
        });
        drop(confirmation);
        let status = match &result {
            Ok(()) => 200,
            Err(error) => error.status,
        };
        // Every outcome above left the response stream with a terminal, so the reader ends.
        let (usage, facts) = usage_snapshot::read(usage_handle, usage_reader).await;
        let snapshot = match call.protocol {
            // These codecs publish the one claimed job report under its own scope.
            Protocol::Video(_) | Protocol::ImagePoll => usage
                .scoped()
                .find_map(|(scope, report)| scope.starts_with("job:").then_some((Some(scope), report))),
            _ if operation == Operation::CountTokens => None,
            _ => usage.attempt().map(|report| (None, report)),
        };
        let debit_scope = snapshot.and_then(|(scope, _)| scope);
        let debit = snapshot.map(|(_, usage)| Usage {
            total: usage.total_tokens,
            input: usage.input_tokens,
            output: usage.output_tokens,
        });
        let settled: Outcome = rt.control.complete(attempt.completion, debit);
        use crate::observability::usage_record::{self, AttemptReport};
        usage_record::publish(
            rt.usage_queue(),
            AttemptReport {
                line: &line,
                caller: &call.access,
                credential: &target.candidate.credential,
                upstream_model: &target.upstream_model,
                endpoint: call.path(),
                method: &call.method,
                operation: Some(operation),
                stream: call.stream,
                session: session.as_deref(),
                headers: &call.headers,
                latency: started_at.elapsed(),
                response_headers: reported_headers,
                error: result.as_ref().err(),
            },
            &usage,
            &facts,
            &settled,
            debit_scope,
        );
        if let (Some(obs), Some(ordinal)) = (
            call.observation
                .as_ref()
                .or_else(|| native_exchange.as_ref().map(|(obs, _)| obs)),
            logical,
        ) {
            obs.settled(ordinal, result.is_ok(), failure, debit, &settled);
        }
        log::settled(&line, status, &settled);
        if let Some(publication) = publication {
            publication.ended(result.is_ok(), binding);
        }
        // The debit is in memory: the client may finish, and a failed attempt may answer.
        gate.send_replace(true);
        let _ = outcome.send(result.clone());
        // Release after settlement: the request ID with the outcome and this attempt's
        // hold, then this share of the streams (the client body may hold the other).
        drop(settled);
        drop(attempt.request);
        drop(streams);
        // A committed attempt's selection result is the producer's outcome (old
        // `Committed::spawn`).
        if let Ok(lease) = lease.await {
            let outcome = match &result {
                Ok(()) => Selected::Success,
                Err(error) => Selected::Failure(candidate::classify(error, &target.candidate.credential, &rules)),
            };
            let native_terminal = native_protocol.filter(|_| matches!(outcome, Selected::Failure(_))).map(
                |((dispatch, ordinal), proof)| NativeTerminal {
                    correlation: dispatch.correlation.clone(),
                    ordinal,
                    failure: AttemptFailure::protocol(proof),
                },
            );
            lease.complete(LeaseResult {
                outcome,
                chat_rejection: None,
                native_terminal,
            });
        }
    }
}

/// One attempt's client delivery. Copied in reduced form from 546ca49d
/// crates/ck-server/src/inference/streams/resume.rs `Replay` (`first`, `advance`, `next`,
/// `body`): live delivery from the zero cursor only, without resume units, the Responses
/// index gate or the publication.
struct Delivery {
    observation: Option<Arc<crate::observability::capture::dispatcher::Exchange>>,
    handle: Writer,
    egress: Egress,
    reader: Reader,
    /// Set once the stream's terminal was read: whether the egress delivered a terminal
    /// record. A terminal without one closes the body abnormally.
    ended: Option<bool>,
    native: Option<Arc<std::sync::Mutex<NativeObservation>>>,
    /// The attempt's settlement gate: the body's last bytes (a terminal record's frame, or
    /// its end) are produced only once it opens.
    gate: Option<watch::Receiver<bool>>,
    publication: Option<Arc<Publication>>,
    /// A routed attempt's usage alone is not a deliverable answer before commitment.
    router_precommit: bool,
    /// The body's share of the attempt's streams.
    units: Option<resume::Units>,
    streams: Arc<Streams>,
}

impl Delivery {
    /// The commitment point: encodes records until the egress emits deliverable bytes. An
    /// `error` record ends the attempt before it reaches the egress, so a failed attempt
    /// never commits. Deliverable bytes commit whatever the producer published after them
    /// (old `Replay::first`): a failure that follows ends the committed body instead.
    // Deferred JSON, including an empty pending 202, commits only at its validated,
    // settled Done record, not at the first document chunk.
    async fn first(&mut self) -> Result<Vec<Bytes>, Uncommitted> {
        let deferred = matches!(self.egress, Egress::Deferred(_));
        let mut out = Vec::new();
        loop {
            let lease = match self.reader.next().await {
                Some(Read::Record(lease)) if lease.record().kind == Kind::Error as u32 => {
                    return Err(Uncommitted::Error);
                }
                // A buffered body commits at its `done`, after the debit.
                Some(Read::Record(lease)) if lease.record().kind == Kind::Done as u32 => {
                    if let Some(native) = &self.native {
                        // A rejected echo cannot commit, but its reported usage still settles.
                        passed(&mut self.gate).await;
                        if matches!(
                            *native.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                            NativeObservation::Repair { .. }
                        ) {
                            return Err(Uncommitted::Error);
                        }
                    }
                    if let Some(publication) = &self.publication {
                        publication.reserve();
                    }
                    passed(&mut self.gate).await;
                    lease
                }
                Some(Read::Record(lease)) => lease,
                Some(Read::Terminal(terminal)) => return Err(Uncommitted::Terminal(terminal)),
                None => return Err(Uncommitted::Terminal(Terminal::ProducerLost)),
            };
            let done = lease.record().kind == Kind::Done as u32;
            self.advance(lease, &mut out).map_err(Uncommitted::Codec)?;
            if deferred && done {
                self.egress.finish().map_err(Uncommitted::Codec)?;
                self.ended = Some(true);
                return Ok(out);
            }
            if !deferred && !out.is_empty() {
                if let Some(publication) = self.publication.take() {
                    publication.reserve();
                }
                return Ok(out);
            }
        }
    }

    fn advance(&mut self, lease: ck_stream::Lease, out: &mut Vec<Bytes>) -> codec::Result<()> {
        let Self {
            handle,
            egress,
            units,
            router_precommit,
            ..
        } = self;
        if *router_precommit && lease.record().kind == Kind::Usage as u32 {
            // Advance the codec sequence without letting usage alone commit the route.
            return egress.advance(handle, lease, |_| Ok(()));
        }
        let kind = lease.record().kind;
        egress.advance(handle, lease, |output| {
            if let Some(obs) = &self.observation {
                obs.emission(kind);
            }
            *router_precommit = false;
            if let Some(units) = units {
                return units.push(&output, out).map_err(codec::Error::Storage);
            }
            let mut bytes = Vec::with_capacity(output.len());
            while bytes.len() < output.len() {
                bytes.extend_from_slice(output.chunk(bytes.len()).map_err(codec::Error::Storage)?);
            }
            out.push(Bytes::from(bytes));
            Ok(())
        })
    }

    async fn wait_for_terminal(&mut self, kind: u32) {
        if kind == Kind::Done as u32 || kind == Kind::Error as u32 || kind == Kind::Cancelled as u32 {
            passed(&mut self.gate).await;
        }
    }

    /// The next body bytes; `None` at the end, `Some(Err)` to close the body abnormally.
    async fn next(&mut self, pending: &mut std::collections::VecDeque<Bytes>) -> Option<Result<Bytes, std::io::Error>> {
        loop {
            if let Some(bytes) = pending.pop_front() {
                return Some(Ok(bytes));
            }
            // Every ending waits for the debit, not only `done`: the body's end is the
            // client's completion, however the stream ended. A clean end follows a terminal
            // record, which already passed the gate below.
            match self.ended {
                Some(true) => return None,
                Some(false) => {
                    passed(&mut self.gate).await;
                    self.ended = Some(true);
                    return Some(Err(std::io::Error::other("the stream ended without its terminal")));
                }
                None => {}
            }
            match self.reader.next().await {
                Some(Read::Record(lease)) => {
                    // A terminal record's frame (`[DONE]`, the error frame) is the body's
                    // last bytes.
                    self.wait_for_terminal(lease.record().kind).await;
                    let mut out = Vec::new();
                    let advanced = self.advance(lease, &mut out);
                    pending.extend(out);
                    if advanced.is_err() {
                        self.ended = Some(false);
                    }
                }
                Some(Read::Terminal(_)) => self.ended = Some(self.egress.finish().is_ok()),
                None => self.ended = Some(false),
            }
        }
    }

    /// The committed response. Dropping its body, as a client disconnect does, releases only
    /// the reader and the body's share of the streams.
    fn respond(self, first: Vec<Bytes>, framing: resume::Framing) -> Response {
        let (status, content_type) = self.egress.response_head(framing);
        let body = if first.is_empty() && self.ended == Some(true) {
            Body::empty()
        } else {
            Body::from_stream(futures_util::stream::unfold(
                (self, std::collections::VecDeque::from(first)),
                |(mut delivery, mut pending)| async move {
                    let item = delivery.next(&mut pending).await?;
                    Some((item, (delivery, pending)))
                },
            ))
        };
        (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
    }
}

/// Why delivery returned before the first deliverable byte (546ca49d
/// crates/ck-server/src/inference/streams/resume.rs `Uncommitted`).
#[derive(Debug)]
enum Uncommitted {
    /// The stream published an `error` record: an upstream or producer failure.
    Error,
    /// The stream ended with this terminal and no deliverable byte.
    Terminal(Terminal),
    /// The egress failed: storage, or a gateway defect.
    Codec(codec::Error),
}

/// Waits until `gate` is decided; a gate whose sender went away is decided too. Copied from
/// 546ca49d crates/ck-server/src/inference/responses_state.rs `passed`.
async fn passed(gate: &mut Option<watch::Receiver<bool>>) {
    if let Some(gate) = gate {
        let _ = gate.wait_for(|decided| *decided).await;
    }
}

#[cfg(test)]
#[path = "flow_tests.rs"]
mod tests;

async fn cancelled(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(cancel) => cancel.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn response_egress(
    handle: &mut Writer,
    turn: Turn,
    operation: Operation,
    view: codec::RequestView<'_>,
    stream: bool,
    shown: Option<&str>,
) -> codec::Result<Egress> {
    let mode = if stream {
        codec::BodyMode::Streaming
    } else {
        codec::BodyMode::Buffered
    };
    let mut egress = client::responses_egress(handle, turn.local_id(), operation, mode)?;
    if operation == Operation::Generate {
        egress.echo(handle, view)?;
    }
    if let Some(shown) = shown {
        egress.show_model(shown);
    }
    if turn.stored {
        egress.show_stored();
    }
    if turn.background {
        egress.show_background();
    }
    Ok(Egress::Responses(egress))
}

/// Re-render the retained canonical response, using its own request to echo client fields.
pub(crate) async fn retrieve_response(rt: &Runtime, stored: StoredTurn) -> Option<Response> {
    let StoredTurn {
        streams, turn, shown, ..
    } = stored;
    let store = &*rt.streams;
    let owned = rebuild(store, &streams.upload, Operation::Generate).ok()?;
    let mut handle = streams.response.allocator();
    let reader = store.egress_reader(handle.id(), 0).ok()?;
    let egress = response_egress(
        &mut handle,
        turn,
        Operation::Generate,
        owned.view(),
        false,
        shown.as_deref(),
    )
    .ok()?;
    let mut delivery = Delivery {
        observation: None,
        handle,
        reader,
        egress,
        ended: None,
        gate: None,
        native: None,
        publication: None,
        router_precommit: false,
        units: None,
        streams,
    };
    let first = delivery.first().await.ok()?;
    Some(delivery.respond(first, resume::Framing::Json))
}
