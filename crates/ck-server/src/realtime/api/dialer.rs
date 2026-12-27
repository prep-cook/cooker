//! SOCKS5 and HTTP(S) CONNECT tunnels for the media relay's TCP candidates.

use std::net::SocketAddr;

use btls::ssl::{SslConnector, SslMethod, SslVersion};
use btls::x509::verify::X509CheckFlags;
use futures_util::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::http::percent_decode_bytes;

/// A byte stream to the dialed target.
pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}
pub(super) type Conn = Box<dyn Stream>;

/// Go's `proxy.ContextDialer`; dropping the future cancels the dial.
pub(super) trait Dial: Send + Sync {
    fn dial(&self, target: SocketAddr) -> BoxFuture<'_, Result<Conn, String>>;
}

type User = (Vec<u8>, Vec<u8>);

enum Kind {
    Socks5,
    /// `CONNECT`, over TLS to the proxy for `https`.
    Connect(Option<SslConnector>),
}

/// The dialer for one `http`, `https`, `socks5` or `socks5h` proxy.
pub(super) struct ProxyDialer {
    kind: Kind,
    host: String,
    port: u16,
    user: Option<User>,
}

pub(super) fn build(raw: &str) -> Result<Option<ProxyDialer>, String> {
    let Some(url) = ck_config::parse_proxy_url(raw)? else {
        return Ok(None);
    };
    let kind = match url.scheme() {
        "socks5" | "socks5h" => Kind::Socks5,
        "http" => Kind::Connect(None),
        "https" => Kind::Connect(Some(
            connector().map_err(|e| format!("HTTPS proxy TLS setup failed: {e}"))?,
        )),
        other => return Err(format!("unsupported proxy scheme: {other}")),
    };
    // The socket and TLS APIs expect an IPv6 literal without URL brackets.
    let host = match url.host().ok_or("proxy URL missing scheme/host")? {
        url::Host::Ipv6(ip) => ip.to_string(),
        host => host.to_string(),
    };
    let port = url.port_or_known_default().unwrap_or(1080);
    let user = (!url.username().is_empty() || url.password().is_some()).then(|| {
        (
            percent_decode_bytes(url.username()),
            percent_decode_bytes(url.password().unwrap_or_default()),
        )
    });
    Ok(Some(ProxyDialer { kind, host, port, user }))
}

impl ProxyDialer {
    async fn connect(&self, target: SocketAddr) -> Result<Conn, String> {
        let proxy = (self.host.as_str(), self.port);
        match &self.kind {
            Kind::Socks5 => {
                let fail = |e: String| {
                    let (host, port) = proxy;
                    let addr = if host.contains(':') {
                        format!("[{host}]:{port}")
                    } else {
                        format!("{host}:{port}")
                    };
                    format!("socks connect tcp {addr}->{target}: {e}")
                };
                let mut conn = TcpStream::connect(proxy).await.map_err(|e| fail(e.to_string()))?;
                socks5(&mut conn, target, self.user.as_ref()).await.map_err(fail)?;
                Ok(Box::new(conn))
            }
            Kind::Connect(tls) => {
                let tcp = TcpStream::connect(proxy)
                    .await
                    .map_err(|e| format!("dial HTTP proxy failed: {e}"))?;
                let conn: Conn = match tls {
                    None => Box::new(tcp),
                    Some(connector) => Box::new(handshake(connector, &self.host, tcp).await?),
                };
                // Go `proxyAuthorization`: Basic over the raw `user:password` bytes.
                let auth = self.user.as_ref().map(|(user, password)| {
                    use base64::Engine as _;
                    let plain = [user.as_slice(), b":", password.as_slice()].concat();
                    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(plain))
                });
                http_connect(conn, target, auth.as_deref()).await
            }
        }
    }

    /// Trusts `root` besides the system roots (tests serve a self-signed proxy).
    #[cfg(test)]
    pub fn trusting(mut self, root: btls::x509::X509) -> Self {
        if let Kind::Connect(Some(_)) = self.kind {
            let mut builder = SslConnector::builder(SslMethod::tls()).unwrap();
            builder.cert_store_mut().add_cert(root).unwrap();
            builder.set_alpn_protos(b"\x08http/1.1").unwrap();
            self.kind = Kind::Connect(Some(builder.build()));
        }
        self
    }

    #[cfg(test)]
    pub fn address(&self) -> (&str, u16) {
        (&self.host, self.port)
    }
}

impl Dial for ProxyDialer {
    fn dial(&self, target: SocketAddr) -> BoxFuture<'_, Result<Conn, String>> {
        Box::pin(self.connect(target))
    }
}

/// Go's `proxyScheme`: the lower-cased scheme for log lines, or `proxy`.
pub(super) fn proxy_scheme(raw: &str) -> String {
    match raw.trim().find("://") {
        Some(index) if index > 0 => raw.trim()[..index].to_ascii_lowercase(),
        _ => "proxy".into(),
    }
}

/// x/net `socks.Dialer.connect` with `UsernamePassword.Authenticate`.
async fn socks5(conn: &mut TcpStream, target: SocketAddr, user: Option<&User>) -> Result<(), String> {
    let io = |e: std::io::Error| e.to_string();
    let greeting: &[u8] = if user.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    conn.write_all(greeting).await.map_err(io)?;
    let mut reply = [0u8; 2];
    conn.read_exact(&mut reply).await.map_err(io)?;
    if reply[0] != 5 {
        return Err(format!("unexpected protocol version {}", reply[0]));
    }
    if reply[1] == 0xff {
        return Err("no acceptable authentication methods".into());
    }
    if let Some((name, password)) = user {
        match reply[1] {
            0 => {}
            2 => {
                if name.is_empty() || name.len() > 255 || password.len() > 255 {
                    return Err("invalid username/password".into());
                }
                let mut request = vec![1, name.len() as u8];
                request.extend_from_slice(name);
                request.push(password.len() as u8);
                request.extend_from_slice(password);
                conn.write_all(&request).await.map_err(io)?;
                conn.read_exact(&mut reply).await.map_err(io)?;
                if reply[0] != 1 {
                    return Err("invalid username/password version".into());
                }
                if reply[1] != 0 {
                    return Err("username/password authentication failed".into());
                }
            }
            other => return Err(format!("unsupported authentication method {other}")),
        }
    }
    let mut request = vec![5, 1, 0];
    match target.ip() {
        std::net::IpAddr::V4(ip) => {
            request.push(1);
            request.extend_from_slice(&ip.octets());
        }
        std::net::IpAddr::V6(ip) => {
            request.push(4);
            request.extend_from_slice(&ip.octets());
        }
    }
    request.extend_from_slice(&target.port().to_be_bytes());
    conn.write_all(&request).await.map_err(io)?;
    let mut head = [0u8; 4];
    conn.read_exact(&mut head).await.map_err(io)?;
    if head[0] != 5 {
        return Err(format!("unexpected protocol version {}", head[0]));
    }
    if head[1] != 0 {
        return Err(format!("unknown error {}", socks_reply(head[1])));
    }
    if head[2] != 0 {
        return Err("non-zero reserved field".into());
    }
    let bound = match head[3] {
        1 => 4,
        4 => 16,
        3 => {
            let mut len = [0u8; 1];
            conn.read_exact(&mut len).await.map_err(io)?;
            usize::from(len[0])
        }
        other => return Err(format!("unknown address type {other}")),
    };
    let mut rest = vec![0u8; bound + 2];
    conn.read_exact(&mut rest).await.map_err(io)?;
    Ok(())
}

/// x/net `socks.Reply.String`.
fn socks_reply(code: u8) -> String {
    match code {
        1 => "general SOCKS server failure".into(),
        2 => "connection not allowed by ruleset".into(),
        3 => "network unreachable".into(),
        4 => "host unreachable".into(),
        5 => "connection refused".into(),
        6 => "TTL expired".into(),
        7 => "command not supported".into(),
        8 => "address type not supported".into(),
        other => format!("unknown code: {other}"),
    }
}

/// The client TLS settings Go's `httpConnectDialer` uses for an `https` proxy: system
/// roots, TLS 1.2 or later, ALPN http/1.1.
fn connector() -> Result<SslConnector, btls::error::ErrorStack> {
    let mut builder = SslConnector::builder(SslMethod::tls())?;
    builder.set_min_proto_version(Some(SslVersion::TLS1_2))?;
    builder.set_alpn_protos(b"\x08http/1.1")?;
    Ok(builder.build())
}

async fn handshake(
    connector: &SslConnector,
    host: &str,
    tcp: TcpStream,
) -> Result<tokio_btls::SslStream<TcpStream>, String> {
    let fail = |e: &dyn std::fmt::Display| format!("HTTPS proxy TLS handshake failed: {e}");
    let mut ssl = connector
        .configure()
        .and_then(|c| c.into_ssl(host))
        .map_err(|e| fail(&e))?;
    // Go matches names against SANs only (BoringSSL would also try the subject CN).
    ssl.param_mut()
        .set_hostflags(X509CheckFlags::NO_PARTIAL_WILDCARDS | X509CheckFlags::NEVER_CHECK_SUBJECT);
    let mut stream = tokio_btls::SslStream::new(ssl, tcp).map_err(|e| fail(&e))?;
    std::pin::Pin::new(&mut stream).connect().await.map_err(|e| fail(&e))?;
    Ok(stream)
}

/// A successful CONNECT switches to tunnel bytes immediately after the response head.
async fn http_connect(conn: Conn, target: SocketAddr, auth: Option<&str>) -> Result<Conn, String> {
    use axum::http::{Request, header};
    use hyper::client::conn::http1;
    use hyper_util::rt::TokioIo;
    use std::task::Poll;

    let authority = target.to_string();
    let mut request = Request::connect(&authority)
        .header(header::HOST, &authority)
        .header(header::USER_AGENT, "Go-http-client/1.1");
    if let Some(auth) = auth {
        request = request.header(header::PROXY_AUTHORIZATION, auth);
    }
    let request = request
        .body(http_body_util::Empty::<bytes::Bytes>::new())
        .map_err(|e| e.to_string())?;
    let fail = |e: hyper::Error| format!("proxy CONNECT failed: {e}");
    let (mut sender, mut connection) = http1::Builder::new()
        .title_case_headers(true)
        .max_header_size(64 << 10)
        .handshake(TokioIo::new(conn))
        .await
        .map_err(fail)?;
    // Stop at the final head. For 204 the HTTP driver expects an idle connection
    // and can report early tunnel bytes as unexpected after delivering the head.
    let mut head = std::pin::pin!(sender.send_request(request));
    let response = std::future::poll_fn(|cx| {
        let progress = connection.poll_without_shutdown(cx);
        match head.as_mut().poll(cx) {
            Poll::Ready(result) => Poll::Ready(result.map_err(fail)),
            Poll::Pending => progress.map(|result| {
                result.map_err(fail)?;
                Err("proxy closed before CONNECT response".to_owned())
            }),
        }
    })
    .await?;
    if !response.status().is_success() {
        return Err(format!("proxy CONNECT returned status {}", response.status()));
    }
    let parts = connection.into_parts();
    let conn = parts.io.into_inner();
    if parts.read_buf.is_empty() {
        return Ok(conn);
    }
    let (read, write) = tokio::io::split(conn);
    let early = std::io::Cursor::new(parts.read_buf);
    Ok(Box::new(tokio::io::join(early.chain(read), write)))
}

/// Go `%q` (`strconv.Quote`) for the bytes in an error message.
pub(super) fn quote(bytes: &[u8]) -> String {
    let mut out = String::from("\"");
    for c in String::from_utf8_lossy(bytes).chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c as u32 == 0x7f => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
