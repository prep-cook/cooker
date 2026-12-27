//! Management access control, ported from Go's `Handler.Middleware` and
//! `AuthenticateManagementKey` (internal/api/handlers/management/handler.go), the
//! availability gate (internal/api/server_management.go, server_reload.go) and the
//! global CORS middleware (internal/api/server_middleware.go).
//!
//! Order matters and is Go's: availability (404, empty body) -> version headers ->
//! active ban (403) -> remote policy (403) -> missing secret (403) -> missing key (401, not
//! counted: a web page can have a browser send it) -> local password -> CK_MANAGEMENT_PASSWORD ->
//! bcrypt (401, counted). The fifth counted failure bans the address, as [`counted`] groups it,
//! for 30 minutes; keys being checked count toward the five. A right key clears the failures, and
//! a caller who leaves early has failed. "Local" means the client IP text is exactly
//! `127.0.0.1` or `::1`, after trusted-proxy resolution.
//!
//! Before any of these but availability, and never counted, come the request's host name and the
//! web site that started it ([`super::origin`], 403).
//! A request without a key may carry a dashboard session cookie instead ([`super::session`]):
//! a same-origin check and the dashboard's own header (403 for any method), then the same
//! checks up to the missing secret and the session record in place of the key, never counted
//! as a failure. Every answer past either check is `Cache-Control: no-store`.
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use ck_config::{Config, TrustedProxies, go_trim_space};
use subtle::ConstantTimeEq;
use tokio_util::sync::CancellationToken;

use super::origin::{unlisted_host, unlisted_site};
use super::v0::denied;
use super::{Management, json_error};
use connections::Connections;

const MAX_FAILURES: u32 = 5;
const BAN: Duration = Duration::from_secs(30 * 60);
/// Go `attemptCleanupInterval`.
pub(super) const PURGE_EVERY: Duration = Duration::from_secs(3600);
const MAX_IDLE: Duration = Duration::from_secs(2 * 3600);
/// How many addresses, as [`counted`] groups them, the attempts are kept of.
const MAX_ADDRESSES: usize = 10_000;

pub const VERSION: &str = concat!("cooker-", env!("CARGO_PKG_VERSION"));
const COMMIT: &str = match option_env!("CK_COMMIT") {
    Some(v) => v,
    None => "none",
};
const BUILD_DATE: &str = match option_env!("CK_BUILD_DATE") {
    Some(v) => v,
    None => "unknown",
};
const EXPOSED_HEADERS: &str = "X-Ck-Trace-Id, X-Ck-Version, X-Ck-Commit, X-Ck-Build-Date, \
X-SERVER-VERSION, X-SERVER-BUILD-DATE, Location, Retry-After, ETag, \
X-Request-Id, OpenAI-Request-Id";

#[derive(Clone, Copy)]
pub(super) struct AdminResponse;

/// What the attempts and requests of the client `ip` are counted under: an IPv4 address, also
/// when it is written inside an IPv6 one, or the /64 of an IPv6 address, because one client has
/// all of a /64. Clients without an address count together.
pub(super) fn counted(ip: &str) -> Option<IpAddr> {
    let v6 = match ip.parse::<IpAddr>().ok()?.to_canonical() {
        IpAddr::V6(v6) => v6,
        v4 => return Some(v4),
    };
    Some(match v6.segments() {
        // The prefix under which a NAT64 translator shows every IPv4 client.
        [0x64, 0xff9b, 0, 0, 0, 0, ..] => {
            let [.., a, b, c, d] = v6.octets();
            Ipv4Addr::new(a, b, c, d).into()
        }
        [a, b, c, d, ..] => Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into(),
    })
}

struct Attempt {
    failed: u32,
    /// Attempts whose key is still being checked. They count toward the limit.
    checking: u32,
    blocked_until: Option<Instant>,
    last_activity: Instant,
}

impl Attempt {
    fn banned(&self, now: Instant) -> bool {
        self.blocked_until.is_some_and(|until| now < until)
    }

    /// A right key clears the failures, not the attempts still being checked.
    fn forgive(&mut self) {
        self.failed = 0;
        self.blocked_until = None;
    }
}

/// One attempt being checked. Unless its key proves right it ends as a failure, also when
/// the caller leaves before the answer.
struct Checking<'a> {
    access: &'a Access,
    address: Option<IpAddr>,
    right: bool,
}

impl Drop for Checking<'_> {
    fn drop(&mut self) {
        if let Some(entry) = self.access.attempts().by_address.get_mut(&self.address) {
            entry.checking -= 1;
            if self.right {
                entry.forgive();
            } else {
                entry.failed += 1;
                if entry.failed >= MAX_FAILURES {
                    entry.blocked_until = Some(Instant::now() + BAN);
                }
            }
        }
        self.access.checked.notify_waiters();
    }
}

struct Attempts {
    /// By [`counted`] address, at most [`MAX_ADDRESSES`].
    by_address: HashMap<Option<IpAddr>, Attempt>,
}

impl Attempts {
    /// The 403 of an active ban; one that is over is lifted.
    fn check_ban(&mut self, address: Option<IpAddr>, now: Instant) -> Result<(), (StatusCode, String)> {
        if let Some(entry) = self.by_address.get_mut(&address)
            && let Some(until) = entry.blocked_until
        {
            if now < until {
                let remaining = go_duration_seconds(until - now);
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("IP banned due to too many failed attempts. Try again in {remaining}"),
                ));
            }
            entry.blocked_until = None;
            entry.failed = 0;
        }
        Ok(())
    }

    /// Where `address` is new and the map is full, drops the address whose last attempt is
    /// oldest, a banned one only when all are. One whose key is being checked stays.
    fn make_room(&mut self, address: Option<IpAddr>, now: Instant) {
        if self.by_address.len() < MAX_ADDRESSES || self.by_address.contains_key(&address) {
            return;
        }
        let oldest = self
            .by_address
            .iter()
            .filter(|(_, a)| a.checking == 0)
            .min_by_key(|(_, a)| (a.banned(now), a.last_activity));
        if let Some(oldest) = oldest.map(|(address, _)| *address) {
            self.by_address.remove(&oldest);
        }
    }
}

pub(crate) struct Access {
    /// Raw bytes, as Go keeps arbitrary environment strings.
    env_secret: Vec<u8>,
    local_password: String,
    /// The standalone TUI's local password counts as a configured secret for loopback
    /// clients.
    local_secret: bool,
    /// Startup-only, as gin's `SetTrustedProxies` is called once in `NewServer`.
    trusted: TrustedProxies,
    enabled: AtomicBool,
    attempts: Mutex<Attempts>,
    /// Woken when an attempt has been checked.
    checked: tokio::sync::Notify,
    warned_untrusted_forwarding: AtomicBool,
    pub(super) sessions: super::session::Sessions,
    connections: Connections,
}

/// An environment value as Go reads it: raw bytes on Unix; on Windows the UTF-16
/// value decoded to UTF-8 with invalid units replaced (Go `syscall.Getenv`).
fn env_bytes(key: &str) -> Vec<u8> {
    let Some(value) = std::env::var_os(key) else {
        return Vec::new();
    };
    #[cfg(unix)]
    return std::os::unix::ffi::OsStringExt::into_vec(value);
    #[cfg(not(unix))]
    return value.to_string_lossy().into_owned().into_bytes();
}

/// Go `startAttemptCleanup`: an hourly purge owned by the management state. Shutdown
/// stops it and joins it with the rest of its work. Without a Tokio runtime
/// (synchronous callers) there is no timer.
pub(super) fn start_purge(state: &std::sync::Arc<Management>) {
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    let stopping = state.stopping.clone();
    let state_ref = std::sync::Arc::downgrade(state);
    state.work.spawn(async move {
        let mut ticks = tokio::time::interval_at(tokio::time::Instant::now() + PURGE_EVERY, PURGE_EVERY);
        loop {
            tokio::select! {
                () = stopping.cancelled() => return,
                _ = ticks.tick() => {}
            }
            let Some(state) = state_ref.upgrade() else { return };
            state.access.purge_stale(Instant::now());
            state.access.sessions.purge(Instant::now());
            state.passkeys.ceremonies.purge(Instant::now());
        }
    });
}

impl Access {
    pub(crate) fn new(cfg: &Config, options: super::Options) -> Self {
        // Go: os.LookupEnv + TrimSpace; empty means unset.
        let raw: Vec<u8> = match options.management_password {
            Some(value) => value.into_bytes(),
            None => env_bytes("CK_MANAGEMENT_PASSWORD"),
        };
        let env_secret = go_trim_space(&raw).to_vec();
        let local_password = options.local_password;
        let local_secret = options.standalone && !local_password.is_empty();
        let enabled = !cfg.management.secret_key.is_empty() || !env_secret.is_empty() || !local_password.is_empty();
        Self {
            env_secret,
            local_password,
            local_secret,
            trusted: TrustedProxies::new(&cfg.trusted_proxies),
            enabled: AtomicBool::new(enabled),
            attempts: Mutex::new(Attempts {
                by_address: HashMap::new(),
            }),
            checked: tokio::sync::Notify::new(),
            warned_untrusted_forwarding: AtomicBool::new(false),
            sessions: super::session::Sessions::new(cfg),
            connections: Connections::new(cfg),
        }
    }

    /// Go's reload rule: CK_MANAGEMENT_PASSWORD keeps routes on; otherwise availability
    /// follows the config secret alone. A `--password` that enabled routes at startup
    /// no longer counts after the first reload, exactly as in server_reload.go, except
    /// in the standalone TUI. A changed secret or remote policy ends every signed-in connection.
    /// A changed secret ends every dashboard session; returns whether it did.
    pub(crate) fn config_published(&self, cfg: &Config) -> bool {
        let enabled = !self.env_secret.is_empty() || !cfg.management.secret_key.is_empty() || self.local_secret;
        self.enabled.store(enabled, Ordering::SeqCst);
        self.connections.config_published(cfg);
        self.sessions.config_published(cfg)
    }

    /// [`Connections::token`].
    pub(super) fn connection(&self, cfg: &Config) -> CancellationToken {
        self.connections.token(cfg)
    }

    pub(crate) fn available(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    pub(crate) fn client_ip(&self, peer: Option<SocketAddr>, headers: &HeaderMap) -> String {
        let ip = self
            .trusted
            .client_ip(peer, |name| headers.get_all(name).iter().map(HeaderValue::as_bytes));
        // Go trusts no proxy by default, so a local reverse proxy or tunnel (for example
        // cloudflared on loopback) makes every client local. Keep Go's decision but say
        // so once; the fix is `server.trusted-proxies: [127.0.0.1, "::1"]` and a restart.
        if (ip == "127.0.0.1" || ip == "::1")
            && ["X-Forwarded-For", "X-Real-IP", "CF-Connecting-IP"]
                .iter()
                .any(|h| headers.contains_key(*h))
            && !self.warned_untrusted_forwarding.swap(true, Ordering::Relaxed)
        {
            tracing::warn!(
                "management request from a loopback proxy carries forwarding headers; it is treated as \
                 local. Set server.trusted-proxies to the proxy address and restart to use the client address"
            );
        }
        ip
    }

    /// The peer is a configured trusted proxy, whose forwarding headers count.
    pub(super) fn trusts(&self, peer: Option<SocketAddr>) -> bool {
        peer.is_some_and(|peer| self.trusted.contains(peer.ip().to_canonical()))
    }

    fn attempts(&self) -> std::sync::MutexGuard<'_, Attempts> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Go `purgeStaleAttempts`: drops records idle longer than two hours unless still
    /// banned. Runs from the hourly timer [`start_purge`] installs.
    pub(super) fn purge_stale(&self, now: Instant) {
        self.attempts()
            .by_address
            .retain(|_, a| a.banned(now) || now.duration_since(a.last_activity) <= MAX_IDLE);
    }

    /// Takes a place for one attempt, or refuses it under a ban. While the keys being checked
    /// could still use up the failures, the attempt waits for one of them to end, so those that
    /// arrive together cannot pass the ban, and a right key is only delayed.
    async fn attempt(&self, ip: &str) -> Result<Checking<'_>, (StatusCode, String)> {
        let address = counted(ip);
        loop {
            let mut checked = std::pin::pin!(self.checked.notified());
            checked.as_mut().enable();
            if let Some(place) = self.place(address)? {
                return Ok(place);
            }
            checked.await;
        }
    }

    fn place(&self, address: Option<IpAddr>) -> Result<Option<Checking<'_>>, (StatusCode, String)> {
        let now = Instant::now();
        let mut attempts = self.attempts();
        attempts.check_ban(address, now)?;
        attempts.make_room(address, now);
        let entry = attempts.by_address.entry(address).or_insert(Attempt {
            failed: 0,
            checking: 0,
            blocked_until: None,
            last_activity: now,
        });
        entry.last_activity = now;
        if entry.failed + entry.checking >= MAX_FAILURES {
            return Ok(None);
        }
        entry.checking += 1;
        Ok(Some(Checking {
            access: self,
            address,
            right: false,
        }))
    }

    /// The checks before any credential: an active ban, the remote policy and a missing
    /// secret, each 403.
    pub(super) fn admit(&self, cfg: &Config, ip: &str, local: bool) -> Result<(), (StatusCode, String)> {
        self.attempts().check_ban(counted(ip), Instant::now())?;
        let allow_remote = cfg.management.allow_remote || !self.env_secret.is_empty();
        if !local && !allow_remote {
            return Err((StatusCode::FORBIDDEN, "remote management disabled".into()));
        }
        if cfg.management.secret_key.is_empty() && self.env_secret.is_empty() && !(local && self.local_secret) {
            return Err((StatusCode::FORBIDDEN, "remote management key not set".into()));
        }
        Ok(())
    }

    /// Go `AuthenticateManagementKey`. The error is the status and `error` text.
    pub(crate) async fn authenticate(
        &self,
        cfg: &Config,
        ip: &str,
        local: bool,
        provided: &[u8],
        work: &tokio_util::task::TaskTracker,
    ) -> Result<(), (StatusCode, String)> {
        self.admit(cfg, ip, local)?;
        if provided.is_empty() {
            return Err((StatusCode::UNAUTHORIZED, "missing management key".into()));
        }
        // Counted before any secret is compared, so that guesses sent together cannot pass the ban.
        let mut attempt = self.attempt(ip).await?;
        let matches = |want: &[u8]| !want.is_empty() && bool::from(want.ct_eq(provided));
        attempt.right = (local && matches(self.local_password.as_bytes())) || matches(&self.env_secret);
        let secret = &cfg.management.secret_key;
        if !attempt.right && !secret.is_empty() {
            let (candidate, secret) = (provided.to_vec(), secret.clone());
            attempt.right = work
                .spawn_blocking(move || bcrypt::verify(candidate, &secret).unwrap_or(false))
                .await
                .unwrap_or(false);
        }
        if !attempt.right {
            return Err((StatusCode::UNAUTHORIZED, "invalid management key".into()));
        }
        Ok(())
    }

    /// A dashboard session cookie in place of the key. An unknown, expired or revoked id is a
    /// 401 that counts no failure: ids are unguessable, and a stale cookie must not ban the
    /// operator's address.
    pub(crate) fn authenticate_session(
        &self,
        cfg: &Config,
        ip: &str,
        local: bool,
        ids: &[&str],
    ) -> Result<(), (StatusCode, String)> {
        self.admit(cfg, ip, local)?;
        if self.sessions.valid(cfg, ids, Instant::now()) {
            Ok(())
        } else {
            Err((StatusCode::UNAUTHORIZED, super::session::EXPIRED.into()))
        }
    }
}

/// `Duration.Round(time.Second).String()` for non-negative whole seconds.
fn go_duration_seconds(d: Duration) -> String {
    let secs = (d.as_nanos() + 500_000_000) / 1_000_000_000;
    let (h, m, s) = (secs / 3600, secs % 3600 / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m}m{s}s")
    } else if m > 0 {
        format!("{m}m{s}s")
    } else {
        format!("{s}s")
    }
}

/// The key of `Authorization: Bearer <key>` (the scheme is case-insensitive, the value
/// untrimmed); empty for any other form. First value only.
pub(super) fn provided_key(headers: &HeaderMap) -> &[u8] {
    let auth = headers
        .get(header::AUTHORIZATION)
        .map(HeaderValue::as_bytes)
        .unwrap_or_default();
    match auth.iter().position(|&b| b == b' ') {
        Some(i) if auth[..i].eq_ignore_ascii_case(b"bearer") => &auth[i + 1..],
        _ => &[],
    }
}

pub(super) fn version_headers(headers: &mut HeaderMap) {
    for (name, value) in [
        ("X-Ck-Version", VERSION),
        ("X-Ck-Commit", COMMIT),
        ("X-Ck-Build-Date", BUILD_DATE),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

pub(crate) async fn owned(State(state): State<Arc<Management>>, req: Request, next: Next) -> Response {
    let Some(_operation) = state.enter() else {
        return if crate::observability::api::is_admin_path(req.uri().path()) {
            super::admin::error(&state, 503, "shutting_down", "configuration service is shutting down")
        } else {
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "configuration service is shutting down",
            )
        };
    };
    if let Some(refused) = super::v0::other_version(&state, &req) {
        return refused;
    }
    next.run(req).await
}

/// The refusal while no management key exists at all (no `CK_MANAGEMENT_PASSWORD`, no
/// `management.secret-key`, no standalone TUI password). CLIProxyAPI hid the routes behind an
/// empty 404, which reads as a wrong URL; this names the setting that turns the API on.
const KEY_NOT_SET: &str = "management key not set: start the server with CK_MANAGEMENT_PASSWORD";

fn key_not_set(state: &Management) -> Response {
    denied(state, StatusCode::FORBIDDEN, KEY_NOT_SET)
}

/// Availability alone (the sign-in callback and the dashboard's session, which checks a
/// credential itself).
pub(crate) async fn available(State(state): State<Arc<Management>>, req: Request, next: Next) -> Response {
    if !state.access.available() {
        return key_not_set(&state);
    }
    next.run(req).await
}

/// Availability plus `Handler.Middleware`, applied per matched route and method.
pub(crate) async fn guard(State(state): State<Arc<Management>>, req: Request, next: Next) -> Response {
    if !state.access.available() {
        let mut response = key_not_set(&state);
        version_headers(response.headers_mut());
        return response;
    }
    let peer = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0);
    let ip = state.access.client_ip(peer, req.headers());
    let local = ip == "127.0.0.1" || ip == "::1";
    let provided = provided_key(req.headers()).to_vec();
    let cfg = state.rt.config();
    // A key decides on its own, as before sessions existed; the cookie counts only without one.
    let ids: Vec<String> = if provided.is_empty() {
        super::session::cookie_ids(req.headers())
            .into_iter()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    let trusted_proxy = state.access.trusts(peer);
    let refused = unlisted_host(&cfg, req.headers(), req.uri(), trusted_proxy).or_else(|| {
        if ids.is_empty() {
            unlisted_site(&cfg, req.headers(), req.uri(), trusted_proxy)
        } else {
            super::session::refusal(req.headers(), req.uri(), trusted_proxy)
        }
    });
    let checked = if let Some(refused) = refused {
        Err((StatusCode::FORBIDDEN, refused.into()))
    } else if ids.is_empty() {
        state
            .access
            .authenticate(&cfg, &ip, local, &provided, &state.work)
            .await
    } else {
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        state.access.authenticate_session(&cfg, &ip, local, &ids)
    };
    let mut response = match checked {
        Ok(()) => {
            let mut response = next.run(req).await;
            no_store(response.headers_mut());
            response
        }
        Err((status, message)) => denied(&state, status, &message),
    };
    version_headers(response.headers_mut());
    response
}

/// An authenticated answer, error or not, is for its caller only. A shared cache keys by URL and
/// keeps a cookie-authenticated answer as it would not one requested with `Authorization`, so
/// every such answer is `no-store`; a handler's own value naming `no-store` stays.
fn no_store(headers: &mut HeaderMap) {
    let kept = headers.get_all(header::CACHE_CONTROL).iter().any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|directive| directive.trim().eq_ignore_ascii_case("no-store"))
        })
    });
    if !kept {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
}

/// Go's global CORS middleware: every response is cross-origin readable and every
/// OPTIONS request ends with 204 before routing or authentication.
#[derive(Clone)]
pub(crate) struct Cors;

pub async fn cors(mut req: Request, next: Next) -> Response {
    req.extensions_mut().insert(Cors);
    let preflight = req.method() == Method::OPTIONS;
    let names_key = preflight && req.uri().path().starts_with("/admin/v0/");
    let mut response = if preflight {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    if response.status() == StatusCode::NOT_FOUND {
        // axum adds `Allow` to method fallbacks; a 404 names no methods.
        response.headers_mut().remove(header::ALLOW);
    }
    cors_headers(&mut response);
    if names_key {
        // A listed site sends the key in `Authorization`, which the Fetch standard excludes from
        // `*`; Chrome 155 and Firefox 157 still let it through.
        let allowed = HeaderValue::from_static("*, Authorization");
        response
            .headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_HEADERS, allowed);
    }
    response
}

/// The inner request-log snapshot must see CORS headers before axum framing.
pub(crate) fn cors_headers(response: &mut Response) {
    let admin = response.extensions().get::<AdminResponse>().is_some();
    let headers = response.headers_mut();
    for (name, value) in [
        ("Access-Control-Allow-Origin", "*"),
        ("Access-Control-Allow-Methods", "GET, POST, PUT, PATCH, DELETE, OPTIONS"),
        ("Access-Control-Allow-Headers", "*"),
        ("Access-Control-Expose-Headers", EXPOSED_HEADERS),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    if admin {
        headers.append(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static("X-Ck-Revision, X-Ck-Published-Revision"),
        );
    }
}

mod connections;
#[cfg(test)]
mod tests;
