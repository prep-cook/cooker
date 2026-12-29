//! Single HTTP/TLS and RESP listener with graceful HTTP drain.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, PoisonError};

use axum::Router;
use btls::ssl::{AlpnError, Ssl, SslAcceptor, SslFiletype, SslMethod, select_next_proto};
use ck_config::Config;
use socket2::{Domain, Socket, Type};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use super::{http2, resp, tls::Tls};
use crate::management::api::Management;

/// The host a start with `config` listens on. The Docker image sets `CK_LISTEN_ALL=1`: in a
/// container, loopback would refuse the published port.
pub fn host(config: &Config) -> &str {
    config.listen_host(std::env::var("CK_LISTEN_ALL").is_ok_and(|v| v == "1"))
}

/// Binds like Go's `net.Listen("tcp", host:port)`. An empty host is one dual-stack socket
/// on `[::]` with `IPV6_V6ONLY` cleared, falling back to `0.0.0.0` only when the host has
/// no usable IPv6. Other errors, such as the port being in use, are returned.
pub fn bind(host: &str, port: u16) -> io::Result<std::net::TcpListener> {
    if !host.is_empty() {
        let mut failure = io::Error::new(io::ErrorKind::InvalidInput, "the host has no address");
        for addr in (host, port).to_socket_addrs()? {
            match listen(Domain::for_address(addr), addr, false) {
                Ok(listener) => return Ok(listener),
                Err(e) => failure = e,
            }
        }
        return Err(failure);
    }
    match listen(Domain::IPV6, SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)), true) {
        Err(e) if no_ipv6(&e) => listen(Domain::IPV4, SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)), false),
        other => other,
    }
}

/// The host has no usable IPv6: the address family is unsupported or `::` cannot be
/// assigned. Windows reports Winsock codes, not the C runtime's errno values.
fn no_ipv6(e: &io::Error) -> bool {
    #[cfg(not(windows))]
    const EAFNOSUPPORT: i32 = libc::EAFNOSUPPORT;
    #[cfg(windows)]
    const EAFNOSUPPORT: i32 = 10047; // WSAEAFNOSUPPORT
    e.kind() == io::ErrorKind::AddrNotAvailable || e.raw_os_error() == Some(EAFNOSUPPORT)
}

fn listen(domain: Domain, addr: SocketAddr, dual_stack: bool) -> io::Result<std::net::TcpListener> {
    let socket = Socket::new(domain, Type::STREAM, None)?;
    if dual_stack {
        socket.set_only_v6(false)?;
    }
    // Go sets SO_REUSEADDR except on Windows, where it would let another socket bind a
    // port already in use (net/sockopt_windows.go).
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    // Connections that wait to be accepted; past it a client's next try comes a second later.
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

#[cfg(all(test, unix))]
#[test]
fn only_missing_ipv6_falls_back_to_ipv4() {
    assert!(no_ipv6(&io::Error::from_raw_os_error(libc::EAFNOSUPPORT)));
    assert!(no_ipv6(&io::Error::from_raw_os_error(libc::EADDRNOTAVAIL)));
    assert!(!no_ipv6(&io::Error::from_raw_os_error(libc::EADDRINUSE)));
    assert!(!no_ipv6(&io::Error::from_raw_os_error(libc::EACCES)));
}

/// ALPN offer in wire form, in Go's order (`NextProtos: {"h2", "http/1.1"}`); the
/// server's preference wins, as in Go's `negotiateALPN`.
const ALPN: &[u8] = b"\x02h2\x08http/1.1";

/// Go `muxSniffDeadline`: a connection must finish its handshake and send its first
/// byte, or its HTTP/2 preface, within this.
const HANDSHAKE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long an HTTP/1.1 connection may take to deliver a whole request head. The wait of a
/// kept-alive connection for its next request counts too, so this is longer than the 90 s
/// after which common client pools drop an idle connection: a client does not reuse one
/// just as the server closes it. An HTTP/2 connection may have no stream for as long.
const HEAD_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// The length of the client's HTTP/2 connection preface.
const H2_PREFACE: usize = 24;

/// Go's TLS setup in `Server.Start`: `None` when `server.tls.enable` is off; an error,
/// worded as Go's, when the certificate or key path is empty or the pair does not load.
// ponytail: load failures carry BoringSSL's reason, not Go's `tls.LoadX509KeyPair`
// text; the "failed to start HTTPS server: " prefix and the startup abort match.
pub fn tls_acceptor(cfg: &Config) -> anyhow::Result<Option<Arc<SslAcceptor>>> {
    let ck_config::Tls { enabled, cert, key } = cfg.tls();
    if !enabled {
        return Ok(None);
    }
    if cert.is_empty() || key.is_empty() {
        anyhow::bail!("failed to start HTTPS server: tls.cert or tls.key is empty");
    }
    let fail = |e: &dyn std::fmt::Display| anyhow::anyhow!("failed to start HTTPS server: {e}");
    let read = |path: &str| std::fs::read(path).map_err(|e| fail(&format!("open {path}: {e}")));
    // Read first so a missing file reports the path, as Go's os.ReadFile error does.
    read(cert)?;
    read(key)?;
    let mut builder = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).map_err(|e| fail(&e))?;
    builder.set_certificate_chain_file(cert).map_err(|e| fail(&e))?;
    builder
        .set_private_key_file(key, SslFiletype::PEM)
        .map_err(|e| fail(&e))?;
    builder
        .check_private_key()
        .map_err(|_| fail(&"tls: private key does not match public key"))?;
    // Go `negotiateALPN`: a client offering ALPN without a common protocol fails the
    // handshake with no_application_protocol; one offering none gets no protocol.
    builder.set_alpn_select_callback(|_, client| select_next_proto(ALPN, client).ok_or(AlpnError::ALERT_FATAL));
    Ok(Some(Arc::new(builder.build())))
}

/// How long a connection may take to send the end of a response that the shutdown cut, and
/// how much longer than the responses management waits for its own work.
pub(crate) const CLOSE_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(crate) struct CallbackEndpoint {
    pub(crate) local: SocketAddr,
    pub(crate) tls: bool,
    pub(crate) ipv6_only: bool,
}

struct CallbackListener<'a>(&'a Management);

impl Drop for CallbackListener<'_> {
    fn drop(&mut self) {
        self.0
            .callback_listener
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
    }
}

/// Serve HTTP and management RESP on the same socket. On shutdown, stop accepting,
/// cancel protocol detection and RESP, and gracefully drain accepted HTTP exchanges until
/// the runtime cuts them; a connection still open `CLOSE_WITHIN` later is dropped.
pub async fn serve(
    listener: TcpListener,
    app: Router,
    tls: Option<Arc<SslAcceptor>>,
    management: Arc<Management>,
    shutdown: impl std::future::Future<Output = ()>,
) -> io::Result<()> {
    let local = listener.local_addr()?;
    let ipv6_only = local.is_ipv6() && socket2::SockRef::from(&listener).only_v6()?;
    *management
        .callback_listener
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(CallbackEndpoint {
        local,
        tls: tls.is_some(),
        ipv6_only,
    });
    let callback = CallbackListener(&management);
    let work = TaskTracker::new();
    let stop = CancellationToken::new();
    let _stop_on_drop = stop.clone().drop_guard();
    let close = CancellationToken::new();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            () = management.transport_stop.cancelled() => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    go_socket_defaults(&stream);
                    let connection = route(stream, peer, app.clone(), tls.clone(), management.clone(), stop.clone());
                    work.spawn(close.clone().run_until_cancelled_owned(connection));
                }
                Err(error) if is_connection_error(&error) => {},
                Err(error) => {
                    tracing::error!(%error, "accept error");
                    tokio::select! {
                        () = &mut shutdown => break,
                        () = management.transport_stop.cancelled() => break,
                        () = tokio::time::sleep(std::time::Duration::from_secs(1)) => {},
                    }
                }
            }
        }
    }
    drop(callback);
    drop(listener);
    stop.cancel();
    work.close();
    if management
        .rt
        .response_cut
        .run_until_cancelled(work.wait())
        .await
        .is_none()
    {
        let _ = tokio::time::timeout(CLOSE_WITHIN, work.wait()).await;
        close.cancel();
        work.wait().await;
    }
    Ok(())
}

async fn route(
    stream: TcpStream,
    peer: SocketAddr,
    app: Router,
    tls: Option<Arc<SslAcceptor>>,
    management: Arc<Management>,
    stop: CancellationToken,
) {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_DEADLINE;
    let Some(acceptor) = tls else {
        let mut first = [0];
        if !matches!(stop.run_until_cancelled(tokio::time::timeout_at(deadline, stream.peek(&mut first))).await, Some(Ok(Ok(n))) if n != 0)
        {
            return;
        }
        if resp::is_resp_prefix(first[0]) {
            stop.run_until_cancelled(resp::serve(stream, peer, management)).await;
        } else {
            serve_http1(stream, peer, app, false, stop).await;
        }
        return;
    };
    let Some(Some(mut tls)) = stop
        .run_until_cancelled(handshake(&acceptor, stream, peer, deadline))
        .await
    else {
        return;
    };
    let h2 = match tls.ssl().selected_alpn_protocol() {
        Some(b"h2") => true,
        Some(b"http/1.1") => return serve_http1(tls, peer, app, true, stop).await,
        _ => false,
    };
    // Hyper waits for the rest of a preface without a limit, so all of it is read here.
    let mut first = vec![0_u8; if h2 { H2_PREFACE } else { 1 }];
    let read = tokio::io::AsyncReadExt::read_exact(&mut tls, &mut first);
    let read = stop.run_until_cancelled(tokio::time::timeout_at(deadline, read)).await;
    if !matches!(read, Some(Ok(Ok(_)))) {
        return;
    }
    let is_resp = !h2 && resp::is_resp_prefix(first[0]);
    let io = Prefixed {
        first: first.into(),
        inner: tls,
    };
    if is_resp {
        stop.run_until_cancelled(resp::serve(io, peer, management)).await;
    } else if h2 {
        let io = hyper_util::rt::TokioIo::new(io);
        let result = http2::serve(io, http_service(peer, app, true), HEAD_DEADLINE, stop).await;
        trace_connection_error(peer, result);
    } else {
        serve_http1(io, peer, app, true, stop).await;
    }
}

/// A stream whose first bytes were already read (Go `bufferedConn`).
struct Prefixed<I> {
    first: bytes::Bytes,
    inner: I,
}

impl<I: tokio::io::AsyncRead + Unpin> tokio::io::AsyncRead for Prefixed<I> {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let ready = this.first.len().min(buf.remaining());
        if ready > 0 {
            buf.put_slice(&this.first.split_to(ready));
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<I: tokio::io::AsyncWrite + Unpin> tokio::io::AsyncWrite for Prefixed<I> {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

pub(crate) fn is_connection_error(e: &std::io::Error) -> bool {
    use std::io::ErrorKind::{ConnectionAborted, ConnectionRefused, ConnectionReset};
    matches!(e.kind(), ConnectionRefused | ConnectionAborted | ConnectionReset)
}

/// Go's accepted TCP connections: `TCP_NODELAY` and keep-alive probes after 15 s idle,
/// every 15 s, 9 times (net `newTCPConn`, `defaultTCPKeepAlive*`).
fn go_socket_defaults(stream: &TcpStream) {
    let _ = stream.set_nodelay(true);
    let interval = std::time::Duration::from_secs(15);
    let keepalive = socket2::TcpKeepalive::new().with_time(interval).with_interval(interval);
    #[cfg(any(target_os = "linux", target_os = "macos", target_os = "freebsd"))]
    let keepalive = keepalive.with_retries(9);
    let _ = socket2::SockRef::from(stream).set_tcp_keepalive(&keepalive);
}

/// The TLS handshake within Go's sniff deadline; failures close the connection.
async fn handshake(
    acceptor: &SslAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
    deadline: tokio::time::Instant,
) -> Option<tokio_btls::SslStream<TcpStream>> {
    let ssl = Ssl::new(acceptor.context()).ok()?;
    let mut tls = tokio_btls::SslStream::new(ssl, stream).ok()?;
    match tokio::time::timeout_at(deadline, std::pin::Pin::new(&mut tls).accept()).await {
        Ok(Ok(())) => Some(tls),
        Ok(Err(e)) => {
            tracing::debug!(%peer, "TLS handshake error: {e}");
            None
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            None
        }
    }
}

fn http_service(
    peer: SocketAddr,
    app: Router,
    tls: bool,
) -> impl hyper::service::Service<
    hyper::Request<hyper::body::Incoming>,
    Response = axum::response::Response,
    Error = std::convert::Infallible,
    Future: Send,
> {
    hyper::service::service_fn(move |mut req: hyper::Request<hyper::body::Incoming>| {
        req.extensions_mut().insert(axum::extract::ConnectInfo(peer));
        if tls {
            req.extensions_mut().insert(Tls);
        }
        let mut app = app.clone();
        tower::Service::call(&mut app, req.map(axum::body::Body::new))
    })
}

/// Serves HTTP/1.1 with upgrades, draining accepted exchanges on shutdown.
async fn serve_http1<I>(io: I, peer: SocketAddr, app: Router, tls: bool, stop: CancellationToken)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let connection = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEAD_DEADLINE)
        .serve_connection(hyper_util::rt::TokioIo::new(io), http_service(peer, app, tls))
        .with_upgrades();
    tokio::pin!(connection);
    let result = tokio::select! {
        result = &mut connection => result,
        () = stop.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    trace_connection_error(peer, result);
}

fn trace_connection_error(peer: SocketAddr, result: hyper::Result<()>) {
    if let Err(e) = result {
        tracing::trace!(%peer, "connection error: {e}");
    }
}

#[cfg(test)]
#[path = "listener_tests.rs"]
mod tests;
