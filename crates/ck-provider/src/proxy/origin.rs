//! Origin protocols and redirect targets.

use super::*;

/// Origins (`scheme://host:port`) and whether their last answer came over HTTP/2.
/// Go's default User-Agent names the negotiated protocol, which wreq only reports
/// after the request is written.
fn origin_protocols() -> &'static Mutex<std::collections::HashMap<String, bool>> {
    static PROTOCOLS: std::sync::OnceLock<Mutex<std::collections::HashMap<String, bool>>> = std::sync::OnceLock::new();
    PROTOCOLS.get_or_init(Mutex::default)
}

pub(super) fn origin(url: &url::Url) -> String {
    format!(
        "{}://{}:{}",
        url.scheme(),
        url.host_str().unwrap_or_default(),
        url.port_or_known_default().unwrap_or_default()
    )
}

/// Whether Go's transport would speak HTTP/2 to `url`: what its origin last answered
/// with; never over plain HTTP (no h2c).
// ponytail: an origin not seen yet counts as HTTP/1.1, so the first request to an h2
// upstream says Go-http-client/1.1 where Go says /2.0 (only callers that set no
// User-Agent). The protocol itself is always the negotiated one.
pub(super) fn expects_http2(url: &url::Url) -> bool {
    url.scheme() == "https"
        && origin_protocols()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&origin(url))
            .copied()
            .unwrap_or(false)
}

pub(super) fn remember_protocol(url: &url::Url, http2: bool) {
    let mut protocols = origin_protocols()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Bounded: forgetting only brings back the first-request assumption.
    if protocols.len() >= 1024 {
        protocols.clear();
    }
    protocols.insert(origin(url), http2);
}

/// The request Go sends for `url`: its scheme and authority as written, then
/// `URL.RequestURI()`. `None` where Go fails (no host, an opaque URL included: `http::Uri`
/// needs one too) or wreq would not send that: a host Go escapes or IDNA-encodes on the
/// way out (a percent escape, which includes an IPv6 zone, or a non-ASCII byte), or a
/// target `http::Uri` does not carry as written (given a string, wreq would re-parse and
/// normalize it).
pub fn go_target(url: &go_url::Escaped) -> Option<http::Uri> {
    let host = url.host();
    if !host.is_ascii() || host.contains('%') {
        return None;
    }
    let target = url.request_uri();
    // Never the user info: Go sends it only as Basic auth (see `exchange`).
    let uri = http::Uri::try_from(format!("{}://{host}{target}", url.scheme())).ok()?;
    // wreq writes the Host header from the URI and drops a port Go writes there: an
    // empty one, or the scheme's default however it is spelled (`:80`, `:080`, `:443`).
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    if host.ends_with(':') || uri.port_u16() == Some(default_port) {
        return None;
    }
    (uri.path_and_query().map(http::uri::PathAndQuery::as_str) == Some(target.as_str())).then_some(uri)
}
