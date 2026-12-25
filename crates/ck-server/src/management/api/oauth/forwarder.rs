//! The loopback-port listener that redirects a provider callback to the main one.

use std::sync::PoisonError;
use std::time::Duration;

use super::Management;

/// A running callback forwarder (Go `callbackForwarder`).
pub(crate) struct Forwarder {
    id: u64,
    task: tokio::task::JoinHandle<()>,
}

/// Go `startCallbackForwarder`: `0.0.0.0:<port>` redirects every request to the
/// main listener's provider callback. A forwarder already on that port is stopped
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
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .map_err(|_| "failed to start callback server")?;
    let work = state.work.clone();
    let stopping = state.stopping.clone();
    let task = state.work.spawn(async move {
        loop {
            let accepted = tokio::select! {
                biased;
                () = stopping.cancelled() => return,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, _)) = accepted else { return };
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
