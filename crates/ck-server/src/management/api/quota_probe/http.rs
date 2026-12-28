//! Requests are checked before dialing. Only fixed descriptions of failures reach clients.

use std::collections::BTreeMap;
use std::io;

use ck_provider::endpoint_url::{self, GoUrl};
use ck_provider::proxy::SendError;

pub(super) fn preflight(
    url: &str,
    parsed: &GoUrl,
    headers: &BTreeMap<String, Vec<String>>,
) -> Result<(), &'static str> {
    if !matches!(parsed.scheme.as_str(), "http" | "https") {
        return Err("expected an HTTP or HTTPS URL");
    }
    for (name, values) in headers {
        if axum::http::header::HeaderName::from_bytes(name.as_bytes()).is_err() {
            return Err("invalid request header name");
        }
        if values
            .iter()
            .any(|value| axum::http::header::HeaderValue::from_str(value).is_err())
        {
            return Err("invalid request header value");
        }
    }
    if parsed.hostname.is_empty() && parsed.port.is_empty() {
        return Err("the request URL has no host");
    }
    if !endpoint_url::same_authority(url) {
        return Err("the request URL has an ambiguous host");
    }
    Ok(())
}

pub(super) fn send_cause(err: &SendError) -> &'static str {
    match err {
        SendError::Local { error, .. } => match error.body.as_ref() {
            b"invalid redirect target" => "invalid redirect target",
            b"failed to parse Location header" => "failed to parse Location header",
            b"stopped after 10 redirects" => "stopped after 10 redirects",
            b"the upstream redirected a request with a credential or a body to another origin" => {
                "the upstream redirected a request with a credential or a body to another origin"
            }
            _ => "the outbound request was refused",
        },
        SendError::Timeout { .. } => "request timed out",
        SendError::Transport { error, .. } if error.is_timeout() => "request timed out",
        SendError::Transport { error, .. } => {
            let mut error: &(dyn std::error::Error + 'static) = error;
            loop {
                if error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
                {
                    return "connection refused";
                }
                let Some(source) = error.source() else {
                    return "transport failure";
                };
                error = source;
            }
        }
    }
}

pub(super) fn body_cause(err: &io::Error) -> &'static str {
    let mut cause: &(dyn std::error::Error + 'static) = err;
    loop {
        let next = if let Some(io) = cause.downcast_ref::<io::Error>() {
            match io.kind() {
                io::ErrorKind::TimedOut => return "body read timed out",
                io::ErrorKind::UnexpectedEof => return "response body ended early",
                _ => io.get_ref().map(|inner| inner as &(dyn std::error::Error + 'static)),
            }
        } else {
            cause.source()
        };
        let Some(next) = next else { return "body read failed" };
        cause = next;
    }
}
