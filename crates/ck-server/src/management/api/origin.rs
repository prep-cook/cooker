//! Which host names management answers to, and which other web sites may call it
//! (crates/AGENTS.md, `management-cross-site`). Both checks come before any key or session is
//! compared and count no failure, so a web page can neither use the local API nor ban loopback.
//!
//! An IP address and `localhost` always pass as the request's host: an attacker's page cannot
//! have one as its own name. Any other name may be a page's own domain pointed at this server
//! (DNS rebinding), which the browser then treats as the same origin, so it needs an entry in
//! `management.allowed-hosts`. The same list names the web sites whose pages may send the key.
use std::net::Ipv4Addr;

use axum::http::{HeaderMap, Uri, header};
use ck_config::Config;

use super::session::{differs, forwarded, host, origin_host};

pub(super) const HOST: &str = "management does not answer to this host name: open it by IP address or localhost, or add \
the name to management.allowed-hosts (behind a trusted proxy, the names in both Host and X-Forwarded-Host)";
pub(super) const SITE: &str = "request from another web site refused: to let that site use management, add its host to \
management.allowed-hosts";

/// `name` of `name` or `name:port`; an IPv6 address keeps its brackets.
fn name(authority: &str) -> &str {
    match authority.rsplit_once(':') {
        Some((name, port)) if !port.ends_with(']') => name,
        _ => authority,
    }
}

/// An entry without a port covers every port of its host. A browser leaves out its scheme's
/// default port, so `name:443` or `name:80` also covers an authority without one when that
/// port is among `omitted`.
fn listed(cfg: &Config, authority: &str, omitted: &[&str]) -> bool {
    let entries = &cfg.management.allowed_hosts;
    entries.iter().any(|entry| {
        entry.eq_ignore_ascii_case(authority)
            || entry.eq_ignore_ascii_case(name(authority))
            || entry
                .rsplit_once(':')
                .is_some_and(|(entry, port)| omitted.contains(&port) && entry.eq_ignore_ascii_case(authority))
    })
}

/// Brackets hold an IPv6 address only; no DNS name has them.
fn direct(authority: &str) -> bool {
    let name = name(authority);
    name.starts_with('[') || name.eq_ignore_ascii_case("localhost") || name.parse::<Ipv4Addr>().is_ok()
}

/// [`HOST`] when the request addresses a name that is not listed. A trusted proxy's
/// `X-Forwarded-Host` is checked beside `Host`, not in place of it: a page can set that header
/// on a request to its own domain, and loopback is a trusted proxy in many setups.
pub(super) fn unlisted_host(cfg: &Config, headers: &HeaderMap, uri: &Uri, trusted_proxy: bool) -> Option<&'static str> {
    let public = trusted_proxy.then(|| forwarded(headers, "X-Forwarded-Host")).flatten();
    [public, host(headers, uri)]
        .into_iter()
        .flatten()
        // `Host` has no scheme, so either default port may have been left out.
        .any(|authority| !direct(authority) && !listed(cfg, authority, &["443", "80"]))
        .then_some(HOST)
}

/// [`SITE`] when a page of another origin that is not listed started the request. `none` is the
/// user's own navigation. A cross-site request without `Origin`, such as an image, has no known
/// site to look up.
pub(super) fn unlisted_site(cfg: &Config, headers: &HeaderMap, uri: &Uri, trusted_proxy: bool) -> Option<&'static str> {
    let site = headers.get("Sec-Fetch-Site").map(|site| site.as_bytes());
    let foreign =
        site.is_some_and(|site| site != b"same-origin" && site != b"none") || differs(headers, uri, trusted_proxy);
    let origin = headers.get(header::ORIGIN);
    let omitted: &[&str] = match origin {
        Some(origin) if origin.as_bytes().starts_with(b"https:") => &["443"],
        Some(origin) if origin.as_bytes().starts_with(b"http:") => &["80"],
        _ => &[],
    };
    let known = origin.and_then(origin_host);
    (foreign && !known.is_some_and(|authority| listed(cfg, authority, omitted))).then_some(SITE)
}
