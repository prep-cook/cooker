//! Realtime and Live: OpenAI Realtime over the ChatGPT/Codex OAuth upstream
//! (internal/client/codex/live, realtime middleware in internal/api/server_middleware.go).
//!
//! - `POST /v1/live`, `/v1/realtime`, `/v1/realtime/calls`: WebRTC SDP negotiation with the
//!   Codex realtime calls endpoint ([`http::call`]). A successful call is remembered
//!   for an hour with its credential, so the sideband and hangup reuse it ([`calls`]).
//! - `GET /v1/live/{id}`, `/v1/realtime/calls/{id}`, `/v1/realtime?call_id=`: the call's
//!   sideband WebSocket; `GET /v1/realtime` without a call: a standard Realtime
//!   WebSocket ([`socket`]).
//! - `POST /v1/realtime/client_secrets` and the legacy `/v1/realtime/sessions`: local
//!   ephemeral keys (`ek_...`) scoped to one session config ([`secrets`]).
//! - Hangup is forwarded; transcription, translation and SIP control are 501 stubs.
//!
//! Three access modes, as Go registers them: `/v1/live*` sits in the ordinary `/v1`
//! group (plain `{"error": msg}`), realtime call and sideband routes also accept
//! ephemeral keys, and the rest take configured keys only with OpenAI-style errors.
//!
//! Accepted calls and pinned hangups publish structural HTTP observations. Direct WebSockets and call data
//! channels account for usage; a call's duplicate sideband does not.

use crate::observability::capture::dispatcher::realtime::OfferRoute;

mod calls;
#[cfg(test)]
mod capture_tests;
#[cfg(feature = "media-relay")]
mod dialer;
mod hangup;
mod http;
mod lifecycle;
#[cfg(feature = "media-relay")]
mod media;
#[cfg(test)]
mod quota_tests;
mod relay;
mod secrets;
mod session;
mod socket;
#[cfg(feature = "media-relay")]
mod tunnel;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ck_provider::credential::Credential;

use ck_data_control::{
    KeyRecord, Refused, RequestContext,
    select::{AcquireError, Candidate, RouteMatch, Routed, SessionKeys},
};
use ck_provider::candidate::ProviderCandidate;
use sha2::{Digest, Sha256};

use crate::flow::Lease;
use crate::runtime::{config_publication::RoutingSnapshot, state::Runtime};

/// Realtime state shared by every route: remembered calls, ephemeral keys, the client socket
/// settings read at startup and the open sockets per key.
pub(crate) struct Live {
    calls: Arc<calls::Calls>,
    secrets: secrets::Secrets,
    relays: relay::Relays,
    settings: ck_config::Realtime,
    sockets: Arc<Sockets>,
}

impl Default for Live {
    fn default() -> Self {
        Self::new(ck_config::Realtime::default())
    }
}

impl Live {
    fn new(settings: ck_config::Realtime) -> Self {
        Self {
            calls: calls::Calls::new(),
            secrets: secrets::Secrets::default(),
            relays: relay::Relays::default(),
            settings,
            sockets: Arc::new(Sockets {
                limit: settings.max_sockets_per_key,
                open: Default::default(),
            }),
        }
    }
}

/// Open realtime sockets per client key, against `realtime.max-sockets-per-key`.
struct Sockets {
    /// 0 is no limit.
    limit: u32,
    open: std::sync::Mutex<std::collections::HashMap<String, u32>>,
}

/// One open socket of a key; dropping it frees its place.
struct Slot(Arc<Sockets>, String);

impl Sockets {
    /// A place for one more socket of `key`; `None` past the limit.
    fn take(self: &Arc<Self>, key: &str) -> Option<Slot> {
        if self.limit == 0 {
            return Some(Slot(self.clone(), String::new()));
        }
        let mut open = self.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = open.entry(key.to_owned()).or_default();
        if *count >= self.limit {
            return None;
        }
        *count += 1;
        Some(Slot(self.clone(), key.to_owned()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if self.0.limit == 0 {
            return;
        }
        let mut open = self.0.open.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = open.get_mut(&self.1) {
            *count -= 1;
            if *count == 0 {
                open.remove(&self.1);
            }
        }
    }
}

impl Drop for Live {
    /// Go `Handler.Close` on server shutdown.
    fn drop(&mut self) {
        self.calls.close_all("server_stopped");
    }
}

pub fn routes(rt: &Arc<Runtime>) -> Router<Arc<Runtime>> {
    // Deploy-only: read once when the routes are built.
    #[cfg_attr(not(any(test, feature = "testing")), allow(unused_mut))]
    let mut live = Live::new(rt.config().realtime());
    #[cfg(any(test, feature = "testing"))]
    if rt.realtime_fixture.as_ref().is_some_and(|fixture| fixture.passthrough) {
        live.relays.fixed = Some(Arc::new(relay::PassThrough));
    }
    routes_with(rt, Arc::new(live))
}

fn routes_with(rt: &Arc<Runtime>, live: Arc<Live>) -> Router<Arc<Runtime>> {
    let auth =
        |mode, pin_relay| middleware::from_fn_with_state((rt.clone(), live.clone(), mode, pin_relay), authenticate);
    let live_auth = |mode, pin_relay| {
        tower::ServiceBuilder::new()
            .layer(auth(mode, pin_relay))
            .layer(middleware::from_fn(socket::normalize_upgrade))
    };
    let offer = |route, mode| {
        post(http::call)
            .layer(axum::Extension(route))
            .layer(live_auth(mode, true))
    };
    let ordinary = Router::new()
        .route("/v1/live", offer(OfferRoute::Live, Mode::Ordinary))
        .route(
            "/v1/live/{call_id}",
            get(socket::live_sideband).layer(live_auth(Mode::Ordinary, false)),
        );
    let realtime = Router::new()
        .route(
            "/v1/realtime",
            get(socket::realtime)
                .layer(live_auth(Mode::Realtime, false))
                .merge(post(http::call).layer(live_auth(Mode::Realtime, true))),
        )
        .route("/v1/realtime/calls", offer(OfferRoute::RealtimeCalls, Mode::Realtime))
        .route(
            "/v1/realtime/calls/{call_id}",
            get(socket::calls_sideband).layer(live_auth(Mode::Realtime, false)),
        )
        .route(
            "/v1/realtime/translations",
            get(http::translation)
                .post(http::translation)
                .layer(live_auth(Mode::Realtime, false)),
        );
    let standard = Router::new()
        .route("/v1/realtime/client_secrets", post(secrets::create))
        .route("/v1/realtime/sessions", post(secrets::legacy))
        .route("/v1/realtime/transcription_sessions", post(http::transcription))
        .route("/v1/realtime/translations/client_secrets", post(http::translation))
        .route("/v1/realtime/calls/{call_id}/hangup", post(hangup::hangup))
        .route("/v1/realtime/calls/{call_id}/accept", post(http::sip))
        .route("/v1/realtime/calls/{call_id}/reject", post(http::sip))
        .route("/v1/realtime/calls/{call_id}/refer", post(http::sip))
        .route_layer(auth(Mode::Standard, false));
    ordinary.merge(realtime).merge(standard).layer(axum::Extension(live))
}

/// Which Go middleware guards a route.
#[derive(Clone, Copy)]
enum Mode {
    /// `AuthMiddleware`: configured keys, `{"error": msg}`.
    Ordinary,
    /// `realtimeStandardAuthMiddleware`: configured keys, OpenAI error envelope.
    Standard,
    /// `realtimeAuthMiddleware`: ephemeral `ek_` keys, else as `Standard`.
    Realtime,
}

/// Who called (Go `userApiKey` / `accessProvider`, plus the ephemeral key's grant).
#[derive(Clone)]
pub(crate) struct Principal {
    /// The client key's id, the `sess_` identity of an ephemeral key made under open access, or
    /// nothing for an anonymous caller.
    key: String,
    provider: String,
    secret: Option<Arc<secrets::Grant>>,
    request: Arc<RequestContext>,
    routing: RoutingSnapshot,
    clock: Arc<crate::observability::api::Clock>,
}

fn key_fingerprint(key: &str) -> String {
    if key.is_empty() {
        String::new()
    } else {
        format!("{:x}", Sha256::digest(key.as_bytes()))
    }
}

impl Principal {
    fn facts(
        &self,
        headers: &HeaderMap,
        method: axum::http::Method,
        endpoint: &str,
        model: &str,
        selection: (&'static str, String),
    ) -> session::Facts {
        session::Facts {
            clock: self.clock.clone(),
            request: self.request.clone(),
            caller: ck_provider::exec::Caller {
                principal: self.key.clone(),
                provider: self.provider.clone(),
                source: "authorization",
            },
            method,
            endpoint: endpoint.to_owned(),
            model: model.to_owned(),
            selection,
            headers: headers
                .iter()
                .filter(|(name, _)| *name == header::USER_AGENT || *name == "x-forwarded-for")
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        }
    }

    /// `liveSelectionHeaders`: a local ephemeral key never reaches session affinity.
    fn selection_headers(&self, headers: &HeaderMap) -> HeaderMap {
        let mut headers = headers.clone();
        if self.secret.is_some() {
            headers.remove(header::AUTHORIZATION);
            headers.remove(header::PROXY_AUTHORIZATION);
        }
        headers
    }
}

#[derive(Clone)]
struct CallRelay(relay::CurrentRelay);

async fn authenticate(
    State((rt, live, mode, pin_relay)): State<(Arc<Runtime>, Arc<Live>, Mode, bool)>,
    mut req: Request,
    next: Next,
) -> Response {
    let principal = {
        // Resolve the relay before another config can publish. Once a request waits
        // for its body, it may use its handle but may not reconfigure the shared limit.
        let _commit = rt
            .config_commit
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let principal = match admit(&rt, &live, mode, &req) {
            Ok(principal) => principal,
            Err(response) => return *response,
        };
        if pin_relay {
            req.extensions_mut()
                .insert(CallRelay(live.relays.current(principal.routing.view.config())));
        }
        principal
    };
    req.extensions_mut().insert(principal);
    next.run(req).await
}

fn admit(rt: &Runtime, live: &Live, mode: Mode, req: &Request) -> Result<Principal, Box<Response>> {
    let authorization = req
        .headers()
        .get(header::AUTHORIZATION)
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .unwrap_or_default();
    let token = ck_provider::codex_live::bearer_token(&authorization);
    let invalid_secret = || {
        Box::new(realtime_error(
            401,
            "Realtime client secret is invalid or expired",
            "invalid_request_error",
            "invalid_realtime_client_secret",
        ))
    };
    let refused = |message: &'static str| {
        Box::new(if matches!(mode, Mode::Ordinary) {
            crate::http::respond::gin_json(401, crate::http::gojson::Obj::new().str("error", message).finish())
        } else {
            realtime_error(401, message, "authentication_error", "invalid_api_key")
        })
    };
    let routing = rt.routing_snapshot();
    let view = &routing.view;
    // Ephemeral keys too: one made under open access names no client key.
    let peer = crate::net::access::peer(req.extensions());
    crate::net::access::accept_peer(view.config(), peer).map_err(refused)?;
    let (key, provider, record) = if matches!(mode, Mode::Realtime) && token.starts_with(secrets::PREFIX) {
        let grant = live.secrets.authenticate(token).ok_or_else(invalid_secret)?;
        let record = if grant.issuer_key.is_empty() {
            (!view.requires_key()).then_some(KeyRecord::Open)
        } else {
            let mut keys = view.config().client_keys.iter();
            keys.find(|key| key.id == grant.issuer_key && key_fingerprint(&key.key) == grant.issuer_value)
                .filter(|key| ck_data_control::denied(key, chrono::Utc::now()).is_none())
                .map(|key| KeyRecord::Key(&key.id))
        };
        let request = admit_record(rt, record.ok_or_else(invalid_secret)?)?;
        let key = record.and_then(KeyRecord::id).unwrap_or(&grant.principal).to_owned();
        let provider = if grant.issuer_provider.is_empty() {
            "realtime-client-secret".into()
        } else {
            grant.issuer_provider.clone()
        };
        return Ok(Principal {
            key,
            provider,
            secret: Some(grant),
            request,
            routing,
            clock: crate::observability::api::current_clock(),
        });
    } else {
        let caller = crate::net::access::client_caller(view, req.headers(), req.uri().query().unwrap_or_default())
            .map_err(refused)?;
        let record = view
            .resolve(caller.principal.as_bytes())
            .map_err(|denied| refused(crate::net::access::refusal(denied)))?;
        (record.id().unwrap_or_default().to_owned(), caller.provider, record)
    };
    Ok(Principal {
        key,
        provider,
        secret: None,
        request: admit_record(rt, record)?,
        routing,
        clock: crate::observability::api::current_clock(),
    })
}

fn admit_record(rt: &Runtime, record: KeyRecord<'_>) -> Result<Arc<RequestContext>, Box<Response>> {
    rt.control.admit(record).map(Arc::new).map_err(|error| {
        Box::new(match error {
            Refused::Busy(_) => crate::inference::errors::busy(),
            Refused::Quota { reason, .. } => crate::inference::errors::quota(reason),
        })
    })
}

/// `writeRealtimeError`: gin.H marshals with sorted keys.
fn realtime_error(status: u16, message: &str, kind: &str, code: &str) -> Response {
    let detail = crate::http::gojson::Obj::new()
        .str("code", code)
        .str("message", message)
        .raw("param", "null")
        .str("type", kind)
        .finish();
    crate::http::respond::gin_json(status, crate::http::gojson::Obj::new().raw("error", &detail).finish())
}

/// `writeLiveError`: the OpenAI envelope under `/v1/realtime`, else `{"error": msg}`.
fn live_error(realtime: bool, status: u16, message: &str) -> Response {
    if !realtime {
        return crate::http::respond::gin_json(status, crate::http::gojson::Obj::new().str("error", message).finish());
    }
    let kind = match status {
        401 => "authentication_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    realtime_error(status, message, kind, "realtime_request_failed")
}

/// gin's recovery after a Go panic: 500 with no body.
fn panic_response() -> Response {
    StatusCode::INTERNAL_SERVER_ERROR.into_response()
}

/// A failed credential selection (`writeSelectionError`): status, Go's error text and
/// the scheduler's `Retry-After`.
struct Rejection {
    status: u16,
    text: String,
    /// Seconds, from the scheduler error (`auth.SafeResponseHeaders`).
    retry_after: Option<u64>,
}

impl Rejection {
    fn render(self, realtime: bool) -> Response {
        let mut response = live_error(realtime, self.status, &self.text);
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

/// `selectOAuth`: `SelectAuthByKind(codex, "", oauth)`, optionally pinned to one
/// credential (`PinnedAuthMetadataKey`). Session affinity follows the request's session
/// identity. The lease records no outcome (Go marks none for live traffic).
fn select_oauth(
    rt: &Arc<Runtime>,
    principal: &Principal,
    pinned: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    execution_session: Option<&str>,
) -> Result<Lease, Rejection> {
    let snapshot = &principal.routing;
    let (primary, parent, fork) = session_hierarchy(headers, body, execution_session);
    let bound = |s: String| (!s.is_empty()).then(|| ck_provider::session::bound_session_identity(&s));
    let routed = Arc::new(Routed {
        routing: Arc::new(snapshot.view.config().routing().clone()),
        // Go selects by OAuth kind without constraining the model.
        route: RouteMatch {
            providers: vec!["codex".into()],
            ..RouteMatch::default()
        },
        session: SessionKeys {
            caller: ck_provider::session::caller_scope(&principal.key),
            subagent: ck_provider::session::is_subagent_session(&primary, &parent),
            session: bound(primary),
            parent: bound(parent),
            fork,
        },
        lcp: None,
    });
    let candidates: Vec<_> = snapshot
        .credentials
        .iter()
        .filter(|c| c.provider == "codex" && ck_provider::registry::dynamic::auth_kind(c) == Some("oauth"))
        .filter(|c| pinned.is_none_or(|id| id == c.id))
        .map(|c| {
            let windows = rt.executors.windows(c);
            Arc::new(ProviderCandidate::new(
                c.clone(),
                &snapshot.rules,
                "",
                String::new(),
                windows,
            ))
        })
        .collect();
    let refs: Vec<&dyn Candidate> = candidates.iter().map(|c| &**c as &dyn Candidate).collect();
    let picked = rt
        .control
        .selector()
        .pick(routed.selection(&[]), &refs, std::time::Instant::now())
        .map_err(selection_error)?;
    let candidate = candidates[picked.index].clone();
    let lease = Lease::live_hold(rt.control.clone(), rt.store.clone(), routed, candidate, picked);
    if !rt.store.can_dispatch(lease.credential()) {
        return Err(Rejection {
            status: 503,
            text: "auth_not_found: no auth available".into(),
            retry_after: None,
        });
    }
    Ok(lease)
}

fn selection_error(error: AcquireError) -> Rejection {
    match error {
        AcquireError::Unavailable { retry_after: None, .. } => Rejection {
            status: 503,
            text: "auth_not_found: no auth available".into(),
            retry_after: None,
        },
        AcquireError::Unavailable {
            retry_after: Some(wait),
            cause,
        } => {
            // `authUnavailableError`: the earliest retry and the last upstream error.
            let mut text = "auth_unavailable: no auth available".to_owned();
            if let Some(summary) = cause
                .as_deref()
                .map(crate::inference::dispatch::upstream_summary)
                .filter(|s| !s.is_empty() && !text.contains(s.as_str()))
            {
                text.push_str(&format!(" (last upstream error: {summary})"));
            }
            let failure = crate::inference::dispatch::Failure::Unavailable {
                code: "auth_unavailable",
                providers: vec!["codex".into()],
                model: String::new(),
                cause: None,
                retry_after: Some(wait),
            };
            Rejection {
                status: 503,
                text,
                retry_after: failure.retry_after(),
            }
        }
        AcquireError::Cooldown { wait, cause } => {
            let failure = crate::inference::dispatch::Failure::Cooldown {
                model: String::new(),
                provider: "codex".into(),
                wait,
                cause,
            };
            Rejection {
                status: 429,
                text: failure.text(),
                retry_after: failure.retry_after(),
            }
        }
    }
}

/// The request's session and its parent (`EnrichContextWithSessionHierarchy`): the
/// explicit identity when there is one, else the derived one; plus the fork flag.
fn session_hierarchy(headers: &HeaderMap, body: &[u8], execution_session: Option<&str>) -> (String, String, bool) {
    let meta = ck_provider::session::Meta {
        execution_session,
        derived: None,
    };
    let (primary, parent, fork) = ck_provider::session::explicit_session_ids(headers, body, &meta);
    if !primary.is_empty() {
        return (primary, parent, fork);
    }
    let (primary, parent) = ck_provider::session::session_ids(headers, body, &meta);
    (primary, parent, fork)
}

/// The session a call remembers.
fn session_id(headers: &HeaderMap, body: &[u8]) -> String {
    session_hierarchy(headers, body, None).0
}

/// `$CPA-SESSION-ID` for custom headers: the call's stored session, else the request's.
fn header_session(headers: &HeaderMap, body: &[u8], execution_session: Option<&str>, stored: &str) -> Option<String> {
    if !stored.is_empty() {
        return ck_provider::session::cpa_session_id(Some(stored));
    }
    let meta = ck_provider::session::Meta {
        execution_session,
        derived: None,
    };
    ck_provider::session::cpa_session_id(Some(&ck_provider::session::extract_session_id(headers, body, &meta)))
}

/// Go's `X-Ck-Trace-Id`, stamped when the credential is selected
/// (`logging.SetGinCPATraceID`): the time, the auth index and the request ID.
pub(crate) fn trace(credential: &Credential) -> Option<HeaderValue> {
    let index = ck_provider::credentials::auth_index(credential);
    if index.is_empty() {
        return None;
    }
    let request = crate::observability::api::current_request_id()
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string()[..8].to_owned());
    let stamp = chrono::Local::now().format("%Y%m%d%H%M%S");
    HeaderValue::from_str(&format!("{stamp}-{index}-{request}")).ok()
}

/// Adds the trace header to a response sent after the selection.
fn with_trace(mut response: Response, trace: &Option<HeaderValue>) -> Response {
    if let Some(value) = trace {
        response.headers_mut().insert("x-ck-trace-id", value.clone());
    }
    response
}
