// Source: prep-cook/cooker 546ca49d crates/ck-server/src/observability/api.rs (all but
// `hide_key` and `current_clock`, whose callers are request capture and the dispatch `Trace`,
// lane L3b). Changed: paths only (the trusted
// proxies from ck-config, `percent_decode` from `crate::http`, Go quoting from ck-config's
// `gostr`, the masked query from ck-provider's `redact`); the tests build their runtime with
// `crate::testing::runtime`, the identity check reads the task-local request ID directly (the
// dispatch `Trace` comes with request capture), and
// `real_dispatch_header_access_and_usage_share_identity` moves with the trace header, request
// capture and the usage queue (lane L3b).
//! HTTP access logging, following internal/logging/gin_logger.go (v8.0.35).

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::body::{Body, HttpBody};
use axum::extract::{ConnectInfo, Request, State};
use axum::middleware::Next;
use axum::response::Response;
use ck_config::TrustedProxies;

use crate::Runtime;

/// Go keeps the full UUID in request context; only filenames and log lines shorten it.
#[derive(Clone)]
pub struct RequestId(pub String);

tokio::task_local! {
    static REQUEST_ID: String;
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
}

impl Default for Clock {
    /// A request that did not arrive over HTTP (a WebSocket turn, an internal call)
    /// counts from now and reports neither body.
    fn default() -> Self {
        Self {
            accepted: Instant::now(),
            body: std::sync::OnceLock::new(),
            response: std::sync::OnceLock::new(),
        }
    }
}

impl Clock {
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
    ["/v1", "/v1beta", "/openai/v1", "/backend-api/codex"]
        .iter()
        .any(|prefix| path == *prefix || path.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('/')))
}

async fn access_log(State(state): State<Access>, mut request: Request, next: Next) -> Response {
    let start = Instant::now();
    let path = crate::http::percent_decode(request.uri().path());
    let query = logged_query(&path, request.uri().query().unwrap_or_default());
    let method = request.method().to_string();
    let peer = request.extensions().get::<ConnectInfo<SocketAddr>>().map(|p| p.0);
    let client = state
        .proxies
        .client_ip(peer, |name| request.headers().get(name).map(|v| v.as_bytes()));
    let inference = is_ai_path(&path);
    let id = if inference {
        let id = crate::inference::dispatch::request_id();
        request.extensions_mut().insert(RequestId(id.clone()));
        id
    } else {
        "--------".to_owned()
    };
    if inference {
        super::capture::dispatcher::Snapshot::insert(&state.rt, &id, &mut request);
    }
    let context_id = if id == "--------" { String::new() } else { id.clone() };
    let health = path == "/healthz" && matches!(method.as_str(), "GET" | "HEAD");
    let path = if query.is_empty() {
        path
    } else {
        format!("{path}?{query}")
    };
    let mut log = AccessGuard(Some(AccessLine {
        start,
        status: 200,
        client,
        method,
        path,
        id,
        health,
    }));
    let clock = inference.then(|| {
        Arc::new(Clock {
            accepted: start,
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
        None => REQUEST_ID.scope(context_id, next.run(request)).await,
    };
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

/// The query an access line shows: every value masked ([`ck_provider::redact::query`], owner
/// ruling Q18), where Go masks only sensitive names. Go v8.0.35 `d50a1995`: a v8 OAuth
/// query carries the callback state, code and issued client ID, so none of it is logged.
fn logged_query(path: &str, raw: &str) -> String {
    if path.starts_with("/v8/management/oauth/") {
        return String::new();
    }
    ck_provider::redact::query(raw)
}

#[cfg(test)]
mod tests;
