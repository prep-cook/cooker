//! One request and response exchange and the connections it dials.

use std::cell::Cell;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};

use super::*;

/// One request and, with `follow_redirects`, the redirects it is answered with, as
/// Go's `Client.Do`, except that a request which carries a credential fails instead of
/// leaving its origin; without, the first answer, 3xx included. With `timing`, the
/// exchange reports its stages to the attempt's usage record ([`UpstreamStage`]).
#[allow(clippy::too_many_arguments)]
pub(super) async fn exchange(
    route: &(dyn Fn(&url::Url) -> Result<Route, ExecError> + Sync),
    method: wreq::Method,
    url: &str,
    headers: GoHeaders,
    body: Option<Bytes>,
    timeout: Option<std::time::Duration>,
    follow_redirects: bool,
    timing: Option<&UsageSink>,
    submission: Option<&UsageSink>,
) -> Result<RawUpstream, SendError> {
    let local = |error, url: &str| SendError::local(error, url, None);
    let invalid = || {
        local(
            ExecError::local(500, FailureScope::Request, "invalid upstream URL"),
            url,
        )
    };
    // GoHeaders::exact_target: Go's URL for the current hop and the target sent for it.
    // `current` then only routes the hop.
    let mut go = None;
    if headers.exact_target {
        let mut parsed = go_url::Escaped::parse(url).ok_or_else(invalid)?;
        parsed.remove_empty_port();
        let target = go_target(&parsed).ok_or_else(invalid)?;
        go = Some((parsed, target));
    }
    let routed = go.as_ref().map(|(_, target)| target.to_string());
    let initial = url::Url::parse(routed.as_deref().unwrap_or(url)).map_err(|_| invalid())?;
    let user_info = match &go {
        Some((url, _)) => url.basic_credentials().is_some(),
        None => !initial.username().is_empty() || initial.password().is_some(),
    };
    let explicit_referer = headers.get("Referer").map(str::to_owned);
    let mut current = initial.clone();
    // req.Host: the custom Host of the current hop, if any.
    let mut host = headers.get("Host").filter(|h| !h.is_empty()).map(str::to_owned);
    let mut method = method;
    // Go's redirect `includeBody` says whether a 301/302/303 has dropped the body; it
    // starts true even for a nil body.
    let has_body = body.is_some();
    let mut include_body = true;
    let body = body.unwrap_or_default();
    let mut hop_headers = headers.clone();
    let mut sent: u32 = 0;
    // Go's `Client.Timeout`: one deadline for every hop, taken before the first. Cost:
    // one `Instant` per request and one clock read per hop.
    // ponytail: wreq starts the body's share of a hop timeout afresh when the headers
    // arrive, so the final body can take up to that hop's budget again (the whole
    // exchange stays under twice `timeout`). Bounding it by the deadline needs a second
    // timer per response; add one if a caller ever reads long bodies under a timeout.
    let deadline = timeout.and_then(|t| std::time::Instant::now().checked_add(t));
    if let Some(timing) = timing {
        timing.upstream_stage(UpstreamStage::Started);
    }
    let (response, auto_gzip, dialled) = loop {
        // The URL Go's client reports for this hop.
        let hop_url = if sent == 0 { url.to_owned() } else { current.to_string() };
        let hop = route(&current).map_err(|e| local(e, &hop_url))?;
        let builder = match &go {
            Some((_, target)) => hop.client.request(method.clone(), target.clone()),
            None => hop.client.request(method.clone(), current.as_str()),
        }
        .redirect(wreq::redirect::Policy::none());
        // Go's standard transport (no exact order) speaks HTTP/2 wherever ALPN picks it.
        let go_transport = hop.order.is_none();
        let mut send_headers = hop_headers.clone();
        // Go `send`: the hop URL's user info becomes Basic auth unless the hop already
        // carries an Authorization header.
        if let Some((go_hop, _)) = &go
            && let Some(credentials) = go_hop.basic_credentials()
            && send_headers.get("Authorization").is_none_or(str::is_empty)
        {
            use base64::Engine as _;
            let encoded = base64::engine::general_purpose::STANDARD.encode(credentials);
            send_headers.set("Authorization", format!("Basic {encoded}"));
        }
        let (builder, auto_gzip) = send_headers.apply_gzip(
            builder,
            hop.order.as_deref(),
            method != wreq::Method::HEAD,
            go_transport && expects_http2(&current),
        );
        let sends_body = has_body && include_body && !body.is_empty();
        // A timed body is watched where the hop speaks HTTP/1.1: Claude's native
        // transport, and plain `http://`, which Go's transport never upgrades (no h2c).
        // ponytail: an `https://` hop on the standard transport may speak HTTP/2, where
        // wreq resends a request a graceful GOAWAY refused only if its body is a plain
        // one, so those hops report no `Connected` or `BodySent`. Watching them needs a
        // resendable watched body in wreq.
        let watched = timing.filter(|_| !go_transport || current.scheme() == "http");
        let builder = if let (true, Some(timing)) = (sends_body, watched) {
            builder.body(wreq::Body::wrap(TimedBody::new(body.clone(), timing.clone(), sent)))
        } else if sends_body {
            builder.body(body.clone())
        } else if matches!(method.as_str(), "POST" | "PUT" | "PATCH") {
            // transferWriter.shouldSendContentLength: these methods always carry a length,
            // so a nil or empty body still says Content-Length: 0.
            builder.header(http::header::CONTENT_LENGTH, "0")
        } else {
            builder
        };
        // Last, so the hop's setup counts too. Go sends nothing once the deadline has
        // passed; wreq would send even with a zero timeout: it polls the request before
        // its timer, which fires on a 1 ms tick.
        let builder = match deadline.map(|d| d.saturating_duration_since(std::time::Instant::now())) {
            Some(remaining) if remaining.is_zero() => return Err(SendError::Timeout { url: hop_url }),
            Some(remaining) => builder.timeout(remaining),
            None => builder,
        };
        // The hop goes out now: what an earlier hop measured no longer applies. Its
        // body reports nothing before the client polls it.
        if let Some(timing) = timing {
            timing.upstream_stage(UpstreamStage::Hop {
                hop: sent,
                body: sends_body,
            });
        }
        // A timed hop learns from the connection hook whether it dialled.
        let (response, dialled) = match (submission, timing) {
            (Some(usage), _) => (send_job_hop(builder, usage).await, false),
            (None, Some(_)) => send_timed_hop(builder).await,
            (None, None) => (builder.send().await, false),
        };
        let response = response.map_err(|error| SendError::Transport {
            error,
            url: hop_url.clone(),
        })?;
        if go_transport {
            remember_protocol(&current, response.version() == http::Version::HTTP_2);
        }
        sent += 1;
        let status = response.status().as_u16();
        // Go reads the header's bytes; a Go-URL hop takes any UTF-8 (escaped as Go does).
        let location = response
            .headers()
            .get(http::header::LOCATION)
            .and_then(|v| match go {
                Some(_) => std::str::from_utf8(v.as_bytes()).ok(),
                None => v.to_str().ok(),
            })
            .unwrap_or_default()
            .to_owned();
        if !follow_redirects || !matches!(status, 301 | 302 | 303 | 307 | 308) || location.is_empty() {
            break (response, auto_gzip, dialled);
        }
        let redirect = |error, url: &str| SendError::local(error, url, Some(status));
        // Go's `URL.Parse(loc)`; a Go-URL hop fails without a host ("no Host in request
        // URL") or where wreq would rewrite its target. The error names no part of it.
        let (next, next_go) = match &go {
            Some((base, _)) => {
                let resolved = base.join(&location).and_then(|next| {
                    let target = go_target(&next)?;
                    let routed = url::Url::parse(&target.to_string()).ok()?;
                    Some((routed, (next, target)))
                });
                let (next, next_go) = resolved.ok_or_else(|| {
                    redirect(
                        ExecError::local(500, FailureScope::Transport, "invalid redirect target"),
                        &hop_url,
                    )
                })?;
                (next, Some(next_go))
            }
            None => {
                let next = current.join(&location).map_err(|_| {
                    redirect(
                        // The text names no part of the location, which may carry
                        // credentials in its userinfo or query, as every capture would.
                        ExecError::local(500, FailureScope::Transport, "failed to parse Location header"),
                        &hop_url,
                    )
                })?;
                (next, None)
            }
        };
        if sent >= 10 {
            return Err(redirect(
                ExecError::local(500, FailureScope::Transport, "stopped after 10 redirects"),
                &location,
            ));
        }
        if (301..=303).contains(&status) {
            include_body = false;
            if method != wreq::Method::GET && method != wreq::Method::HEAD {
                method = wreq::Method::GET;
            }
        }
        // The next origin could read the body and any credential the request carries.
        let private = user_info || (sends_body && include_body);
        if origin(&next) != origin(&initial) && (private || carries_credential(&initial, &headers)) {
            return Err(redirect(
                ExecError::local(
                    502,
                    FailureScope::Transport,
                    "the upstream redirected a request with a credential or a body to another origin",
                ),
                &hop_url,
            ));
        }
        hop_headers = headers.clone();
        if !include_body {
            for name in [
                "Content-Encoding",
                "Content-Language",
                "Content-Location",
                "Content-Type",
            ] {
                hop_headers.take(name);
            }
        }
        // Only a relative Location keeps the current hop's custom Host (go.dev/issue/22233).
        hop_headers.take("Host");
        host = host.filter(|_| url::Url::parse(&location).is_err());
        if let Some(host) = &host {
            hop_headers.set("Host", host.clone());
        }
        hop_headers.take("Referer");
        if !(current.scheme() == "https" && next.scheme() == "http") {
            let referer = explicit_referer
                .clone()
                .or_else(|| go.as_ref().map(|(url, _)| url.referer()))
                .unwrap_or_else(|| {
                    let mut last = current.clone();
                    let _ = last.set_username("");
                    let _ = last.set_password(None);
                    last.to_string()
                });
            hop_headers.set("Referer", referer);
        }
        current = next;
        if next_go.is_some() {
            go = next_go;
        }
    };
    let status = response.status().as_u16();
    let version = response.version();
    let mut headers = response.headers().clone();
    let gzip = auto_gzip
        && headers
            .get(http::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("gzip"));
    let stream = response.bytes_stream().map(|r| r.map_err(std::io::Error::other));
    let stream = match timing {
        Some(timing) => {
            timing.upstream_stage(UpstreamStage::Headers { dialled });
            futures_util::future::Either::Left(Counted::new(stream, timing.clone()))
        }
        None => futures_util::future::Either::Right(stream),
    };
    let body = if gzip {
        headers.remove(http::header::CONTENT_ENCODING);
        headers.remove(http::header::CONTENT_LENGTH);
        let reader = tokio::io::BufReader::new(tokio_util::io::StreamReader::new(stream));
        let mut decoder = async_compression::tokio::bufread::GzipDecoder::new(reader);
        decoder.multiple_members(true);
        tokio_util::io::ReaderStream::new(decoder).boxed()
    } else {
        stream.boxed()
    };
    Ok(RawUpstream {
        status,
        version,
        headers,
        body,
    })
}

async fn send_timed_hop(builder: wreq::RequestBuilder) -> (wreq::Result<wreq::Response>, bool) {
    DIALLED
        .scope(Cell::new(false), async {
            let response = builder.send().await;
            (response, DIALLED.with(Cell::get))
        })
        .await
}

async fn send_job_hop(builder: wreq::RequestBuilder, usage: &UsageSink) -> wreq::Result<wreq::Response> {
    let mut send = pin!(builder.send());
    // The header deadline can drop the send before it returns a connect error. A dial
    // still pending on this poll means the request hasn't reached an HTTP connection.
    std::future::poll_fn(|cx| {
        CONNECTING.sync_scope(Cell::new(false), || {
            let result = send.as_mut().poll(cx);
            match &result {
                // A gateway timeout can hide a job that the origin accepted.
                Poll::Ready(Ok(response)) => {
                    let status = response.status();
                    usage.set_job_submitted(status.is_success() || matches!(status.as_u16(), 504 | 524));
                }
                Poll::Ready(Err(error)) => {
                    usage.set_job_submitted(!error.is_connect() && !error.is_proxy_connect());
                }
                Poll::Pending if !CONNECTING.with(Cell::get) => usage.set_job_submitted(true),
                Poll::Pending => {}
            }
            result
        })
    })
    .await
}

/// Whether a query parameter of `url` or a header holds a credential, by its name.
fn carries_credential(url: &url::Url, headers: &GoHeaders) -> bool {
    let holds = |name: &str, value: &str| {
        let name = name.to_ascii_lowercase().replace('-', "_");
        !value.is_empty()
            && name != "idempotency_key"
            && (ck_config::sensitive::name(&name)
                || matches!(name.as_str(), "key" | "cookie" | "cookie2")
                || ["_key", "_auth", "_authorization"]
                    .iter()
                    .any(|end| name.ends_with(end)))
    };
    url.query_pairs().any(|(name, value)| holds(&name, &value))
        || headers.pairs().iter().any(|(name, value)| {
            holds(name, value) || (!value.is_empty() && name.to_ascii_lowercase().ends_with("apikey"))
        })
}

// ---- exchange timings ------------------------------------------------------------
//
// Cost for a timed request (one with a usage record): a clock read and a lock of the
// attempt's record per stage, one boxed body per HTTP/1.1 hop, a task-local scope per
// hop, and an addition per response chunk; a request body piece costs a reference
// count. Untimed requests pay nothing here.

tokio::task_local! {
    /// Set by [`watch_connections`]' hook: the timed hop being sent dialled a
    /// connection.
    static DIALLED: Cell<bool>;
    /// Set on each poll that still waits for the connector. If a pooled connection wins,
    /// the pending dial moves to a background task and no longer sets this flag.
    static CONNECTING: Cell<bool>;
}

/// The connection hook of the clients that timed requests use (Claude's native client
/// and [`GoClients::timed`]): a timed request learns whether a connection was dialled
/// while it waited ([`UpstreamStage::Headers`]). The connector runs in the task that
/// sends the request until the connection is ready; a dial that loses to a pooled
/// connection finishes in the background and is not counted. wreq races the pool
/// against the whole new connection, its HTTP handshake included, so a dial that
/// finished can still lose to a pooled connection that came free: a dial does not say
/// which connection served the request, only its absence does (a pooled one).
///
/// Cost, on every request of a hooked client, timed or not: wreq type-erases a
/// connector stack with layers, so each request clones a few boxed services (also for a
/// pooled connection) and each dial boxes a few more futures. Other clients have no
/// hook and pay nothing.
// ponytail: a caller-built client (`ClaudeExecutor::with_client`, unit tests) has no
// hook, so its connections read as reused. Build clients through this function to time
// them.
pub(crate) fn watch_connections(builder: wreq::ClientBuilder) -> wreq::ClientBuilder {
    builder.connector_layer(Dials)
}

#[derive(Clone, Copy)]
struct Dials;

impl<S> tower::Layer<S> for Dials {
    type Service = Dialling<S>;
    fn layer(&self, inner: S) -> Dialling<S> {
        Dialling(inner)
    }
}

#[derive(Clone)]
struct Dialling<S>(pub(super) S);

impl<S: tower::Service<R>, R> tower::Service<R> for Dialling<S>
where
    S::Future: Unpin,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = Dial<S::Future>;

    fn poll_ready(&mut self, cx: &mut std::task::Context<'_>) -> std::task::Poll<Result<(), S::Error>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, target: R) -> Self::Future {
        Dial(self.0.call(target))
    }
}

struct Dial<F>(F);

impl<F: Future<Output = Result<T, E>> + Unpin, T, E> Future for Dial<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = Pin::new(&mut self.0).poll(cx);
        match &result {
            Poll::Pending => {
                let _ = CONNECTING.try_with(|connecting| connecting.set(true));
            }
            Poll::Ready(result) => dialled(result),
        }
        result
    }
}

pub(super) fn dialled<T, E>(result: &Result<T, E>) {
    if result.is_ok() {
        let _ = DIALLED.try_with(|dialled| dialled.set(true));
    }
}
