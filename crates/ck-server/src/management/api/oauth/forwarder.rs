//! The loopback-port listener that redirects a provider callback to the main one.

use std::io;
use std::net::IpAddr;
use std::sync::PoisonError;
use std::time::Duration;

use super::Management;
use crate::net::listener::is_connection_error;

/// A running callback forwarder (Go `callbackForwarder`).
pub(crate) struct Forwarder {
    id: u64,
    task: tokio::task::JoinHandle<()>,
}

/// Go `startCallbackForwarder`: `<port>` on [`bind_address`] redirects every request to
/// the main listener's provider callback. A forwarder already on that port is stopped
/// (and its listener released) first. Errors carry Go's message for the 500 answer.
pub(super) async fn start_forwarder(state: &Management, port: u16, path: &str) -> Result<u64, &'static str> {
    let cfg = state.rt.config();
    if cfg.port == 0 {
        return Err("callback server unavailable");
    }
    let tls = cfg
        .document
        .get("server")
        .and_then(|s| s.get("tls"))
        .and_then(|t| t.get("enable"))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false);
    let target = format!("{}://127.0.0.1:{}{path}", if tls { "https" } else { "http" }, cfg.port);
    let previous = state
        .forwarders
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&port);
    if let Some(previous) = previous {
        previous.task.abort();
        let _ = previous.task.await;
    }
    // The running listener keeps the address it started with, whatever is published later.
    let address = bind_address(crate::net::listener::host(&state.startup));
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

/// Loopback where the server listens on loopback only, so that no other computer reaches
/// this listener either; else every IPv4 interface.
fn bind_address(server_host: &str) -> &'static str {
    let loopback =
        server_host.eq_ignore_ascii_case("localhost") || server_host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
    if loopback { "127.0.0.1" } else { "0.0.0.0" }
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
        for host in ["127.0.0.1", "127.0.0.2", "::1", "LocalHost"] {
            assert_eq!(bind_address(host), "127.0.0.1", "{host}");
        }
        for host in ["", "0.0.0.0", "::", "192.0.2.1", "gateway.example.invalid"] {
            assert_eq!(bind_address(host), "0.0.0.0", "{host}");
        }
    }

    /// A first client key moves the listener to every interface at the next start only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_forwarder_follows_the_running_listener_not_the_published_config() {
        let rt = crate::testing::runtime("").await;
        let state = Management::new(rt, std::sync::Arc::new(ConfigStore::memory_with("")));
        state
            .commit_with(|store| store.import_yaml("access: {api-keys: [one]}\n", "test", ""))
            .unwrap();
        assert_eq!(crate::net::listener::host(&state.rt.config()), "", "as published");
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);
        let id = start_forwarder(&state, port, "/codex/callback").await.unwrap();
        // This binds only while the forwarder holds one loopback address, not every address.
        std::net::TcpListener::bind(("127.0.0.2", port)).expect("the forwarder is on loopback");
        stop_forwarder(&state, port, id);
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
