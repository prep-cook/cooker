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
use super::super::session::{self as cookies, Opened, cookie_ids};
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

/// What a sign-in answers beside the session cookie.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub(crate) struct SignedIn {
    /// The second secret of the session, 32 random bytes as text. Every request with the session
    /// cookie carries it as `X-Ck-Dashboard`. No other answer has it: a dashboard that loses it
    /// signs in again.
    dashboard_token: String,
}

/// The answer to a sign-in that opened a session: the cookie, and the secret that goes with it.
pub(super) fn signed_in(
    state: &Management,
    parts: &Parts,
    from: &Caller,
    opened: Opened,
    lifetime: Duration,
    path: &str,
) -> Response {
    let body = SignedIn {
        dashboard_token: opened.token,
    };
    let mut response = admin::send(state, StatusCode::OK, &body, None);
    let secure = cookies::https(parts, from.trusted_proxy);
    let cookie = cookies::set_cookie(&opened.id, path, lifetime, secure);
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    answer(response)
}

/// The answer to a sign-in whose credential was accepted under `cfg`: a new session and its
/// cookie, in place of the session this browser held. 409 without a cookie when the management
/// key in force now is not the one in `cfg`.
fn open(state: &Management, cfg: &Config, parts: &Parts, from: &Caller, lifetime: Duration, path: &str) -> Response {
    end(state, parts);
    let Some(opened) = state
        .access
        .sessions
        .issue(cfg, lifetime, path.to_owned(), Instant::now())
    else {
        return answer(admin::error(state, 409, "key_changed", SECRET_CHANGED));
    };
    signed_in(state, parts, from, opened, lifetime, path)
}

/// Why a request is refused for where it comes from, before any credential: a host name that is
/// not listed, or another origin.
pub(super) fn foreign(cfg: &Config, parts: &Parts, from: &Caller) -> Option<&'static str> {
    unlisted_host(cfg, &parts.headers, &parts.uri, from.trusted_proxy)
        .or_else(|| cookies::cross_site(&parts.headers, &parts.uri, from.trusted_proxy).then_some(cookies::CROSS_SITE))
}

/// Why a request that needs no session, but that only the dashboard's own script may send, is
/// refused: as [`foreign`] says, or for want of the dashboard's header.
pub(super) fn not_the_dashboard(cfg: &Config, parts: &Parts, from: &Caller) -> Option<&'static str> {
    let marked = parts.headers.contains_key(cookies::DASHBOARD);
    foreign(cfg, parts, from).or((!marked).then_some(cookies::NOT_DASHBOARD))
}

/// How long the session of a sign-in lasts, and where the browser sends its cookie.
#[derive(serde::Deserialize, Default, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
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
/// Exchanges the management key, sent as `Authorization: Bearer <key>`, for a session that ends
/// after 7 or 30 days: a cookie (`HttpOnly`, `SameSite=Strict`, and `Secure` over HTTPS), and in
/// the body the `dashboard_token` that every request with the cookie carries as `X-Ck-Dashboard`.
/// It replaces the session whose cookie the request carries. A wrong key counts toward the ban of
/// the address, and a correct one resets the count; a request without a key answers 401 and is
/// not counted. A request from another origin is refused. No precondition applies.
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
        (status = 200, description = "Signed in.", body = SignedIn, headers(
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
    if let Some(refused) = foreign(&cfg, &parts, &from) {
        return answer(denied(&state, StatusCode::FORBIDDEN, refused));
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
/// Answers 204 while the cookie names a live session and `X-Ck-Dashboard` carries its
/// `dashboard_token`, and 401 otherwise. The 401 counts no failure, so loading the dashboard
/// signed out cannot ban the address. The answer does not repeat the token. A management key is
/// not looked at.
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
    if let Some(refused) = foreign(&cfg, &parts, &from) {
        return answer(denied(&state, StatusCode::FORBIDDEN, refused));
    }
    match state
        .access
        .authenticate_session(&cfg, &from.ip, from.local, &parts.headers)
    {
        Ok(()) => answer(StatusCode::NO_CONTENT.into_response()),
        Err((status, message)) => answer(denied(&state, status, &message)),
    }
}

/// Sign out of the dashboard
///
/// Ends the session the cookie names and clears the cookie, whether or not the session was
/// still live. Without a cookie there is nothing to end, and the answer is the same. A request
/// from another origin, or without `X-Ck-Dashboard`, is refused and ends nothing. The header may
/// have any value, so a dashboard that lost its `dashboard_token` can still sign out. No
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
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::SET_COOKIE,
        cookies::set_cookie("", &path, Duration::ZERO, secure),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    answer(response)
}
