//! The loopback-port listener that redirects a provider callback to the main one.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::PoisonError;
use std::time::Duration;

use super::Management;
use crate::net::listener::{CallbackEndpoint, is_connection_error};

/// A running callback forwarder (Go `callbackForwarder`).
pub(crate) struct Forwarder {
    id: u64,
    task: tokio::task::JoinHandle<()>,
}

/// Go `startCallbackForwarder`: `<port>` on [`bind_address`] redirects every request to
/// the main listener's provider callback. A forwarder already on that port is stopped
/// (and its listener released) first. Errors carry Go's message for the 500 answer.
pub(super) async fn start_forwarder(state: &Management, port: u16, path: &str) -> Result<u64, &'static str> {
    let endpoint = state
        .callback_listener
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .ok_or("callback server unavailable")?;
    let target = callback_target(endpoint, path);
    let previous = state
        .forwarders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&port);
    if let Some(previous) = previous {
        previous.task.abort();
        let _ = previous.task.await;
    }
    let address = bind_address(endpoint.local.ip());
    let listener = tokio::net::TcpListener::bind((address, port))
        .await
        .map_err(|_| "failed to start callback server")?;
    let work = state.work.clone();
    let stopping = state.stopping.clone();
    let task = state.work.spawn(async move {
        loop {
            let (stream, _) = tokio::select! {
                biased;
                () = stopping.cancelled() => return,
                accepted = next_accepted(|| listener.accept()) => accepted,
            };
            let (stopping, target) = (stopping.clone(), target.clone());
            work.spawn(async move {
                tokio::select! {
                    biased;
                    () = stopping.cancelled() => {},
                    () = forward(stream, target) => {},
                }
            });
        }
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    state
        .forwarders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(port, Forwarder { id, task });
    Ok(id)
}

fn callback_target(endpoint: CallbackEndpoint, path: &str) -> String {
    let mut local = endpoint.local;
    // A forwarded port may be reachable only over IPv4 loopback.
    if local.ip().is_unspecified() {
        local.set_ip(if endpoint.ipv6_only {
            Ipv6Addr::LOCALHOST.into()
        } else {
            Ipv4Addr::LOCALHOST.into()
        });
    }
    let scheme = if endpoint.tls { "https" } else { "http" };
    format!("{scheme}://{local}{path}")
}

/// Do not expose the provider's forwarding port remotely for a loopback-only server.
fn bind_address(ip: IpAddr) -> Ipv4Addr {
    if ip.to_canonical().is_loopback() {
        Ipv4Addr::LOCALHOST
    } else {
        Ipv4Addr::UNSPECIFIED
    }
}

/// The next connection. An accept error does not end the listener: it is waited out as
/// the main listener does.
async fn next_accepted<T, F: Future<Output = io::Result<T>>>(mut accept: impl FnMut() -> F) -> T {
    loop {
        match accept().await {
            Ok(accepted) => return accepted,
            Err(error) if is_connection_error(&error) => {}
            Err(error) => {
                tracing::error!(%error, "accept error");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

const FORWARD_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_REQUEST_HEAD: usize = 16 << 10;

/// One forwarder connection with Go's server deadlines (`ReadHeaderTimeout` and
/// `WriteTimeout`, 5 s each): read the request head, answer with the redirect, close.
async fn forward(mut stream: tokio::net::TcpStream, target: String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::new();
    let read = tokio::time::timeout(FORWARD_TIMEOUT, async {
        let mut buf = [0u8; 2048];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < MAX_REQUEST_HEAD {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            head.extend_from_slice(&buf[..n]);
        }
        Ok::<_, std::io::Error>(())
    })
    .await;
    if !matches!(read, Ok(Ok(()))) || !head.windows(4).any(|w| w == b"\r\n\r\n") {
        return;
    }
    let line = head.split(|b| *b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    let mut parts = line.trim_end_matches('\r').split(' ');
    let response = match (parts.next(), parts.next(), parts.next()) {
        (Some(method), Some(uri), Some(version)) if version.starts_with("HTTP/") => {
            redirect_bytes(method, &target, uri.split_once('?').map(|(_, q)| q))
        }
        _ => b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
    };
    let _ = tokio::time::timeout(FORWARD_TIMEOUT, async {
        stream.write_all(&response).await?;
        stream.shutdown().await
    })
    .await;
}

/// The forwarder's answer: Go `http.Redirect` (302; an HTML link body for GET and
/// HEAD) plus `Cache-Control: no-store`.
fn redirect_bytes(method: &str, target: &str, query: Option<&str>) -> Vec<u8> {
    let location = match query.filter(|q| !q.is_empty()) {
        Some(q) if target.contains('?') => format!("{target}&{q}"),
        Some(q) => format!("{target}?{q}"),
        None => target.to_owned(),
    };
    let mut out = format!("HTTP/1.1 302 Found\r\nCache-Control: no-store\r\nLocation: {location}\r\n");
    let body = if matches!(method, "GET" | "HEAD") {
        let escaped = location
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&#34;")
            .replace('\'', "&#39;");
        format!("<a href=\"{escaped}\">Found</a>.\n\n")
    } else {
        String::new()
    };
    if !body.is_empty() {
        out.push_str("Content-Type: text/html; charset=utf-8\r\n");
    }
    out.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
    if method != "HEAD" {
        out.push_str(&body);
    }
    out.into_bytes()
}

/// Go `stopCallbackForwarderInstance`: only the forwarder this login started.
pub(super) fn stop_forwarder(state: &Management, port: u16, id: u64) {
    let mut forwarders = state.forwarders.lock().unwrap_or_else(PoisonError::into_inner);
    if forwarders.get(&port).is_some_and(|f| f.id == id)
        && let Some(f) = forwarders.remove(&port)
    {
        f.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use crate::store::config_store::ConfigStore;
    #[cfg(target_os = "linux")]
    use std::net::SocketAddr;

    #[test]
    fn forwarder_redirect_keeps_the_query() {
        let r = String::from_utf8(redirect_bytes(
            "GET",
            "http://127.0.0.1:8317/codex/callback",
            Some("code=a&state=b"),
        ))
        .unwrap();
        assert!(r.starts_with("HTTP/1.1 302 Found\r\n"), "{r}");
        assert!(
            r.contains("\r\nLocation: http://127.0.0.1:8317/codex/callback?code=a&state=b\r\n"),
            "{r}"
        );
        assert!(r.contains("\r\nCache-Control: no-store\r\n"), "{r}");
        assert!(r.ends_with("\">Found</a>.\n\n"), "{r}");
        let post = String::from_utf8(redirect_bytes("POST", "http://h/cb", None)).unwrap();
        assert!(
            post.ends_with("Content-Length: 0\r\nConnection: close\r\n\r\n"),
            "{post}"
        );
    }

    #[test]
    fn forwarder_listens_on_loopback_only_where_the_server_does() {
        for host in ["127.0.0.1", "127.0.0.2", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(bind_address(host.parse().unwrap()), Ipv4Addr::LOCALHOST, "{host}");
        }
        for host in ["0.0.0.0", "::", "192.0.2.1"] {
            assert_eq!(bind_address(host.parse().unwrap()), Ipv4Addr::UNSPECIFIED, "{host}");
        }
    }

    #[test]
    fn listed_served_forwarder_preserves_scheme_and_reaches_wildcard_binds() {
        for (bind, want) in [
            ("0.0.0.0:1234", "https://127.0.0.1:1234"),
            ("[::]:1234", "https://127.0.0.1:1234"),
            ("[::1]:1234", "https://[::1]:1234"),
            ("192.0.2.1:1234", "https://192.0.2.1:1234"),
        ] {
            let endpoint = CallbackEndpoint {
                local: bind.parse().unwrap(),
                tls: true,
                ipv6_only: false,
            };
            assert_eq!(callback_target(endpoint, "/callback"), format!("{want}/callback"));
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn listed_served_forwarder_uses_the_running_listener() {
        let listener = crate::net::listener::bind("127.0.0.2", 0).unwrap();
        assert_forwarded_to(listener, Ipv4Addr::new(127, 0, 0, 2).into()).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn listed_served_forwarder_prefers_ipv4_for_dual_stack() {
        let listener = crate::net::listener::bind("", 0).unwrap();
        assert!(listener.local_addr().unwrap().is_ipv6());
        assert_forwarded_to(listener, Ipv4Addr::LOCALHOST.into()).await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn listed_served_forwarder_keeps_ipv6_for_ipv6_only() {
        let socket = socket2::Socket::new(socket2::Domain::IPV6, socket2::Type::STREAM, None).unwrap();
        socket.set_only_v6(true).unwrap();
        socket.bind(&"[::]:0".parse::<SocketAddr>().unwrap().into()).unwrap();
        socket.listen(1).unwrap();
        socket.set_nonblocking(true).unwrap();
        assert_forwarded_to(socket.into(), Ipv6Addr::LOCALHOST.into()).await;
    }

    #[cfg(target_os = "linux")]
    async fn assert_forwarded_to(listener: std::net::TcpListener, ip: IpAddr) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rt = crate::testing::runtime("").await;
        let state = Management::new(rt, std::sync::Arc::new(ConfigStore::memory_with("")));
        let main = listener.local_addr().unwrap();
        let mut server = std::pin::pin!(crate::net::listener::serve(
            tokio::net::TcpListener::from_std(listener).unwrap(),
            axum::Router::new(),
            None,
            state.clone(),
            std::future::pending(),
        ));
        assert!(futures_util::poll!(&mut server).is_pending());
        state
            .commit_with(|store| store.import_yaml("server: {port: 8318}\naccess: {api-keys: [one]}\n", "test", ""))
            .unwrap();
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let id = start_forwarder(&state, port, "/codex/callback").await.unwrap();
        if main.ip().is_loopback() {
            std::net::TcpListener::bind(("127.0.0.2", port)).expect("the forwarder is on loopback");
        }
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        client
            .write_all(b"GET /?code=c HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).await.unwrap();
        stop_forwarder(&state, port, id);
        let target = SocketAddr::new(ip, main.port());
        assert!(
            response.contains(&format!("Location: http://{target}/codex/callback?code=c\r\n")),
            "{response}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_accept_error_does_not_end_the_forwarder() {
        let mut results = [
            Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
            Err(io::Error::other("too many open files")),
            Ok(7),
        ]
        .into_iter();
        let asked = tokio::time::Instant::now();
        let accepted = next_accepted(|| std::future::ready(results.next().unwrap())).await;
        assert_eq!(accepted, 7);
        // Only the second error is worth a pause.
        assert_eq!(asked.elapsed().as_secs(), 1);
    }

    /// A client that never finishes its request head is dropped after Go's 5 s
    /// header deadline; a complete one gets the redirect.
    #[tokio::test]
    async fn forwarder_connections_have_go_deadlines() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((s, _)) = listener.accept().await {
                tokio::spawn(forward(s, "http://127.0.0.1:1/x".into()));
            }
        });
        let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"GET /?a=1 HTTP/1.1\r\nHost: x\r\n").await.unwrap();
        let mut buf = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(8), slow.read_to_end(&mut buf)).await;
        assert!(matches!(closed, Ok(Ok(0))), "dropped without an answer");
        let mut ok = tokio::net::TcpStream::connect(addr).await.unwrap();
        ok.write_all(b"GET /cb?code=c HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        let mut out = String::new();
        ok.read_to_string(&mut out).await.unwrap();
        assert!(out.contains("Location: http://127.0.0.1:1/x?code=c\r\n"), "{out}");
    }
}
