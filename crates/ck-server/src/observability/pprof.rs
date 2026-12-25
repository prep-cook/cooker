// Loopback addresses only, no `cmdline`, bounded requests, and a disable or address change
// cancels the old listener's work.
//! Optional, separate debug listener. One task owns the socket and follows config
//! publications; no API or management middleware runs here.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use ck_config::Config;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use crate::Runtime;
use crate::management::api::Management;
use crate::runtime::config_publication::ConfigChanges;

#[cfg(feature = "pprof")]
mod native;
#[cfg(not(feature = "pprof"))]
#[path = "pprof/native_off.rs"]
mod native;
mod routes;
#[cfg(test)]
mod tests;

const DEFAULT_ADDR: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8316);
/// Connections being served, including those of a listener that was just replaced.
const MAX_CONNECTIONS: usize = 16;
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// Reading one request head, one request body, or waiting for the next request.
const READ_TIMEOUT: Duration = Duration::from_secs(5);

/// The debug listener. Dropping it requests a stop; [`Self::shutdown`] also waits for
/// every connection and native job.
pub struct Server {
    stop: DropGuard,
    task: JoinHandle<()>,
    #[cfg(test)]
    faults: tokio::sync::mpsc::UnboundedSender<io::Error>,
}

impl Server {
    /// Follows `rt`'s configuration until `management` begins to shut down, which precedes
    /// the main listener's drain whichever way that listener is stopped.
    pub fn start(rt: &Runtime, management: &Management) -> Self {
        let work = TaskTracker::new();
        let jobs = native::Jobs::new(work.clone());
        Self::follow(rt.subscribe_config(), management.stopping.child_token(), work, jobs)
    }

    fn follow(mut changes: ConfigChanges, stop: CancellationToken, work: TaskTracker, jobs: native::Jobs) -> Self {
        #[cfg(test)]
        let (faults, injected) = tokio::sync::mpsc::unbounded_channel();
        let mut listener = Listener {
            wanted: None,
            live: None,
            exhausted: false,
            backoff: Duration::ZERO,
            retry_at: None,
            slots: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            stop: stop.clone(),
            work,
            jobs,
            #[cfg(test)]
            faults: injected,
        };
        let guard = stop.clone().drop_guard();
        let task = tokio::spawn(async move {
            // The registration view comes with the subscription, so startup cannot miss a reload.
            if !stop.is_cancelled() {
                listener.apply(&changes.current().config).await;
            }
            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    change = changes.next() => match change {
                        Some(change) => listener.apply(&change.config).await,
                        None => break,
                    },
                    accepted = listener.accept() => listener.accepted(accepted),
                }
            }
            listener.live = None;
            listener.work.close();
            listener.work.wait().await;
        });
        Self {
            stop: guard,
            task,
            #[cfg(test)]
            faults,
        }
    }

    /// Stops accepting, cancels requests and sampling, then waits for native work already
    /// running, which cannot be interrupted.
    pub async fn shutdown(self) {
        drop(self.stop);
        if let Err(error) = self.task.await {
            tracing::error!("pprof server task failed: {error}");
        }
    }
}

/// A bound socket. Dropping it closes the socket and cancels its connections.
struct Live {
    socket: TcpListener,
    addr: SocketAddr,
    revoked: CancellationToken,
    _revoke: DropGuard,
}

struct Listener {
    wanted: Option<SocketAddr>,
    live: Option<Live>,
    /// Descriptors or memory ran out: stay closed until the process restarts.
    exhausted: bool,
    backoff: Duration,
    retry_at: Option<Instant>,
    slots: Arc<Semaphore>,
    stop: CancellationToken,
    /// Every connection and native job, whichever socket it came from.
    work: TaskTracker,
    jobs: native::Jobs,
    #[cfg(test)]
    faults: tokio::sync::mpsc::UnboundedReceiver<io::Error>,
}

impl Listener {
    async fn apply(&mut self, config: &Config) {
        let wanted = settings(config);
        if wanted == self.wanted && self.live.is_some() {
            return;
        }
        self.live = None;
        self.wanted = wanted;
        let Some(addr) = wanted.filter(|_| !self.exhausted) else {
            return;
        };
        match bind(addr).await {
            Ok((socket, addr)) => {
                tracing::info!("pprof server starting on {addr}");
                let revoked = self.stop.child_token();
                self.live = Some(Live {
                    socket,
                    addr,
                    _revoke: revoked.clone().drop_guard(),
                    revoked,
                });
                self.backoff = Duration::ZERO;
                self.retry_at = None;
            }
            // Only a later publication tries again.
            Err(error) => self.failed(&error),
        }
    }

    async fn accept(&mut self) -> io::Result<(TcpStream, SocketAddr)> {
        let Some(live) = &self.live else {
            return std::future::pending().await;
        };
        if let Some(at) = self.retry_at {
            tokio::time::sleep_until(at).await;
        }
        #[cfg(test)]
        if let Ok(error) = self.faults.try_recv() {
            return Err(error);
        }
        live.socket.accept().await
    }

    fn accepted(&mut self, accepted: io::Result<(TcpStream, SocketAddr)>) {
        match accepted {
            Ok((stream, peer)) => {
                self.backoff = Duration::ZERO;
                self.retry_at = None;
                self.serve(stream, peer);
            }
            Err(error) if is_transient(&error) => {
                self.backoff = (self.backoff * 2).clamp(Duration::from_millis(5), Duration::from_secs(1));
                self.retry_at = Some(Instant::now() + self.backoff);
                tracing::error!("pprof accept failed: {error}; retrying in {:?}", self.backoff);
            }
            Err(error) => {
                self.live = None;
                self.failed(&error);
            }
        }
    }

    fn failed(&mut self, error: &io::Error) {
        self.exhausted |= is_exhaustion(error);
        tracing::error!("pprof server failed: {error}");
    }

    /// Serves one connection, or closes it when all slots are taken.
    fn serve(&self, stream: TcpStream, peer: SocketAddr) {
        let (Some(live), Ok(slot)) = (&self.live, self.slots.clone().try_acquire_owned()) else {
            return;
        };
        let (bound, revoked, jobs) = (live.addr, live.revoked.clone(), self.jobs.clone());
        self.work.spawn(async move {
            let _slot = slot;
            let service = hyper::service::service_fn(move |request: hyper::Request<hyper::body::Incoming>| {
                let jobs = jobs.clone();
                async move { Ok::<_, Infallible>(routes::respond(request.map(Body::new), peer, bound, &jobs).await) }
            });
            let connection = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(READ_TIMEOUT)
                .max_buf_size(MAX_HEADER_BYTES)
                .serve_connection(TokioIo::new(stream), service);
            // Dropping the connection cancels its request, so no result is delivered.
            tokio::select! {
                biased;
                () = revoked.cancelled() => {},
                _ = connection => {},
            }
        });
    }
}

async fn bind(addr: SocketAddr) -> io::Result<(TcpListener, SocketAddr)> {
    let socket = TcpListener::bind(addr).await?;
    let addr = socket.local_addr()?;
    Ok((socket, addr))
}

fn is_transient(error: &io::Error) -> bool {
    use io::ErrorKind::{ConnectionAborted, ConnectionReset, Interrupted, TimedOut, WouldBlock};
    matches!(
        error.kind(),
        ConnectionAborted | ConnectionReset | Interrupted | TimedOut | WouldBlock
    )
}

fn is_exhaustion(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOMEM | libc::ENOBUFS)
    )
}

/// The address to listen on: `None` when disabled or when the address is not a numeric
/// loopback one.
fn settings(config: &Config) -> Option<SocketAddr> {
    let pprof = config.document.get("observability")?.get("pprof")?;
    if pprof.get("enable")?.as_bool() != Some(true) {
        return None;
    }
    let addr = pprof.get("addr").and_then(|v| v.as_str()).unwrap_or("").trim();
    if addr.is_empty() {
        return Some(DEFAULT_ADDR);
    }
    let addr = addr.parse().ok().filter(|addr: &SocketAddr| addr.ip().is_loopback());
    if addr.is_none() {
        tracing::error!("observability.pprof.addr is not a numeric loopback address with a port; pprof stays off");
    }
    addr
}
