//! The local upstream that answers with Go's recorded responses.

use super::*;

/// A request the Rust executor sent.
#[derive(Debug, Clone)]
pub(super) struct Seen {
    pub(super) method: String,
    pub(super) target: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
}

/// A recorded Go response; `None` closes the connection unanswered (Go saw a
/// transport error).
pub(super) type Reply = Option<Answer>;

pub(super) struct Answer {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: Vec<u8>,
    pub(super) end: End,
}

/// How the recorded body ended for Go's client.
pub(super) enum End {
    Complete,
    /// The response declared this Content-Length and closed after a shorter body.
    Short(usize),
    /// A body read failed without a declared length: a chunked body that stops
    /// without its terminating chunk.
    Abort,
}

#[derive(Default)]
pub(super) struct Script {
    pub(super) replies: VecDeque<Reply>,
    pub(super) seen: Vec<Seen>,
}

pub(super) fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// One HTTP/1.1 exchange on a connection, then close.
async fn serve<S: AsyncRead + AsyncWrite + Unpin>(mut stream: S, script: Arc<Mutex<Script>>) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(end) = find(&buf, b"\r\n\r\n") {
            break end;
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split(' ');
    let (method, target) = (
        request_line.next().unwrap_or_default().to_owned(),
        request_line.next().unwrap_or_default().to_owned(),
    );
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.to_owned(), v.trim().to_owned()))
        .collect();
    let header = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let mut body = buf[head_end + 4..].to_vec();
    if let Some(length) = header("content-length").and_then(|v| v.parse::<usize>().ok()) {
        while body.len() < length {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        body.truncate(length);
    } else if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        // Read to the terminating chunk, then decode.
        while find(&body, b"0\r\n\r\n").is_none() {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        let (mut decoded, mut rest) = (Vec::new(), body.as_slice());
        while let Some(line_end) = find(rest, b"\r\n") {
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..line_end]).trim(), 16).unwrap_or(0);
            if size == 0 || rest.len() < line_end + 2 + size {
                break;
            }
            decoded.extend_from_slice(&rest[line_end + 2..line_end + 2 + size]);
            rest = &rest[(line_end + 4 + size).min(rest.len())..];
        }
        body = decoded;
    }
    let reply = {
        let mut script = script.lock().unwrap();
        script.seen.push(Seen {
            method,
            target,
            headers,
            body,
        });
        script.replies.pop_front().unwrap_or_else(|| {
            Some(Answer {
                status: 599,
                headers: vec![("Content-Type".into(), "text/plain".into())],
                body: b"no recorded Go response for this request".to_vec(),
                end: End::Complete,
            })
        })
    };
    let Some(Answer {
        status,
        headers: reply_headers,
        body: reply_body,
        end,
    }) = reply
    else {
        return;
    };
    let reason = http::StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Status");
    let mut out = format!("HTTP/1.1 {status} {reason}\r\n");
    for (name, value) in &reply_headers {
        if !["content-length", "transfer-encoding", "connection", "date"]
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h))
        {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
    }
    let body = match end {
        End::Complete => {
            out.push_str(&format!("Content-Length: {}\r\n", reply_body.len()));
            reply_body
        }
        End::Short(declared) => {
            out.push_str(&format!("Content-Length: {declared}\r\n"));
            reply_body
        }
        End::Abort => {
            out.push_str("Transfer-Encoding: chunked\r\n");
            let mut chunked = Vec::new();
            if !reply_body.is_empty() {
                chunked.extend_from_slice(format!("{:x}\r\n", reply_body.len()).as_bytes());
                chunked.extend_from_slice(&reply_body);
                chunked.extend_from_slice(b"\r\n");
            }
            chunked
        }
    };
    out.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(out.as_bytes()).await;
    let _ = stream.write_all(&body).await;
    let _ = stream.shutdown().await;
}

/// A plain and a TLS listener sharing one script.
pub(super) struct Upstream {
    pub(super) plain: SocketAddr,
    pub(super) tls: SocketAddr,
    pub(super) ca: Vec<u8>,
    pub(super) script: Arc<Mutex<Script>>,
}

impl Upstream {
    pub(super) async fn start(hosts: &[String], replies: VecDeque<Reply>) -> Self {
        let script = Arc::new(Mutex::new(Script {
            replies,
            seen: Vec::new(),
        }));
        let plain = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let secure = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (plain_addr, tls_addr) = (plain.local_addr().unwrap(), secure.local_addr().unwrap());
        let (ca, acceptor) = crate::test_tls::acceptor(hosts, b"\x08http/1.1");
        let acceptor = Arc::new(acceptor);
        let shared = script.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = plain.accept().await {
                tokio::spawn(serve(socket, shared.clone()));
            }
        });
        let shared = script.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = secure.accept().await {
                let (acceptor, shared) = (acceptor.clone(), shared.clone());
                tokio::spawn(async move {
                    let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
                    let mut stream = tokio_btls::SslStream::new(ssl, socket).unwrap();
                    if std::pin::Pin::new(&mut stream).accept().await.is_ok() {
                        serve(stream, shared).await;
                    }
                });
            }
        });
        Self {
            plain: plain_addr,
            tls: tls_addr,
            ca,
            script,
        }
    }
}

pub(super) fn bytes(value: &Value) -> Vec<u8> {
    use base64::Engine;
    match value {
        Value::String(s) => s.as_bytes().to_vec(),
        Value::Object(o) => o
            .get("b64")
            .and_then(Value::as_str)
            .map(|b| base64::engine::general_purpose::STANDARD.decode(b).unwrap())
            .unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Go's `http.Header` (canonical names, value lists) as ordered pairs.
pub(super) fn header_pairs(value: &Value) -> Vec<(String, String)> {
    value
        .as_object()
        .into_iter()
        .flatten()
        .flat_map(|(k, vs)| {
            vs.as_array()
                .into_iter()
                .flatten()
                .map(move |v| (k.clone(), v.as_str().unwrap_or_default().to_owned()))
        })
        .collect()
}
