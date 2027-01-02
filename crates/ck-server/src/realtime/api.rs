//! Realtime and Live: Codex calls and sockets, and Grok voice sockets.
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
//! Local HTTP refusals use OpenAI errors. Only realtime call, socket and translation routes
//! accept ephemeral keys in addition to configured keys.
//!
//! Accepted calls and pinned hangups publish structural HTTP observations. Direct WebSockets and call data
//! channels account for usage; a call's duplicate sideband does not.

use crate::observability::capture::dispatcher::realtime::OfferRoute;

mod calls;
#[cfg(test)]
mod capture_tests;
mod client_key;
#[cfg(feature = "media-relay")]
mod dialer;
#[cfg(test)]
mod full_store_tests;
mod hangup;
mod http;
mod lifecycle;
#[cfg(feature = "media-relay")]
mod media;
mod policy;
#[cfg(test)]
mod policy_tests;
mod provider;
#[cfg(test)]
mod quota_tests;
mod relay;
mod secrets;
mod session;
mod socket;
#[cfg(feature = "media-relay")]
mod tunnel;
mod vad;

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use ck_provider::credential::Credential;
use ck_quota::upstream::HoldReason;

use ck_data_control::{
    KeyRecord, RequestContext,
    select::{AcquireError, Candidate, Routed, SessionKeys},
};

pub(crate) use policy::can_select_live;
use provider::LiveModel;

use crate::flow::Lease;
use crate::inference::{dispatch::Failure, errors};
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
        .route("/v1/live", offer(OfferRoute::Live, Mode::Standard))
        .route(
            "/v1/live/{call_id}",
            get(socket::live_sideband).layer(live_auth(Mode::Standard, false)),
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

#[derive(Clone, Copy)]
enum Mode {
    Standard,
    /// Also accepts ephemeral client secrets.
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
    /// The client key behind `key`: the caller's own, or the one that issued its ephemeral key.
    issuer: client_key::Issuer,
    request: Arc<RequestContext>,
    routing: RoutingSnapshot,
    clock: Arc<crate::observability::api::Clock>,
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
            models: self.models().map(<[String]>::to_vec),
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

    /// The meter belongs to the session, not the transport.
    fn meter(&self, rt: &Arc<Runtime>, credential: &Arc<Credential>, model: &str) -> Arc<session::Meter> {
        session::Meter::new(rt, self.issuer.clone(), self.request.clone(), credential.clone(), model)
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
        Box::new(crate::http::errors::openai(
            401,
            "Realtime client secret is invalid or expired",
            "invalid_request_error",
            None,
            Some("invalid_realtime_client_secret"),
        ))
    };
    let refused = |message: &'static str| Box::new(realtime_error(401, message, "invalid_api_key"));
    let routing = rt.routing_snapshot();
    let view = &routing.view;
    // Ephemeral keys too: one made under open access names no client key.
    let peer = crate::net::access::peer(req.extensions());
    crate::net::access::accept_peer(view.config(), peer).map_err(refused)?;
    let (key, provider, issuer, record) = if matches!(mode, Mode::Realtime) && token.starts_with(secrets::PREFIX) {
        let grant = live.secrets.authenticate(token).ok_or_else(invalid_secret)?;
        let issuer = client_key::Issuer {
            id: grant.issuer_key.clone(),
            value: grant.issuer_value.clone(),
        };
        let record = issuer.record(view.config());
        let request = policy::admit_record(rt, record.ok_or_else(invalid_secret)?, req)?;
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
            issuer,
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
        let issuer = record.id().map(|id| client_key::Issuer {
            id: id.to_owned(),
            value: client_key::fingerprint(&caller.principal),
        });
        let issuer = issuer.unwrap_or_default();
        (issuer.id.clone(), caller.provider, issuer, record)
    };
    Ok(Principal {
        key,
        provider,
        secret: None,
        issuer,
        request: policy::admit_record(rt, record, req)?,
        routing,
        clock: crate::observability::api::current_clock(),
    })
}

fn realtime_error(status: u16, message: &str, code: &str) -> Response {
    let kind = match status {
        403 => "permission_error",
        429 => "rate_limit_error",
        _ if matches!(
            code,
            "realtime_upstream_unavailable" | "realtime_websocket_upstream_unavailable"
        ) =>
        {
            "api_error"
        }
        401 => "authentication_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    };
    crate::http::errors::openai(status, message, kind, None, Some(code))
}

fn live_error(status: u16, message: &str) -> Response {
    realtime_error(status, message, "realtime_request_failed")
}

/// A failed credential selection or live routing check.
enum Rejection {
    Held {
        reason: HoldReason,
        cause: String,
    },
    Live {
        status: u16,
        text: String,
        retry_after: Option<u64>,
    },
}

impl Rejection {
    fn render(self) -> Response {
        let (status, text, retry_after) = match self {
            Self::Held { reason, cause } => return errors::openai(&Failure::Held { reason, cause }),
            Self::Live {
                status,
                text,
                retry_after,
            } => (status, text, retry_after),
        };
        let mut response = live_error(status, &text);
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

/// A sideband or hangup pins the call's credential. A live lease records no outcome.
fn select_oauth(
    rt: &Arc<Runtime>,
    principal: &Principal,
    pinned: Option<&str>,
    model: &LiveModel<'_>,
    headers: &HeaderMap,
    body: &[u8],
    execution_session: Option<&str>,
) -> Result<Lease, Rejection> {
    let snapshot = &principal.routing;
    let (primary, parent, fork) = session_hierarchy(headers, body, execution_session);
    let bound = |s: String| (!s.is_empty()).then(|| ck_provider::session::bound_session_identity(&s));
    let routed = Arc::new(Routed {
        routing: Arc::new(snapshot.view.config().routing.clone()),
        route: model.route(),
        session: SessionKeys {
            caller: ck_provider::session::caller_scope(&principal.key),
            subagent: ck_provider::session::is_subagent_session(&primary, &parent),
            session: bound(primary),
            parent: bound(parent),
            fork,
        },
        lcp: None,
    });
    let mut candidates: Vec<_> = snapshot
        .credentials
        .iter()
        .filter(|c| pinned.is_none_or(|id| id == c.id))
        .filter_map(|c| model.candidate(rt, snapshot, c).map(Arc::new))
        .collect();
    if principal.request.cost_limited()
        && let Some(model) = model.upstream()
    {
        candidates.retain(|c| rt.costs.priced(snapshot.view.config(), &c.credential, model));
        if candidates.is_empty() {
            principal.request.withdraw();
            return Err(Rejection::Live {
                status: 403,
                text: crate::observability::model_prices::NO_PRICE.into(),
                retry_after: None,
            });
        }
    }
    let refs: Vec<&dyn Candidate> = candidates.iter().map(|c| &**c as &dyn Candidate).collect();
    let picked = rt
        .control
        .selector()
        .pick(routed.selection(&[]), &refs, std::time::Instant::now())
        .map_err(|error| selection_error(error, model.provider()))?;
    let candidate = candidates[picked.index].clone();
    let lease = Lease::live_hold(rt.control.clone(), rt.store.clone(), routed, candidate, picked);
    if !rt.store.can_dispatch(lease.credential()) {
        return Err(Rejection::Live {
            status: 503,
            text: "auth_not_found: no auth available".into(),
            retry_after: None,
        });
    }
    Ok(lease)
}

fn selection_error(error: AcquireError, provider: &str) -> Rejection {
    match error {
        AcquireError::Held { reason, cause } => Rejection::Held { reason, cause },
        AcquireError::Unavailable { retry_after: None, .. } => Rejection::Live {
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
            let failure = Failure::Unavailable {
                code: "auth_unavailable",
                providers: vec![provider.into()],
                model: String::new(),
                cause: None,
                retry_after: Some(wait),
            };
            Rejection::Live {
                status: 503,
                text,
                retry_after: failure.retry_after(),
            }
        }
        AcquireError::Cooldown { wait, cause } => {
            let failure = Failure::Cooldown {
                model: String::new(),
                provider: provider.into(),
                wait,
                cause,
            };
            Rejection::Live {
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
    ck_provider::session::session_ids(headers, body, &meta)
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
