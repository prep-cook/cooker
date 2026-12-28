//! Sending a request and reporting its failure.

use super::*;

/// How one request hop is sent: its client, and an exact header order for Claude's
/// native transport (`None` is Go net/http's order). Go's `http.Client` picks the
/// round tripper per hop, so a redirect can change both.
pub struct Route {
    pub client: wreq::Client,
    pub order: Option<Vec<String>>,
}

/// A response with Go net/http semantics: the body is decoded only for gzip the
/// transport requested itself, and is never framed or buffered here.
pub struct Upstream {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: BoxStream<'static, Result<Bytes, ExecError>>,
}

/// Largest error body kept from an upstream rejection.
// ponytail: Go reads error bodies without a bound; 16 MiB keeps a hostile upstream from
// exhausting a small VPS while covering any real provider error.
pub const MAX_ERROR_BODY: usize = 16 << 20;

fn body_error(_: std::io::Error) -> ExecError {
    ExecError::local(502, FailureScope::Transport, "upstream request failed")
}

/// POSTs `body` the way Go's `http.Client.Do` does, following redirects itself: at
/// most ten requests, 301/302/303 turn a POST into a body-less GET, 307/308 resend the
/// body, the initial headers are copied to every hop, a custom Host survives only relative
/// redirects, and the previous URL becomes `Referer`. Unlike Go, a request that carries a
/// credential, or would resend its body, fails when it is redirected to another scheme, host
/// or port. `timeout` bounds
/// the exchange.
pub async fn send(
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
    body: impl Into<Bytes>,
    timeout: Option<std::time::Duration>,
) -> Result<Upstream, ExecError> {
    request(client, wreq::Method::POST, url, headers, Some(body.into()), timeout).await
}

/// [`send`] for any method: `http.NewRequest(method, url, body)` then `Client.Do`, with
/// Go's redirect rules for that method (a GET follows 301-303 and 307/308 as a GET).
/// `None` is Go's nil body.
pub async fn request(
    client: &wreq::Client,
    method: wreq::Method,
    url: &str,
    headers: GoHeaders,
    body: Option<Bytes>,
    timeout: Option<std::time::Duration>,
) -> Result<Upstream, ExecError> {
    let route = |_: &url::Url| {
        Ok(Route {
            client: client.clone(),
            order: None,
        })
    };
    send_request(&route, method, url, headers, body, timeout).await
}

/// [`send`] with the client and header order chosen per hop. With `timing`, the
/// exchange reports its stages to the attempt's usage record ([`UpstreamStage`]).
pub async fn send_routed(
    route: &(dyn Fn(&url::Url) -> Result<Route, ExecError> + Sync),
    url: &str,
    headers: GoHeaders,
    body: Bytes,
    timeout: Option<std::time::Duration>,
    timing: Option<&UsageSink>,
) -> Result<Upstream, ExecError> {
    let raw = exchange(
        route,
        wreq::Method::POST,
        url,
        headers,
        Some(body),
        timeout,
        true,
        timing,
        None,
    )
    .await;
    upstream(raw)
}

/// [`send_routed`] for any method. `None` is Go's nil body: no body and no
/// Content-Length (management `api-call`).
pub async fn send_request(
    route: &(dyn Fn(&url::Url) -> Result<Route, ExecError> + Sync),
    method: wreq::Method,
    url: &str,
    headers: GoHeaders,
    body: Option<Bytes>,
    timeout: Option<std::time::Duration>,
) -> Result<Upstream, ExecError> {
    upstream(exchange(route, method, url, headers, body, timeout, true, None, None).await)
}

/// A job submission reports when failover could create a second job.
pub(crate) async fn send_submission(
    route: &(dyn Fn(&url::Url) -> Result<Route, ExecError> + Sync),
    url: &str,
    headers: GoHeaders,
    body: Bytes,
    usage: &UsageSink,
) -> Result<Upstream, ExecError> {
    upstream(
        exchange(
            route,
            wreq::Method::POST,
            url,
            headers,
            Some(body),
            None,
            true,
            None,
            Some(usage),
        )
        .await,
    )
}

/// What [`send_request`] makes of an exchange: errors and body errors sanitised.
pub(super) fn upstream(raw: Result<RawUpstream, SendError>) -> Result<Upstream, ExecError> {
    raw.map(RawUpstream::sanitized).map_err(sanitize)
}

/// The error [`send_request`] reports for a [`SendError`].
pub(crate) fn sanitize(error: SendError) -> ExecError {
    match error {
        SendError::Transport { error, .. } => crate::upstream::transport_error(error),
        SendError::Local { error, .. } => error,
        SendError::Timeout { .. } => crate::upstream::transport_failure("local_timeout"),
    }
}

/// Why [`send_request_raw`] failed: the transport's own error (which may name the URL,
/// so callers decide what to show), a locally generated one, or `Timeout`: the
/// deadline passed before a hop was sent, so nothing was sent, and callers report it
/// as they report the transport's own timeout. `url` is the URL Go's client names in
/// its `*url.Error`: the failing hop (the caller's URL as written for the first
/// request), or the rejected `Location` when the redirect limit is hit.
// ponytail: wreq has no public constructor for its timeout error, so `Timeout` cannot be
// a `Transport`; each renderer repeats what it makes of one. Fold it into `Transport`
// if wreq ever exposes that constructor.
pub enum SendError {
    Transport {
        error: wreq::Error,
        url: String,
    },
    Local {
        error: ExecError,
        url: String,
        /// The provider's status if its redirect could not be followed.
        redirect_status: Option<u16>,
    },
    Timeout {
        url: String,
    },
}

impl SendError {
    pub(super) fn local(error: ExecError, url: &str, redirect_status: Option<u16>) -> Self {
        Self::Local {
            error,
            url: url.to_owned(),
            redirect_status,
        }
    }
}

impl std::fmt::Debug for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (name, error, url) = match self {
            Self::Transport { error, url } => ("Transport", Some(format!("{error:?}")), url),
            Self::Local { error, url, .. } => ("Local", Some(format!("{error:?}")), url),
            Self::Timeout { url } => ("Timeout", None, url),
        };
        let mut out = f.debug_struct(name);
        if let Some(error) = error {
            out.field("error", &crate::redact::urls_in(&error));
        }
        out.field("url", &crate::redact::url(url)).finish()
    }
}

/// [`Upstream`] with the transport's raw body errors and the response's protocol
/// version (Go's response reader keeps framing headers by version).
pub struct RawUpstream {
    pub status: u16,
    pub version: http::Version,
    pub headers: HeaderMap,
    pub body: BoxStream<'static, Result<Bytes, std::io::Error>>,
}

impl RawUpstream {
    /// The [`Upstream`] [`send_request`] returns: body errors sanitised.
    fn sanitized(self) -> Upstream {
        Upstream {
            status: self.status,
            headers: self.headers,
            body: self.body.map(|r| r.map_err(body_error)).boxed(),
        }
    }

    /// [`Self::sanitized`] for a body read line by line, as Go's `bufio.Scanner` reads
    /// it: a body the upstream ended early fails with the scanner's `unexpected EOF`;
    /// every other read failure keeps `upstream request failed`.
    // ponytail: Go names resets and timeouts by their own error text, which can carry
    // the upstream URL; those keep this crate's generic text.
    pub(super) fn scanned(self) -> Upstream {
        let map = |error: std::io::Error| {
            if ended_early(&error) {
                ExecError::local(502, FailureScope::Transport, "unexpected EOF")
            } else {
                body_error(error)
            }
        };
        Upstream {
            status: self.status,
            headers: self.headers,
            body: self.body.map(move |r| r.map_err(map)).boxed(),
        }
    }
}

/// Whether a body read failed because the upstream ended the body before its length or
/// final chunk (the transport's `UnexpectedEof`, Go's `io.ErrUnexpectedEOF`), rather
/// than a reset or a timeout.
fn ended_early(error: &std::io::Error) -> bool {
    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if current
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)
        {
            return true;
        }
        cause = current.source();
    }
    false
}

/// [`send_request`] without error sanitising, for callers that report Go's own error
/// text (the declarative quota probe).
pub async fn send_request_raw(
    route: &(dyn Fn(&url::Url) -> Result<Route, ExecError> + Sync),
    method: wreq::Method,
    url: &str,
    headers: GoHeaders,
    body: Option<Bytes>,
    timeout: Option<std::time::Duration>,
) -> Result<RawUpstream, SendError> {
    exchange(route, method, url, headers, body, timeout, true, None, None).await
}

/// [`send`] for a response body the caller reads line by line: a body cut short fails
/// with Go's `unexpected EOF` ([`RawUpstream::scanned`]).
pub async fn send_scanned(
    client: &wreq::Client,
    url: &str,
    headers: GoHeaders,
    body: Bytes,
    timeout: Option<std::time::Duration>,
) -> Result<Upstream, ExecError> {
    let route = |_: &url::Url| {
        Ok(Route {
            client: client.clone(),
            order: None,
        })
    };
    exchange(
        &route,
        wreq::Method::POST,
        url,
        headers,
        Some(body),
        timeout,
        true,
        None,
        None,
    )
    .await
    .map(RawUpstream::scanned)
    .map_err(sanitize)
}

/// [`request`] without following redirects: a client whose `CheckRedirect` returns
/// `http.ErrUseLastResponse` hands back the first answer, 3xx included. Untimed: it
/// reports no stages (Antigravity's grounding redirects).
pub async fn request_once(
    client: &wreq::Client,
    method: wreq::Method,
    url: &str,
    headers: GoHeaders,
    body: Option<Bytes>,
    timeout: Option<std::time::Duration>,
) -> Result<Upstream, ExecError> {
    let route = |_: &url::Url| {
        Ok(Route {
            client: client.clone(),
            order: None,
        })
    };
    upstream(exchange(&route, method, url, headers, body, timeout, false, None, None).await)
}

#[tokio::test]
async fn transport_logs_classify_failures_without_exposing_the_url() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}/private-path", socket.local_addr().unwrap());
    let client = wreq::Client::builder().no_proxy().build().unwrap();
    let check = |failure, cause: &str| {
        let capture = crate::kimi_fixture::LogCapture::default();
        let _guard = capture.install();
        let error = sanitize(failure);
        assert_eq!((error.status, error.scope), (502, FailureScope::Transport));
        assert_eq!(error.body, "upstream request failed");
        let logs = capture.0.lock().unwrap().concat();
        assert!(logs.contains(&format!("cause={cause:?}")), "{logs}");
        assert!(!logs.contains("private-path"));
    };
    let transport = |error| SendError::Transport {
        error,
        url: url.clone(),
    };
    check(transport(client.get(&url).send().await.unwrap_err()), "connect");
    // A listening socket without a responder lets the request time out after connecting.
    let _listener = socket.listen(1).unwrap();
    let request = client.get(&url).timeout(std::time::Duration::from_millis(50));
    check(transport(request.send().await.unwrap_err()), "timeout");
    check(SendError::Timeout { url }, "local_timeout");
}
