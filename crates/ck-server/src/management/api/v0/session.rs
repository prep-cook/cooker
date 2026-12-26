//! `/admin/v0/session`: the dashboard's sign-in, the check of its session, and its sign-out.
//! [`cookies`] holds the sessions and says why each check is there.
//!
//! No precondition applies: a session is the caller's own and no stored resource, a sign-in
//! replaces only the session of the browser that sends it, and a repeated sign-out changes
//! nothing.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderValue, StatusCode, header, request::Parts};
use axum::response::{IntoResponse, Response};
use ck_config::Config;

use super::super::access::{provided_key, version_headers};
use super::super::origin::unlisted_host;
use super::super::session::{self as cookies, cookie_ids};
use super::super::{Management, admin};
use super::{Errors, denied};

/// `{"remember": true, "path": "/..."}` with room to spare.
const BODY_LIMIT: usize = 4096;
const SECRET_CHANGED: &str = "management key changed during sign-in; sign in again";

/// One answer with the version headers every management answer carries.
pub(super) fn answer(mut response: Response) -> Response {
    version_headers(response.headers_mut());
    response
}

pub(super) fn signed(cookie: HeaderValue) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::SET_COOKIE, cookie);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    answer(response)
}

pub(super) struct Caller {
    pub(super) ip: String,
    pub(super) local: bool,
    pub(super) trusted_proxy: bool,
}

pub(super) fn caller(state: &Management, parts: &Parts) -> Caller {
    let peer = parts.extensions.get::<ConnectInfo<std::net::SocketAddr>>().map(|c| c.0);
    let ip = state.access.client_ip(peer, &parts.headers);
    Caller {
        local: ip == "127.0.0.1" || ip == "::1",
        ip,
        trusted_proxy: state.access.trusts(peer),
    }
}

/// Ends the session this browser holds, if any, and returns the path of its cookie.
pub(super) fn end(state: &Management, parts: &Parts) -> Option<String> {
    state.access.sessions.revoke(&cookie_ids(&parts.headers))
}

/// The answer to a sign-in whose credential was accepted under `cfg`: a new session and its
/// cookie, in place of the session this browser held. 409 without a cookie when the management
/// key in force now is not the one in `cfg`.
fn open(state: &Management, cfg: &Config, parts: &Parts, from: &Caller, lifetime: Duration, path: &str) -> Response {
    end(state, parts);
    let Some(id) = state
        .access
        .sessions
        .issue(cfg, lifetime, path.to_owned(), Instant::now())
    else {
        return answer(admin::error(state, 409, "key_changed", SECRET_CHANGED));
    };
    let secure = cookies::https(parts, from.trusted_proxy);
    signed(cookies::set_cookie(&id, path, lifetime, secure))
}

/// Why a request that only the dashboard's own script may send is refused: a host name that is
/// not listed, another origin, or no dashboard header.
fn not_the_dashboard(cfg: &Config, parts: &Parts, from: &Caller) -> Option<&'static str> {
    unlisted_host(cfg, &parts.headers, &parts.uri, from.trusted_proxy)
        .or_else(|| cookies::refusal(&parts.headers, &parts.uri, from.trusted_proxy))
}

/// How long the session of a sign-in lasts, and where the browser sends its cookie.
#[derive(serde::Deserialize, Default, utoipa::ToSchema)]
#[serde(default)]
pub(crate) struct SignIn {
    /// Keep the session for 30 days instead of 7.
    remember: bool,
    /// `Path` of the cookie: the directory the dashboard is served from, such as `/router/`.
    /// Absolute, at most 256 visible ASCII characters, without `;`. `/` when left out.
    // The cookie itself goes to `/admin/v0` below it: [`cookies::cookie_path`].
    path: Option<String>,
}

impl SignIn {
    /// The lifetime of the session and the path of its cookie; none for a path no cookie can have.
    pub(super) fn terms(self) -> Option<(Duration, String)> {
        let lifetime = if self.remember { cookies::LONG } else { cookies::SHORT };
        Some((lifetime, cookies::cookie_path(self.path.as_deref())?))
    }
}

/// Sign in to the dashboard
///
/// Exchanges the management key, sent as `Authorization: Bearer <key>`, for a session cookie
/// (`HttpOnly`, `SameSite=Strict`, and `Secure` over HTTPS) that ends after 7 or 30 days. It
/// replaces the session whose cookie the request carries. A missing or wrong key counts toward
/// the ban of the address, and a correct one resets the count. A request from another origin is
/// refused. No precondition applies.
#[utoipa::path(
    post,
    path = "/admin/v0/session",
    operation_id = "createSession",
    tag = "session",
    // Named by reference, which leaves the body optional; `Option<SignIn>` would also allow `null`.
    request_body(
        content = ref("#/components/schemas/SignIn"),
        description = "The options of the session. An empty body leaves each at its default.",
    ),
    responses(
        (status = 204, description = "Signed in.", headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("Set-Cookie" = String, description = "The session cookie, `cooker_session`."),
        )),
        (status = 400, response = Errors),
        (status = 409, response = Errors),
    ),
    security(("managementKey" = [])),
)]
pub(super) async fn create(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (parts, body) = req.into_parts();
    let from = caller(&state, &parts);
    let cfg = state.rt.config();
    if let Some(refused) = unlisted_host(&cfg, &parts.headers, &parts.uri, from.trusted_proxy) {
        return answer(denied(&state, StatusCode::FORBIDDEN, refused));
    }
    if cookies::cross_site(&parts.headers, &parts.uri, from.trusted_proxy) {
        return answer(denied(&state, StatusCode::FORBIDDEN, cookies::CROSS_SITE));
    }
    let key = provided_key(&parts.headers);
    if let Err((status, message)) = state
        .access
        .authenticate(&cfg, &from.ip, from.local, key, &state.work)
        .await
    {
        return answer(denied(&state, status, &message));
    }
    let request = match axum::body::to_bytes(body, BODY_LIMIT).await {
        Ok(bytes) if bytes.is_empty() => Ok(SignIn::default()),
        Ok(bytes) => serde_json::from_slice::<SignIn>(&bytes).map_err(|_| ()),
        Err(_) => Err(()),
    };
    let Some((lifetime, path)) = request.ok().and_then(SignIn::terms) else {
        return answer(admin::error(&state, 400, "invalid_body", "invalid session request"));
    };
    open(&state, &cfg, &parts, &from, lifetime, &path)
}

/// Check the dashboard's session
///
/// Answers 204 while the cookie names a live session, and 401 otherwise. The 401 counts no
/// failure, so loading the dashboard signed out cannot ban the address. A management key is not
/// looked at.
#[utoipa::path(
    get,
    path = "/admin/v0/session",
    operation_id = "getSession",
    tag = "session",
    responses(
        (status = 204, description = "The session is live.", headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
        )),
    ),
    security(("dashboardSession" = [], "dashboardHeader" = [])),
)]
pub(super) async fn check(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let from = caller(&state, &parts);
    let cfg = state.rt.config();
    if let Some(refused) = not_the_dashboard(&cfg, &parts, &from) {
        return answer(denied(&state, StatusCode::FORBIDDEN, refused));
    }
    let ids = cookie_ids(&parts.headers);
    match state.access.authenticate_session(&cfg, &from.ip, from.local, &ids) {
        Ok(()) => answer(StatusCode::NO_CONTENT.into_response()),
        Err((status, message)) => answer(denied(&state, status, &message)),
    }
}

/// Sign out of the dashboard
///
/// Ends the session the cookie names and clears the cookie, whether or not the session was
/// still live. Without a cookie there is nothing to end, and the answer is the same. A request
/// from another origin, or without the dashboard's header, is refused and ends nothing. No
/// precondition applies.
#[utoipa::path(
    delete,
    path = "/admin/v0/session",
    operation_id = "deleteSession",
    tag = "session",
    responses(
        (status = 204, description = "Signed out.", headers(
            ("X-Request-Id" = String, description = "Id of this request, also in the access log."),
            ("Set-Cookie" = String, description = "The session cookie, emptied and expired."),
        )),
    ),
    security(("dashboardHeader" = [])),
)]
pub(super) async fn revoke(State(state): State<Arc<Management>>, req: Request) -> Response {
    let (parts, _) = req.into_parts();
    let from = caller(&state, &parts);
    if let Some(refused) = not_the_dashboard(&state.rt.config(), &parts, &from) {
        return answer(denied(&state, StatusCode::FORBIDDEN, refused));
    }
    let path = end(&state, &parts).unwrap_or_else(|| cookies::API.into());
    let secure = cookies::https(&parts, from.trusted_proxy);
    signed(cookies::set_cookie("", &path, Duration::ZERO, secure))
}
