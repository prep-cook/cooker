use super::*;
use std::sync::Arc;

mod authentication;
mod clients;
mod public;
mod redirects;

/// A body read line by line fails with Go's scanner text `unexpected EOF` only when
/// the upstream ended it early; a reset keeps the generic transport text. Every
/// reply sends five of the hundred bytes or a partial chunked body, then, once the
/// client holds the response, closes or resets the connection. The unterminated line
/// the cut left is dropped: the error is the only item.
#[tokio::test]
async fn scanned_bodies_name_only_an_early_end_unexpected_eof() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    const LENGTH: &str = "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello";
    const CHUNKED: &str = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n";
    for (head, reset, want) in [
        (LENGTH, false, "unexpected EOF"),
        (CHUNKED, false, "unexpected EOF"),
        (LENGTH, true, "upstream request failed"),
        (CHUNKED, true, "upstream request failed"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let (holds_response, response_held) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio::io::BufReader::new(socket);
            // The request has no body: its head ends with an empty line.
            let mut line = String::new();
            while socket.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            let _ = response_held.await;
            if reset {
                #[allow(deprecated)]
                socket.get_ref().set_linger(Some(std::time::Duration::ZERO)).unwrap();
            }
        });
        let client = wreq::Client::builder().build().unwrap();
        let upstream = send_scanned(&client, &url, GoHeaders::new(), Bytes::new(), None)
            .await
            .unwrap();
        holds_response.send(()).unwrap();
        let mut read = lines(upstream.body, 1 << 20);
        let error = read
            .next()
            .await
            .expect("a read error")
            .expect_err("the cut line `hello` is not a line");
        assert!(
            read.next().await.is_none(),
            "{head:?} reset={reset}: the error ends the lines"
        );
        assert_eq!(
            (
                String::from_utf8_lossy(&error.body).into_owned(),
                error.status,
                error.scope
            ),
            (want.to_owned(), 502, FailureScope::Transport),
            "{head:?} reset={reset}"
        );
    }
}

#[test]
fn proxy_parsing_scheme_mapping_and_redaction() {
    assert_eq!(Proxy::parse(" "), Proxy::Inherit);
    assert_eq!(Proxy::parse("DIRECT"), Proxy::Direct);
    assert_eq!(Proxy::parse("none"), Proxy::Direct);
    assert_eq!(Proxy::parse("http://p:1"), Proxy::Url("http://p:1".into()));
    assert_eq!(Proxy::parse("socks5://u:p@p:1"), Proxy::Url("socks5://u:p@p:1".into()));
    assert_eq!(Proxy::parse("ftp://p"), Proxy::Invalid);
    assert_eq!(Proxy::parse("p:1"), Proxy::Invalid);
    assert_eq!(wreq_proxy_url("socks5://h:1"), "socks5h://h:1");
    assert_eq!(wreq_proxy_url("SOCKS5://h:1"), "socks5h://h:1");
    assert_eq!(wreq_proxy_url("socks5h://h:1"), "socks5h://h:1");
    assert_eq!(wreq_proxy_url("http://h:1"), "http://h:1");
    // The warning for an unbuildable proxy client.
    let raw = format!(
        "http://u:{}@127.0.0.1:9/?code=sk-review-secret#sk-review-secret",
        "p".repeat(70000)
    );
    assert_eq!(logged(&Proxy::parse(&raw)), "http://127.0.0.1:9/?code=***#***");
    assert_eq!(logged(&Proxy::parse("socks5://user:secret@p:1")), "socks5://p:1");
}

/// An unusable proxy sends nothing: not to the upstream, not through the injected
/// default, and not through the TLS profiles.
#[tokio::test]
async fn an_unusable_proxy_reaches_no_upstream() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let unbuildable = format!("http://u:{}@127.0.0.1:9", "p".repeat(70000));
    let direct = wreq::Client::builder().no_proxy().build().unwrap();
    let tls = crate::tls::Transport::new(Hooks::default());
    let mut clients = Vec::new();
    for raw in ["not a url", "ftp://127.0.0.1:1", unbuildable.as_str()] {
        let proxy = Proxy::parse(raw);
        clients.push(GoClients::new(Hooks::default()).get(&proxy));
        clients.push(GoClients::with_default(direct.clone()).get(&proxy));
    }
    let profiles = tls.clients(&Proxy::Invalid, None).unwrap();
    clients.extend([profiles.native.clone(), profiles.oauth.clone()]);
    for client in clients {
        // Nothing answers the listener, so a request that reaches it would only time out.
        let request = client.get(&url).timeout(std::time::Duration::from_secs(5));
        assert!(request.send().await.is_err());
    }
    let reached = tokio::time::timeout(std::time::Duration::from_millis(200), listener.accept()).await;
    assert!(reached.is_err(), "the upstream was reached");
}

/// wreq matches SOCKS schemes by their lowercase spelling: any other one must still reach
/// the proxy rather than leave directly.
#[tokio::test]
async fn an_uppercase_socks_scheme_still_goes_through_the_proxy() {
    use tokio::io::AsyncReadExt as _;
    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", upstream.local_addr().unwrap());
    for scheme in ["SOCKS5H", "Socks5"] {
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("{scheme}://{}", proxy.local_addr().unwrap());
        let client = GoClients::new(Hooks::default()).get(&Proxy::parse(&address));
        let request = client.get(&url).timeout(std::time::Duration::from_secs(5));
        let greeting = async {
            let mut byte = [0u8; 1];
            let (mut socket, _) = proxy.accept().await.unwrap();
            socket.read_exact(&mut byte).await.unwrap();
            byte[0]
        };
        tokio::select! {
            version = greeting => assert_eq!(version, 5, "{scheme}"),
            _ = upstream.accept() => panic!("{scheme}: the upstream was reached directly"),
            sent = request.send() => panic!("{scheme}: {sent:?}"),
        }
    }
}

#[test]
fn effective_proxy_precedence() {
    let cfg = Config::parse("requests:\n  proxy-url: http://global:1\n").unwrap();
    let mut c = crate::credentials::from_document(
        std::path::Path::new("/a"),
        std::path::Path::new("/a/c.json"),
        serde_json::json!({"type":"claude","proxy_url":"socks5://meta:2"})
            .as_object()
            .unwrap()
            .clone(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(Proxy::effective(&c, &cfg), Proxy::Url("socks5://meta:2".into()));
    c.attributes.insert("proxy_url".into(), "direct".into());
    assert_eq!(Proxy::effective(&c, &cfg), Proxy::Direct);
    c.attributes.clear();
    c.metadata.remove("proxy_url");
    assert_eq!(Proxy::effective(&c, &cfg), Proxy::Url("http://global:1".into()));
}

#[test]
fn environment_proxies_follow_go_httpproxy() {
    let env = |vars: &[(&str, &str)]| {
        let vars: std::collections::HashMap<String, String> =
            vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        EnvProxy::from_lookup(|name| vars.get(name).cloned())
    };
    let e = env(&[
        ("ALL_PROXY", "http://all:1"),
        ("http_proxy", "lower:2"),
        ("HTTP_PROXY", "upper:3"),
        ("https_proxy", "socks5://s:4"),
        ("no_proxy", " Example.com, *.corp.test, 10.0.0.0/8, host:8080, ::2 "),
    ]);
    assert_eq!(
        e.http.as_deref(),
        Some("http://upper:3"),
        "upper case first; schemeless is http"
    );
    assert_eq!(e.https.as_deref(), Some("socks5h://s:4"));
    assert_eq!(
        e.no_proxy.as_deref(),
        Some("localhost,127.0.0.0/8,::1,::ffff:127.0.0.0/104,example.com,.corp.test,10.0.0.0/8,::2")
    );
    assert_eq!(
        env(&[("ALL_PROXY", "http://all:1")]),
        env(&[]),
        "ALL_PROXY is never read"
    );
    assert_eq!(env(&[("HTTP_PROXY", "http://p:1"), ("NO_PROXY", "a,*")]).no_proxy, None);
    assert_eq!(
        env(&[("HTTP_PROXY", "http://p:1"), ("REQUEST_METHOD", "GET")]).http,
        None
    );
}

#[tokio::test]
async fn environment_proxy_bypasses_loopback_and_proxies_the_rest() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn first_line(listener: tokio::net::TcpListener) -> String {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = vec![0; 4096];
        let n = socket.read(&mut buf).await.unwrap();
        let _ = socket
            .write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n")
            .await;
        String::from_utf8_lossy(&buf[..n]).lines().next().unwrap().to_owned()
    }
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (proxy_addr, target_addr) = (proxy.local_addr().unwrap(), target.local_addr().unwrap());
    let env = EnvProxy::from_lookup(|name| (name == "HTTP_PROXY").then(|| format!("http://{proxy_addr}")));
    let client = env
        .apply(wreq::Client::builder().redirect(wreq::redirect::Policy::none()))
        .unwrap()
        .build()
        .unwrap();
    let direct = tokio::spawn(first_line(target));
    client.post(format!("http://{target_addr}/v1")).send().await.unwrap();
    assert_eq!(
        direct.await.unwrap(),
        "POST /v1 HTTP/1.1",
        "loopback never uses the proxy"
    );
    let proxied = tokio::spawn(first_line(proxy));
    client.post("http://upstream.invalid/v1").send().await.unwrap();
    assert_eq!(proxied.await.unwrap(), "POST http://upstream.invalid/v1 HTTP/1.1");
}

#[test]
fn canonical_header_matches_go() {
    assert_eq!(canonical_header("x-msh-device-id"), "X-Msh-Device-Id");
    assert_eq!(canonical_header("content-TYPE"), "Content-Type");
    assert_eq!(canonical_header("bad header"), "bad header");
}

fn go_fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/proxy_go.json")).unwrap()
}

/// What a local upstream saw of one request.
#[derive(Debug, Default, Clone, PartialEq)]
struct Saw {
    proto: String,
    client_alpn: Option<Vec<String>>,
    user_agent: String,
}

/// Answers one HTTP/1.1 request on `io` with `ok`, recording its User-Agent.
async fn serve_h1<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut io: S, saw: Arc<Mutex<Saw>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if io.read(&mut byte).await.unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).into_owned();
    {
        let mut s = saw.lock().unwrap();
        s.proto = head
            .lines()
            .next()
            .unwrap_or_default()
            .rsplit(' ')
            .next()
            .unwrap_or_default()
            .to_owned();
        s.user_agent = head
            .lines()
            .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("user-agent")))
            .map(|(_, v)| v.trim().to_owned())
            .unwrap_or_default();
    }
    let _ = io
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
        .await;
    let _ = io.shutdown().await;
}

/// A local upstream: TLS offering the `alpn` protocols (HTTP/2 when the client picks
/// it), or plain HTTP/1.1 for `None`. Returns its address, CA PEM and observations.
async fn upstream(alpn: Option<&'static [u8]>) -> (SocketAddr, Vec<u8>, Arc<Mutex<Saw>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let saw = Arc::new(Mutex::new(Saw::default()));
    let Some(alpn) = alpn else {
        let seen = saw.clone();
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                tokio::spawn(serve_h1(tcp, seen.clone()));
            }
        });
        return (addr, Vec::new(), saw);
    };
    let (ca, mut builder) = crate::test_tls::builder(&["upstream.test.invalid".to_owned()]);
    let offered = saw.clone();
    builder.set_alpn_select_callback(move |_, client| {
        // The client's offer, decoded from the wire's length-prefixed names.
        let (mut names, mut rest) = (Vec::new(), client);
        while let Some((&len, tail)) = rest.split_first() {
            let (name, tail) = tail.split_at(usize::from(len).min(tail.len()));
            names.push(String::from_utf8_lossy(name).into_owned());
            rest = tail;
        }
        offered.lock().unwrap().client_alpn = Some(names);
        btls::ssl::select_next_proto(alpn, client).ok_or(btls::ssl::AlpnError::NOACK)
    });
    let acceptor = builder.build();
    let seen = saw.clone();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
            let mut tls = tokio_btls::SslStream::new(ssl, tcp).unwrap();
            if std::pin::Pin::new(&mut tls).accept().await.is_err() {
                continue;
            }
            let seen = seen.clone();
            tokio::spawn(async move {
                if tls.ssl().selected_alpn_protocol() != Some(b"h2") {
                    return serve_h1(tls, seen).await;
                }
                let mut conn = http2::server::handshake(tls).await.unwrap();
                while let Some(Ok((request, mut respond))) = conn.accept().await {
                    {
                        let mut s = seen.lock().unwrap();
                        s.proto = "HTTP/2.0".into();
                        s.user_agent = request
                            .headers()
                            .get("user-agent")
                            .map(|v| v.to_str().unwrap().to_owned())
                            .unwrap_or_default();
                    }
                    let response = http::Response::builder().status(200).body(()).unwrap();
                    let mut body = respond.send_response(response, false).unwrap();
                    body.send_data(Bytes::from_static(b"ok"), true).unwrap();
                }
            });
        }
    });
    (addr, ca, saw)
}

/// An HTTP CONNECT proxy tunnelling every request to `target`.
async fn connect_proxy(target: SocketAddr) -> SocketAddr {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    if client.read(&mut byte).await.unwrap_or(0) == 0 {
                        return;
                    }
                    head.push(byte[0]);
                }
                if !head.starts_with(b"CONNECT ") {
                    return;
                }
                let mut upstream = tokio::net::TcpStream::connect(target).await.unwrap();
                client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            });
        }
    });
    addr
}

/// Header text outside ASCII, as a configured custom header may hold, still goes out.
#[tokio::test]
async fn non_ascii_header_values_are_sent() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let saw = Arc::new(Mutex::new(Saw::default()));
    let seen = saw.clone();
    let server = tokio::spawn(async move { serve_h1(listener.accept().await.unwrap().0, seen).await });
    let mut headers = GoHeaders::new();
    headers.set("User-Agent", "团队-agent");
    send(&default_client(), &url, headers, "{}", None).await.unwrap();
    server.await.unwrap();
    assert_eq!(saw.lock().unwrap().user_agent, "团队-agent");
}

#[tokio::test]
async fn job_submission_resends_a_refused_http2_stream() {
    use std::time::Duration;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut conn = http2::server::handshake(socket).await.unwrap();
        let (_, mut refused) = conn.accept().await.unwrap().unwrap();
        refused.send_reset(http2::Reason::REFUSED_STREAM);
        let (request, mut accepted) = conn.accept().await.unwrap().unwrap();
        let mut body = request.into_body();
        tokio::spawn(async move {
            assert_eq!(body.data().await.unwrap().unwrap(), "hello");
            assert!(body.data().await.is_none());
            accepted.send_response(http::Response::new(()), true).unwrap();
        });
        while conn.accept().await.is_some() {}
    });
    let client = wreq::Client::builder().no_proxy().http2_only().build().unwrap();
    let route = |_: &url::Url| {
        Ok(Route {
            client: client.clone(),
            order: None,
        })
    };
    let usage = UsageSink::default();
    let upstream = tokio::time::timeout(
        Duration::from_secs(5),
        send_submission(&route, &url, GoHeaders::new(), Bytes::from_static(b"hello"), &usage),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(upstream.status, 200);
    server.abort();
}
