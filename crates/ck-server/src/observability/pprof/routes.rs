//! Access checks and routes of the debug listener.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

use super::native::Jobs;

const MAX_QUERY_BYTES: usize = 2 * 1024;
const INDEX: &str = concat!(
    "<html><head><title>/debug/pprof/</title></head><body><h1>/debug/pprof/</h1><ul>",
    "<li><a href=\"profile\">profile</a></li>\n<li><a href=\"symbol\">symbol</a></li>\n",
    "</ul></body></html>",
);

/// Answers one request received from `peer` on the socket bound to `bound`.
pub(super) async fn respond(request: Request, peer: SocketAddr, bound: SocketAddr, jobs: &Jobs) -> Response {
    let mut response = if allowed(request.headers(), peer, bound) {
        route(request, jobs).await
    } else {
        text(StatusCode::FORBIDDEN, "Forbidden\n")
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Only a local client that addresses this very socket, and no page of another origin: a
/// browser can reach loopback on behalf of any site.
fn allowed(headers: &HeaderMap, peer: SocketAddr, bound: SocketAddr) -> bool {
    let mut hosts = headers.get_all(header::HOST).iter();
    let host = hosts.next().and_then(|v| authority(v.to_str().ok()?));
    let local_origin = |v: &HeaderValue| {
        let origin = v.to_str().ok().and_then(|v| v.strip_prefix("http://"));
        origin.and_then(authority) == Some(bound)
    };
    peer.ip().is_loopback()
        && host == Some(bound)
        && hosts.next().is_none()
        && headers.get_all(header::ORIGIN).iter().all(local_origin)
        && headers
            .get_all("sec-fetch-site")
            .iter()
            .all(|v| v == "same-origin" || v == "none")
}

/// A numeric `address[:port]`, with HTTP's default port.
fn authority(value: &str) -> Option<SocketAddr> {
    if let Ok(addr) = value.parse() {
        return Some(addr);
    }
    match value.strip_prefix('[').and_then(|v| v.strip_suffix(']')) {
        Some(v6) => Some((v6.parse::<Ipv6Addr>().ok()?, 80).into()),
        None => Some((value.parse::<Ipv4Addr>().ok()?, 80).into()),
    }
}

async fn route(request: Request, jobs: &Jobs) -> Response {
    let Some(path) = request.uri().path().strip_prefix("/debug/pprof") else {
        return text(StatusCode::NOT_FOUND, "Not found\n");
    };
    let allow = match path {
        "" | "/" => "GET, HEAD",
        "/symbol" => "GET, POST",
        "/profile" => "GET, POST, PUT, PATCH",
        _ => return text(StatusCode::NOT_FOUND, "Unknown profile\n"),
    };
    if !allow.split(", ").any(|method| request.method() == method) {
        let refused = text(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed\n");
        return ([(header::ALLOW, allow)], refused).into_response();
    }
    if request.uri().query().is_some_and(|query| query.len() > MAX_QUERY_BYTES) {
        return text(StatusCode::URI_TOO_LONG, "Query too long\n");
    }
    match path {
        // Go 1.26 ServeMux (CLIProxyAPI v8.0.35's release toolchain) answers 307.
        "" => (StatusCode::TEMPORARY_REDIRECT, [(header::LOCATION, "/debug/pprof/")]).into_response(),
        "/" => Html(INDEX).into_response(),
        "/symbol" => jobs.symbol(request).await,
        _ => jobs.profile(request).await,
    }
}

pub(super) fn text(status: StatusCode, message: impl Into<String>) -> Response {
    (status, [(header::X_CONTENT_TYPE_OPTIONS, "nosniff")], message.into()).into_response()
}
