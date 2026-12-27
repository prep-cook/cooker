//! HTTP access logging, following internal/logging/gin_logger.go (v8.0.35).

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::HeaderValue;
use axum::middleware::Next;
use axum::response::Response;
use ck_config::TrustedProxies;

use super::error_log::Attempt;
use crate::Runtime;
use crate::management::api::v0::{API_VERSION, API_VERSION_HEADER};

/// Go keeps the full UUID in request context; only filenames and log lines shorten it.
#[derive(Clone)]
pub struct RequestId(pub String);

/// Marks an answer on a shared route as the Anthropic one, so that it carries `request-id`.
#[derive(Clone)]
pub(crate) struct AnthropicAnswer;

tokio::task_local! {
    static REQUEST_ID: String;
    /// An `/admin` request's id, for its error answers. Kept apart from `REQUEST_ID`,
    /// which marks the inference requests that error logs and observations record.
    pub(crate) static ADMIN_REQUEST_ID: String;
    pub(crate) static CHAT_OBSERVATION: Option<Arc<super::capture::dispatcher::Exchange>>;
    static CLOCK: Arc<Clock>;
}

/// Request-local identity for dispatch code without an HTTP extractor. Captured
/// before dispatch spawns work; never stored in a process-global mutable slot.
pub(crate) fn current_request_id() -> Option<String> {
    REQUEST_ID.try_with(Clone::clone).ok().filter(|id| !id.is_empty())
}

/// When an inference request arrived, when its body was in and when its response first
/// went out: the usage record's timings (`crate::observability::usage_record::Timings`) count from
/// `accepted`. One per HTTP inference request, shared by its request body, its response
/// body and the records of its attempts. Cost: one allocation per inference request.
#[derive(Debug)]
pub struct Clock {
    accepted: Instant,
    body: std::sync::OnceLock<(Instant, u64)>,
    response: std::sync::OnceLock<Instant>,
    client: Addresses,
    /// The id the access log and the error log use for the request; a WebSocket turn keeps
    /// its upgrade's.
    id: String,
    /// For the failed-request file ([`super::error_log`]).
    attempts: std::sync::Mutex<Vec<Attempt>>,
}

/// The connection's peer, and that peer behind the trusted proxies.
#[derive(Debug, Clone, Default)]
struct Addresses {
    peer: String,
    resolved: String,
}

impl Addresses {
    fn new(peer: Option<SocketAddr>, resolved: &str) -> Self {
        Self {
            peer: peer.map(|p| p.ip().to_string()).unwrap_or_default(),
            resolved: resolved.trim().to_owned(),
        }
    }
}

/// The current HTTP request's clock; a default one outside a request.
pub(crate) fn current_clock() -> Arc<Clock> {
    CLOCK.try_with(Clone::clone).unwrap_or_default()
}

impl Default for Clock {
    /// A request that did not arrive over HTTP (a WebSocket turn, an internal call)
    /// counts from now and reports neither body.
    fn default() -> Self {
        Self {
            accepted: Instant::now(),
            body: std::sync::OnceLock::new(),
            response: std::sync::OnceLock::new(),
            client: Addresses::default(),
            id: String::new(),
            attempts: std::sync::Mutex::default(),
        }
    }
}

impl Clock {
    /// Runs a WebSocket turn of the upgrade `self` timed: it counts from now and keeps the
    /// client's addresses.
    pub(crate) async fn turn<F: std::future::Future>(&self, turn: F) -> F::Output {
        let clock = Clock {
            client: self.client.clone(),
            id: self.id.clone(),
            ..Clock::default()
        };
        CLOCK.scope(Arc::new(clock), turn).await
    }

    /// Notes an attempt once it settled, which is before its failure can be answered.
    pub(crate) fn attempted(&self, attempt: Attempt) {
        self.attempts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(attempt);
    }

    /// Takes the attempts noted so far.
    pub(crate) fn attempts(&self) -> Vec<Attempt> {
        std::mem::take(&mut self.attempts.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn request_id(&self) -> &str {
        &self.id
    }

    pub(crate) fn client_ip(&self) -> &str {
        &self.client.peer
    }

    pub(crate) fn resolved_client_ip(&self) -> &str {
        &self.client.resolved
    }

    /// The server accepted the request: its head was read and routing began.
    pub fn accepted(&self) -> Instant {
        self.accepted
    }

    /// The request body was read to its end, and its size as received.
    pub fn body_received(&self) -> Option<(Instant, u64)> {
        self.body.get().copied()
    }

    /// The first response bytes were handed to the connection for the client. A
    /// keep-alive the server sent while waiting counts.
    pub fn response_started(&self) -> Option<Instant> {
        self.response.get().copied()
    }
}

/// An inference request's body, counted as it is read; its end goes to the [`Clock`].
/// Cost: one box per request and an addition per chunk.
struct Received {
    body: Body,
    bytes: u64,
    clock: Option<Arc<Clock>>,
}

impl Received {
    fn finish(&mut self) {
        if let Some(clock) = self.clock.take() {
            let _ = clock.body.set((Instant::now(), self.bytes));
        }
    }
}

impl HttpBody for Received {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        match &result {
            Poll::Ready(Some(Ok(frame))) => {
                self.bytes += frame.data_ref().map_or(0, |data| data.len() as u64);
                if self.body.is_end_stream() {
                    self.finish();
                }
            }
            Poll::Ready(None) => self.finish(),
            _ => {}
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

#[derive(Clone)]
struct Access {
    rt: Arc<Runtime>,
    proxies: TrustedProxies,
}

/// A credential's id in an `/admin/v0` path is its account name, often a mail address: the
/// log shows `***` for it. The decoded id may hold `/`, so all up to a known action, or to
/// the end, is hidden.
fn hide_account(path: String) -> String {
    const COLLECTIONS: [&str; 2] = ["/admin/v0/credentials/", "/admin/v0/credential-sources/"];
    const FIXED: [&str; 2] = ["batch", "imports"];
    const ACTIONS: [&str; 5] = ["/cooldown/reset", "/download", "/models", "/refresh", "/quota/fetch"];
    let found = COLLECTIONS.iter().find_map(|c| Some((c, path.strip_prefix(c)?)));
    match found {
        Some((collection, rest)) if !rest.is_empty() && !FIXED.contains(&rest) => {
            let action = ACTIONS.iter().find(|a| rest.ends_with(*a)).unwrap_or(&"");
            format!("{collection}***{action}")
        }
        _ => path,
    }
}

/// Applies process access logging to the complete API, including management routes.
/// Trusted proxies are captured at startup, not changed by reload (Go gin.Engine).
pub fn router(rt: &Arc<Runtime>, app: axum::Router) -> axum::Router {
    app.layer(axum::middleware::from_fn_with_state(
        Access {
            rt: rt.clone(),
            proxies: TrustedProxies::new(&rt.config().trusted_proxies),
        },
        access_log,
    ))
}

pub(crate) fn is_ai_path(path: &str) -> bool {
    ["/v1", "/v1beta", "/backend-api/codex"]
        .iter()
        .any(|prefix| path == *prefix || path.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('/')))
}

pub(crate) fn is_admin_path(path: &str) -> bool {
    path == "/admin" || is_v0_path(path)
}

/// `/admin/v0`, the part of `/admin` whose version requests and answers name.
pub(crate) fn is_v0_path(path: &str) -> bool {
    is_below(path, "/admin/v0")
}

fn is_below(path: &str, prefix: &str) -> bool {
    path.strip_prefix(prefix)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
}

/// Runs an `/admin` request under its id and sends that id with the answer, and with an
/// answer of `/admin` itself or of `/admin/v0` the version of the API.
async fn admin_turn(id: String, request: Request, next: Next) -> Response {
    let header = HeaderValue::try_from(id.as_str()).expect("a UUID");
    let path = request.uri().path();
    let versioned = path == "/admin" || is_v0_path(path);
    let mut response = ADMIN_REQUEST_ID.scope(id, next.run(request)).await;
    response.headers_mut().insert("x-request-id", header);
    if versioned {
        let version = HeaderValue::from_static(API_VERSION);
        response.headers_mut().insert(API_VERSION_HEADER, version);
    }
    response
}

async fn access_log(State(state): State<Access>, mut request: Request, next: Next) -> Response {
    let start = Instant::now();
    let path = hide_account(crate::http::percent_decode(request.uri().path()));
    let method = request.method().to_string();
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|p| p.0);
    let client = state.proxies.client_ip(peer, |name| {
        request.headers().get_all(name).iter().map(HeaderValue::as_bytes)
    });
    let inference = is_ai_path(&path);
    // The router matches the path as sent, so an encoded spelling is not an admin path.
    let admin = is_admin_path(request.uri().path());
    let id = (inference || admin).then(crate::inference::dispatch::request_id);
    let context_id = id.clone().unwrap_or_default();
    let messages = crate::http::errors::anthropic_body_path(request.uri().path());
    let id = id.unwrap_or_else(|| "--------".to_owned());
    if inference {
        request.extensions_mut().insert(RequestId(id.clone()));
        super::capture::dispatcher::Snapshot::insert(&state.rt, &id, &mut request);
    }
    let health = path == "/healthz" && matches!(method.as_str(), "GET" | "HEAD");
    let addresses = Addresses::new(peer, &client);
    let mut log = AccessGuard(Some(AccessLine {
        start,
        status: 200,
        client,
        method,
        // The query stays out: it can hold a key, and the formatter hides a word with a `?`
        // whole, path included. A resource id in the path can be a refused secret.
        path: ck_config::sensitive::masked(path),
        id,
        health,
    }));
    let clock = inference.then(|| {
        Arc::new(Clock {
            accepted: start,
            client: addresses,
            id: context_id.clone(),
            ..Clock::default()
        })
    });
    let mut response = match &clock {
        Some(clock) => {
            let request = request.map(|body| {
                Body::new(Received {
                    body,
                    bytes: 0,
                    clock: Some(clock.clone()),
                })
            });
            REQUEST_ID
                .scope(context_id, CLOCK.scope(clock.clone(), next.run(request)))
                .await
        }
        None if admin => admin_turn(context_id, request, next).await,
        None => REQUEST_ID.scope(context_id, next.run(request)).await,
    };
    if let Some(clock) = &clock {
        name_anthropic(&mut response, messages, &clock.id);
    }
    let status = response.status().as_u16();
    if health && (200..300).contains(&status) {
        log.0 = None;
        return response;
    }
    if let Some(line) = &mut log.0 {
        line.status = status;
    }
    let observation = super::capture::dispatcher::Exchange::take_response(&mut response);
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        Body::new(AccessBody {
            body,
            log,
            clock,
            observation,
        }),
    )
}

/// An upstream can send several IDs. Only the one in our access log identifies this request.
fn name_anthropic(response: &mut Response, messages: bool, id: &str) {
    if response.status().is_success() && (messages || response.extensions().get::<AnthropicAnswer>().is_some()) {
        response
            .headers_mut()
            .insert("request-id", HeaderValue::try_from(id).expect("a UUID"));
    }
}

struct AccessLine {
    start: Instant,
    status: u16,
    client: String,
    method: String,
    path: String,
    id: String,
    health: bool,
}

impl AccessLine {
    fn emit(self) {
        if self.health && (200..300).contains(&self.status) {
            return;
        }
        let line = access_line(
            self.status,
            self.start.elapsed(),
            &self.client,
            &self.method,
            &self.path,
        );
        match self.status {
            500.. => tracing::error!(request_id = self.id, "{line}"),
            400.. => tracing::warn!(request_id = self.id, "{line}"),
            _ => tracing::info!(request_id = self.id, "{line}"),
        }
    }
}

/// Go truncates milliseconds through one minute, whole seconds above it.
fn access_line(status: u16, latency: Duration, client: &str, method: &str, path: &str) -> String {
    let latency = if latency >= Duration::from_secs(60) {
        let seconds = latency.as_secs();
        let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
        if hours > 0 {
            format!("{hours}h{minutes}m{seconds}s")
        } else {
            format!("{minutes}m{seconds}s")
        }
    } else {
        let millis = latency.as_millis();
        if millis == 0 {
            "0s".to_owned()
        } else if millis < 1000 {
            format!("{millis}ms")
        } else {
            let fraction = format!("{:03}", millis % 1000);
            if millis.is_multiple_of(1000) {
                format!("{}s", millis / 1000)
            } else {
                format!("{}.{}s", millis / 1000, fraction.trim_end_matches('0'))
            }
        }
    };
    // Go v8.0.35 (`4337f1f0`) quotes the path with `%q`, so a decoded line break cannot
    // forge a second entry.
    let path = ck_config::gostr::quote(path);
    format!("{status:3} | {latency:>13} | {client:>15} | {method:<7} {path}")
}

struct AccessBody {
    observation: Option<Arc<super::capture::dispatcher::Exchange>>,
    body: Body,
    log: AccessGuard,
    /// An inference request's clock, until its first response bytes go out.
    clock: Option<Arc<Clock>>,
}

struct AccessGuard(Option<AccessLine>);

impl AccessGuard {
    fn finish(&mut self) {
        if let Some(log) = self.0.take() {
            log.emit();
        }
    }
}

impl Drop for AccessGuard {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Drop for AccessBody {
    fn drop(&mut self) {
        if let Some(obs) = self.observation.take() {
            obs.delivery(super::capture::projection::Delivery::Drop);
        }
    }
}

impl HttpBody for AccessBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Self::Data>, Self::Error>>> {
        let result = Pin::new(&mut self.body).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &result
            && frame.data_ref().is_some_and(|data| !data.is_empty())
            && let Some(clock) = self.clock.take()
        {
            let _ = clock.response.set(Instant::now());
        }
        let eof = matches!(result, Poll::Ready(None))
            || (matches!(result, Poll::Ready(Some(Ok(_))))
                && self
                    .observation
                    .as_ref()
                    .is_some_and(|obs| obs.recognizes_final_http_frame())
                && self.body.is_end_stream());
        let error = matches!(result, Poll::Ready(Some(Err(_))));
        if (eof || error)
            && let Some(obs) = self.observation.take()
        {
            use super::capture::projection::Delivery;
            obs.delivery(if error { Delivery::Error } else { Delivery::Eof });
        }
        if matches!(result, Poll::Ready(None | Some(Err(_)))) {
            self.log.finish();
        }
        result
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests;
