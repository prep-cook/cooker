//! Dashboard sessions: the management key is exchanged once for an `HttpOnly` cookie, so the
//! browser keeps no key where page scripts can read it. The TUI and CLI keep sending the key.
//!
//! This module holds the sessions and the rules for their cookie; the operations on
//! `/admin/v0/session` are in [`super::v0`].
//!
//! The browser returns the cookie only below its `Path`: `/admin/v0` under the directory the
//! dashboard is served from, which the sign-in request gives, so `/router/admin/v0` behind the
//! prefix `/router/`. Every route that reads the cookie is there; `GET /admin` reads none.
//!
//! The cookie holds a random id; the record (absolute expiry on the monotonic clock, scope)
//! stays on the server. Records live in memory only: a restart signs every dashboard out, and
//! live ids never reach the database snapshot or its backups. Publishing a different
//! `management.secret-key`, or removing it, drops every record, so restoring the old secret
//! later revives none; a sign-in checked against a secret replaced meanwhile gets no session.
//! Deleting a passkey drops every record too, and a passkey sign-in that began before either
//! gets no session ([`Sessions::issue_since`]).
//! `CK_MANAGEMENT_PASSWORD` and the local password are read once at startup and cannot change
//! while sessions live.
//!
//! The cookie is `SameSite=Strict`, so browsers attach it to same-site requests only. Every
//! cookie request, whatever its method, must also prove it came from the dashboard
//! ([`refusal`]): some reads have side effects, such as `usage/queue`
//! consuming records. Fetch metadata and `Origin` refuse another origin on the
//! same site (another port or subdomain) when the browser sends them, but browsers omit
//! `Sec-Fetch-*` towards plain-HTTP origins and `Origin` on an image's GET. So the dashboard
//! also sends [`DASHBOARD`] on every request: an image, form or navigation cannot carry it,
//! and another origin's script can add it only after a CORS preflight, which a credentialed
//! request fails because management answers allow `*` origins, name only `Authorization` beside
//! the `*` wildcard that does not apply to credentialed requests, and never send
//! `Access-Control-Allow-Credentials`. The same answers keep any other origin from reading a
//! response to a request that carried the cookie. A command-line client sends the key instead.
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{HeaderMap, HeaderValue, Uri, header};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ck_config::Config;
use sha2::{Digest, Sha256};

pub(crate) const COOKIE: &str = "cooker_session";
pub(super) const SHORT: Duration = Duration::from_secs(7 * 24 * 3600);
pub(super) const LONG: Duration = Duration::from_secs(30 * 24 * 3600);
/// Above every route that reads a cookie.
pub(super) const API: &str = "/admin/v0";
const PATH_LIMIT: usize = 256;
pub(crate) const EXPIRED: &str = "invalid or expired session";
pub(crate) const CROSS_SITE: &str = "cross-site request refused";
/// The header the dashboard sends with every management request; see the module comment.
pub(crate) const DASHBOARD: &str = "X-Ck-Dashboard";
pub(crate) const NOT_DASHBOARD: &str = "session cookie accepted only from the dashboard";

struct Record {
    expires: Instant,
    path: String,
}

struct Inner {
    /// SHA-256 of the published `management.secret-key`; every record was issued under it.
    secret: [u8; 32],
    /// Live sessions by the SHA-256 of their id, so a lookup compares digests rather than ids.
    records: HashMap<[u8; 32], Record>,
    /// How often every session was ended at once.
    generation: u64,
}

impl Inner {
    fn end_all(&mut self) {
        self.records.clear();
        self.generation += 1;
    }

    fn open(&mut self, lifetime: Duration, path: String, now: Instant) -> String {
        let id = random_id();
        let expires = now + lifetime;
        self.records.insert(digest(id.as_bytes()), Record { expires, path });
        id
    }
}

pub(crate) struct Sessions(Mutex<Inner>);

pub(super) fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// 256 bits from the operating system's CSPRNG, as text that fits a cookie.
pub(super) fn random_id() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("system randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

impl Sessions {
    pub(super) fn new(cfg: &Config) -> Self {
        Self(Mutex::new(Inner {
            secret: digest(cfg.management.secret_key.as_bytes()),
            records: HashMap::new(),
            generation: 0,
        }))
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A published config: a different secret ends every session for good. [`Self::issue`]
    /// compares under the same lock, so no session issued under the old secret survives.
    /// Returns whether it was different.
    pub(super) fn config_published(&self, cfg: &Config) -> bool {
        let secret = digest(cfg.management.secret_key.as_bytes());
        let mut inner = self.inner();
        let changed = inner.secret != secret;
        if changed {
            inner.secret = secret;
            inner.end_all();
        }
        changed
    }

    /// Ends every session, and every passkey sign-in under way.
    pub(super) fn end_all(&self) {
        self.inner().end_all();
    }

    /// What [`Self::issue_since`] compares; read when a passkey sign-in begins.
    pub(super) fn generation(&self) -> u64 {
        self.inner().generation
    }

    /// A new session id for a passkey sign-in that began in `generation`, or none when every
    /// session was ended since: the key was replaced or a passkey deleted. Both end the sessions
    /// under the same lock, so neither leaves one that a sign-in under way opens later.
    pub(super) fn issue_since(
        &self,
        generation: u64,
        lifetime: Duration,
        path: String,
        now: Instant,
    ) -> Option<String> {
        let mut inner = self.inner();
        (inner.generation == generation).then(|| inner.open(lifetime, path, now))
    }

    /// A new session id, or none when `cfg`, the config the key was checked against, no longer
    /// holds the published secret.
    pub(super) fn issue(&self, cfg: &Config, lifetime: Duration, path: String, now: Instant) -> Option<String> {
        let mut inner = self.inner();
        if inner.secret != digest(cfg.management.secret_key.as_bytes()) {
            return None;
        }
        Some(inner.open(lifetime, path, now))
    }

    /// Whether any of `ids` names a live session and `cfg` holds the published secret.
    /// Records found expired are dropped.
    pub(super) fn valid(&self, cfg: &Config, ids: &[&str], now: Instant) -> bool {
        self.live(cfg, ids, now).is_some()
    }

    /// The digest of the first of `ids` that [`Self::valid`] accepts.
    pub(super) fn live(&self, cfg: &Config, ids: &[&str], now: Instant) -> Option<[u8; 32]> {
        let mut inner = self.inner();
        if inner.secret != digest(cfg.management.secret_key.as_bytes()) {
            return None;
        }
        ids.iter().map(|id| digest(id.as_bytes())).find(|key| {
            let live = inner.records.get(key).is_some_and(|record| now < record.expires);
            if !live {
                inner.records.remove(key);
            }
            live
        })
    }

    /// Whether the session of `digest`, live before, has not been ended since.
    pub(super) fn holds(&self, digest: &[u8; 32]) -> bool {
        self.inner().records.contains_key(digest)
    }

    /// Ends the sessions `ids` name; returns the cookie path of the first one found.
    pub(super) fn revoke(&self, ids: &[&str]) -> Option<String> {
        let mut inner = self.inner();
        ids.iter()
            .filter_map(|id| inner.records.remove(&digest(id.as_bytes())))
            .map(|record| record.path)
            .reduce(|first, _| first)
    }

    /// Drops expired records; runs from the hourly purge.
    pub(super) fn purge(&self, now: Instant) {
        self.inner().records.retain(|_, record| now < record.expires);
    }
}

/// Every value of the session cookie in the request.
pub(crate) fn cookie_ids(headers: &HeaderMap) -> Vec<&str> {
    cookie_values(headers, COOKIE)
}

/// Every value of the cookie `name` in the request, most specific path first as browsers send
/// them. HTTP/2 may split cookies over several headers.
pub(super) fn cookie_values<'a>(headers: &'a HeaderMap, name: &str) -> Vec<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='))
        .filter(|id| !id.is_empty())
        .collect()
}

/// The first value of a comma-separated forwarding header.
pub(super) fn forwarded<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let value = headers.get(name)?.to_str().ok()?;
    Some(value.split(',').next().unwrap_or_default().trim()).filter(|v| !v.is_empty())
}

/// `Host`, else the HTTP/2 authority.
pub(super) fn host<'a>(headers: &'a HeaderMap, uri: &'a Uri) -> Option<&'a str> {
    let host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
    host.or_else(|| uri.authority().map(|a| a.as_str()))
}

/// The host the browser addressed: a trusted proxy's `X-Forwarded-Host`, else [`host`].
pub(super) fn request_host<'a>(headers: &'a HeaderMap, uri: &'a Uri, trusted_proxy: bool) -> Option<&'a str> {
    trusted_proxy
        .then(|| forwarded(headers, "X-Forwarded-Host"))
        .flatten()
        .or_else(|| host(headers, uri))
}

/// `authority` as an origin of `scheme` has it: a browser leaves out the default port, which a
/// proxy may name.
pub(super) fn without_default_port<'a>(scheme: &str, authority: &'a str) -> &'a str {
    let port = match scheme {
        "https" => ":443",
        "http" => ":80",
        _ => return authority,
    };
    authority.strip_suffix(port).unwrap_or(authority)
}

/// The host and port of an `Origin`; none for `null`.
pub(super) fn origin_host(origin: &HeaderValue) -> Option<&str> {
    origin.to_str().ok()?.split_once("://").map(|(_, host)| host)
}

/// An `Origin` whose host differs from the one addressed.
pub(super) fn differs(headers: &HeaderMap, uri: &Uri, trusted_proxy: bool) -> bool {
    let Some(origin) = headers.get(header::ORIGIN) else {
        return false;
    };
    let origin = origin.to_str().ok().and_then(|origin| origin.split_once("://"));
    match (origin, request_host(headers, uri, trusted_proxy)) {
        (Some((scheme, origin)), Some(host)) => {
            let [origin, host] = [origin, host].map(|authority| without_default_port(scheme, authority));
            !origin.eq_ignore_ascii_case(host)
        }
        _ => true,
    }
}

/// A browser request another origin started: `Sec-Fetch-Site` present and not
/// `same-origin`, or an `Origin` whose host differs from the one addressed. A request with
/// neither header passes here; browsers send `Sec-Fetch-Site` to HTTPS and loopback origins,
/// and `Origin` on every state-changing fetch.
pub(crate) fn cross_site(headers: &HeaderMap, uri: &Uri, trusted_proxy: bool) -> bool {
    let site = headers.get("Sec-Fetch-Site");
    site.is_some_and(|site| site.as_bytes() != b"same-origin") || differs(headers, uri, trusted_proxy)
}

/// Why a cookie-authenticated request is refused (403, never counted): another origin started
/// it, or it lacks [`DASHBOARD`], the evidence that the dashboard's own script sent it.
pub(crate) fn refusal(headers: &HeaderMap, uri: &Uri, trusted_proxy: bool) -> Option<&'static str> {
    if cross_site(headers, uri, trusted_proxy) {
        Some(CROSS_SITE)
    } else if !headers.contains_key(DASHBOARD) {
        Some(NOT_DASHBOARD)
    } else {
        None
    }
}

/// HTTPS as the browser sees it: this listener's own TLS, or a trusted proxy's
/// `X-Forwarded-Proto: https`. An untrusted peer's forwarding headers are ignored.
pub(super) fn https(req: &axum::http::request::Parts, trusted_proxy: bool) -> bool {
    req.extensions.get::<crate::net::tls::Tls>().is_some()
        || trusted_proxy
            && forwarded(&req.headers, "X-Forwarded-Proto").is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

/// The path of a cookie for the dashboard served from `base`, `/` when it named none; none for a
/// `base` that is not absolute, printable ASCII without `;`.
pub(super) fn cookie_path(base: Option<&str>) -> Option<String> {
    let base = base.unwrap_or("/");
    (base.starts_with('/') && base.len() <= PATH_LIMIT && base.bytes().all(|b| b.is_ascii_graphic() && b != b';'))
        .then(|| format!("{}{API}", base.strip_suffix('/').unwrap_or(base)))
}

pub(super) fn set_cookie(value: &str, path: &str, max_age: Duration, secure: bool) -> HeaderValue {
    named_cookie(COOKIE, value, path, max_age, secure)
}

pub(super) fn named_cookie(name: &str, value: &str, path: &str, max_age: Duration, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    let cookie = format!(
        "{name}={value}; Path={path}; Max-Age={}; HttpOnly; SameSite=Strict{secure}",
        max_age.as_secs()
    );
    HeaderValue::try_from(cookie).expect("cookie text is visible ASCII")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(secret: &str) -> Config {
        let mut cfg = Config::default();
        cfg.management.secret_key = secret.into();
        cfg
    }

    #[test]
    fn a_session_ends_at_its_absolute_expiry() {
        let sessions = Sessions::new(&cfg("hash"));
        let now = Instant::now();
        let id = sessions.issue(&cfg("hash"), SHORT, "/".into(), now).unwrap();
        assert!(URL_SAFE_NO_PAD.decode(&id).unwrap().len() * 8 >= 128);
        assert!(sessions.valid(&cfg("hash"), &[&id], now + SHORT - Duration::from_secs(1)));
        assert!(!sessions.valid(&cfg("hash"), &[&id], now + SHORT));
        // Dropped once seen expired: an earlier instant does not revive it.
        assert!(!sessions.valid(&cfg("hash"), &[&id], now));
    }

    #[test]
    fn the_hourly_purge_drops_only_expired_sessions() {
        let sessions = Sessions::new(&cfg("hash"));
        let now = Instant::now();
        let short = sessions.issue(&cfg("hash"), SHORT, "/".into(), now).unwrap();
        let long = sessions.issue(&cfg("hash"), LONG, "/".into(), now).unwrap();
        sessions.purge(now + SHORT);
        assert_eq!(sessions.inner().records.len(), 1);
        assert!(!sessions.valid(&cfg("hash"), &[&short], now));
        assert!(sessions.valid(&cfg("hash"), &[&long], now));
    }

    #[test]
    fn a_published_secret_change_ends_sessions_for_good() {
        let sessions = Sessions::new(&cfg("a"));
        let now = Instant::now();
        let id = sessions.issue(&cfg("a"), SHORT, "/".into(), now).unwrap();
        assert!(
            !sessions.valid(&cfg("b"), &[&id], now),
            "a request that read another secret"
        );
        // Another field changed: the secret did not, the session stays.
        sessions.config_published(&cfg("a"));
        assert!(sessions.valid(&cfg("a"), &[&id], now));
        // Rotated, then restored without the session being used in between.
        sessions.config_published(&cfg("b"));
        sessions.config_published(&cfg("a"));
        assert!(!sessions.valid(&cfg("a"), &[&id], now));
    }

    #[test]
    fn a_passkey_sign_in_gets_no_session_once_every_session_was_ended() {
        let sessions = Sessions::new(&cfg("a"));
        let now = Instant::now();
        let ends: [&dyn Fn(); 2] = [&|| sessions.end_all(), &|| {
            sessions.config_published(&cfg("b"));
            sessions.config_published(&cfg("a"));
        }];
        for end in ends {
            let began = sessions.generation();
            let id = sessions.issue_since(began, SHORT, "/".into(), now).unwrap();
            let held = sessions.live(&cfg("a"), &["unknown", &id], now).unwrap();
            assert!(sessions.holds(&held));
            end();
            assert!(!sessions.holds(&held));
            assert!(sessions.issue_since(began, SHORT, "/".into(), now).is_none());
            assert!(sessions.inner().records.is_empty());
        }
    }

    #[test]
    fn a_sign_in_checked_against_a_replaced_secret_gets_no_session() {
        let sessions = Sessions::new(&cfg("a"));
        sessions.config_published(&cfg("b"));
        // The key was checked against `a`, read before `b` was published.
        assert_eq!(sessions.issue(&cfg("a"), SHORT, "/".into(), Instant::now()), None);
        assert!(sessions.inner().records.is_empty());
    }

    #[test]
    fn cookie_values_are_read_from_every_cookie_header() {
        let mut headers = HeaderMap::new();
        headers.append(header::COOKIE, "theme=dark; cooker_session=a".parse().unwrap());
        headers.append(
            header::COOKIE,
            "cooker_sessionx=b;cooker_session=c; cooker_session=".parse().unwrap(),
        );
        assert_eq!(cookie_ids(&headers), ["a", "c"]);
    }

    #[test]
    fn only_same_origin_browser_requests_pass() {
        let uri: Uri = "/admin/v0/session".parse().unwrap();
        let check = |pairs: &[(&'static str, &str)], trusted| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(*k, v.parse().unwrap());
            }
            cross_site(&h, &uri, trusted)
        };
        assert!(
            !check(&[("host", "127.0.0.1:8317")], false),
            "curl sends neither header"
        );
        assert!(!check(&[("sec-fetch-site", "same-origin")], false));
        assert!(check(&[("sec-fetch-site", "same-site")], false));
        assert!(check(&[("sec-fetch-site", "cross-site")], false));
        assert!(check(&[("sec-fetch-site", "none")], false));
        let origin = |o: &str, extra: &[(&'static str, &str)], trusted| {
            let mut pairs = vec![("host", "router.example:8317"), ("origin", o)];
            pairs.extend_from_slice(extra);
            check(&pairs, trusted)
        };
        assert!(!origin("http://router.example:8317", &[], false));
        assert!(!origin("https://ROUTER.example:8317", &[], false));
        assert!(origin("http://router.example:3000", &[], false));
        assert!(origin("http://evil.example", &[], false));
        assert!(origin("null", &[], false));
        // A proxy's X-Forwarded-Host counts only from a trusted proxy.
        let proxied = [("x-forwarded-host", "public.example")];
        assert!(!origin("https://public.example", &proxied, true));
        assert!(origin("https://public.example", &proxied, false));
        // The proxy may name the port that the browser leaves out.
        let proxied = [("x-forwarded-host", "public.example:443")];
        assert!(!origin("https://public.example", &proxied, true));
        assert!(origin("http://public.example", &proxied, true));
    }

    #[test]
    fn cookie_requests_need_the_dashboard_header() {
        let uri: Uri = "/admin/v0/session".parse().unwrap();
        let refused = |pairs: &[(&'static str, &str)]| {
            let mut h = HeaderMap::new();
            for (k, v) in pairs {
                h.append(*k, v.parse().unwrap());
            }
            refusal(&h, &uri, false)
        };
        // An image's GET over plain HTTP: no fetch metadata, no Origin.
        assert_eq!(refused(&[("host", "127.0.0.1:8317")]), Some(NOT_DASHBOARD));
        assert_eq!(refused(&[("x-ck-dashboard", "1")]), None);
        assert_eq!(
            refused(&[("x-ck-dashboard", "1"), ("sec-fetch-site", "same-site")]),
            Some(CROSS_SITE)
        );
    }

    #[test]
    fn secure_follows_tls_or_a_trusted_proxy_only() {
        let parts = |proto: Option<&str>, tls: bool| {
            let mut req = axum::http::Request::new(());
            if let Some(proto) = proto {
                req.headers_mut().insert("x-forwarded-proto", proto.parse().unwrap());
            }
            if tls {
                req.extensions_mut().insert(crate::net::tls::Tls);
            }
            req.into_parts().0
        };
        assert!(!https(&parts(None, false), true));
        assert!(https(&parts(None, true), false));
        assert!(https(&parts(Some("https"), false), true));
        assert!(!https(&parts(Some("https"), false), false));
        assert!(!https(&parts(Some("http"), false), true));
    }

    #[test]
    fn cookie_paths_are_absolute_and_cannot_add_attributes() {
        for (base, path) in [
            (None, "/admin/v0"),
            (Some("/"), "/admin/v0"),
            (Some("/router/"), "/router/admin/v0"),
            (Some("/router"), "/router/admin/v0"),
        ] {
            assert_eq!(cookie_path(base).as_deref(), Some(path), "{base:?}");
        }
        for bad in ["router/", "/a; Domain=evil.example", "/a b", "/\u{e9}", ""] {
            assert_eq!(cookie_path(Some(bad)), None, "{bad}");
        }
        assert_eq!(cookie_path(Some(&format!("/{}", "a".repeat(PATH_LIMIT)))), None);
    }
}
