//! Client reuse, line reading and reported stages.

use super::*;

/// Go's `http.DefaultTransport` keeps idle connections per host; the standard clients
/// (API-key base URLs, OpenAI-compatible hosts) reuse theirs over HTTP/2 and HTTP/1.1.
#[tokio::test]
async fn go_clients_reuse_connections() {
    use std::sync::atomic::Ordering::SeqCst;
    let host = "upstream-reuse.test";
    for alpn in [&b"\x02h2\x08http/1.1"[..], b"\x08http/1.1"] {
        let (ca, addr, accepted) = crate::test_tls::counting_upstream(host, alpn).await;
        let clients = GoClients::new(Hooks {
            trust: Some(CertStore::from_pem_stack(ca).unwrap()),
            resolve: vec![(host.to_owned(), addr)],
        });
        let url = format!("https://{host}:{}/v1/messages", addr.port());
        for _ in 0..3 {
            let upstream = send(&clients.get(&Proxy::Direct), &url, GoHeaders::new(), "{}", None)
                .await
                .unwrap();
            let body: Vec<Bytes> = upstream.body.map(Result::unwrap).collect().await;
            assert_eq!(body.concat(), b"ok");
        }
        assert_eq!(accepted.load(SeqCst), 1, "ALPN {alpn:?}");
    }
}

/// Go's cloned default transport (proxyutil, ForceAttemptHTTP2) offers h2 and
/// http/1.1 to every TLS upstream and speaks HTTP/2 wherever the upstream picks it,
/// directly or through a CONNECT proxy; plain HTTP stays HTTP/1.1. Go's default
/// User-Agent names the protocol (tests/reference/proxy/main.go `protocols`).
#[tokio::test]
async fn go_clients_negotiate_http2_like_go() {
    let fixture = go_fixture();
    let cases = fixture["protocols"].as_array().unwrap();
    assert_eq!(cases.len(), 5);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let alpn: Option<&'static [u8]> = match case["server"].as_str().unwrap() {
            "h2" => Some(b"\x02h2\x08http/1.1"),
            "h1" => Some(b"\x08http/1.1"),
            _ => None,
        };
        let (addr, ca, saw) = upstream(alpn).await;
        let host = "upstream.test.invalid";
        let proxy = match case["proxy"].as_str().unwrap() {
            "http" => Proxy::Url(format!("http://{}", connect_proxy(addr).await)),
            _ => Proxy::Direct,
        };
        let clients = GoClients::new(Hooks {
            trust: (!ca.is_empty()).then(|| CertStore::from_pem_stack(ca).unwrap()),
            resolve: vec![(host.to_owned(), addr)],
        });
        let scheme = if alpn.is_some() { "https" } else { "http" };
        let route = |_: &url::Url| {
            Ok(Route {
                client: clients.get(&proxy),
                order: None,
            })
        };
        let want = Saw {
            proto: case["proto"].as_str().unwrap().to_owned(),
            client_alpn: case["client_alpn"]
                .as_array()
                .map(|a| a.iter().map(|p| p.as_str().unwrap().to_owned()).collect()),
            user_agent: case["user_agent"].as_str().unwrap().to_owned(),
        };
        // The second request knows the origin's protocol; the first assumes HTTP/1.1
        // for the default User-Agent only (see `expects_http2`).
        for attempt in ["first", "second"] {
            let upstream = send_request(
                &route,
                wreq::Method::GET,
                &format!("{scheme}://{host}:{}/", addr.port()),
                GoHeaders::new(),
                None,
                Some(std::time::Duration::from_secs(10)),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert_eq!(upstream.status, 200, "{name}");
            assert_eq!(read_all(upstream.body, 16, false).await.unwrap(), "ok", "{name}");
            let mut want = want.clone();
            if attempt == "first" && want.proto == "HTTP/2.0" {
                want.user_agent = "Go-http-client/1.1".into();
            }
            assert_eq!(*saw.lock().unwrap(), want, "{name} ({attempt} request)");
        }
    }
}

/// Every case runs the real `bufio.Scanner` in tests/reference/proxy/main.go.
#[tokio::test]
async fn lines_follow_go_bufio_scanner() {
    const CUT_LINE_DROPPED: [&str; 2] = ["partial-then-io-error", "exact-max-then-io-error"];
    for case in go_fixture()["lines"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let mut items: Vec<Result<Bytes, ExecError>> = case["chunks"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|c| Ok(Bytes::from(c.as_str().unwrap().to_owned())))
            .collect();
        let failed = case["io_error"].as_bool().unwrap();
        if failed {
            items.push(Err(ExecError::local(502, FailureScope::Transport, "read failed")));
        }
        let body = futures_util::stream::iter(items);
        // A failed reader is never read again; otherwise the body ends (EOF).
        let body = if failed {
            body.chain(futures_util::stream::pending()).boxed()
        } else {
            body.boxed()
        };
        let max = case["max"].as_u64().unwrap() as usize;
        let got: Vec<_> = lines(body, max).collect().await;
        // Go with a separate terminal read differs only where the ponytail says.
        let separate = (case["separate_tokens"].clone(), case["separate_error"].clone());
        let attached = (case["tokens"].clone(), case["error"].clone());
        let differs = ["exact-max-unterminated", "exact-max-then-io-error"].contains(&name);
        assert_eq!(separate != attached, differs, "{name}: Go's two terminal modes");
        let (tokens, errors): (Vec<_>, Vec<_>) = got.into_iter().partition(Result::is_ok);
        let tokens: Vec<String> = tokens
            .into_iter()
            .map(|t| String::from_utf8(t.unwrap().to_vec()).unwrap())
            .collect();
        let mut want: Vec<&str> = case["tokens"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        // Go hands the line a read error cut to the split function; cooker drops it, so a
        // truncated body never ends on a line its upstream did not finish.
        if CUT_LINE_DROPPED.contains(&name) {
            want.pop();
        }
        assert_eq!(tokens, want, "{name}");
        let error = errors.into_iter().map(|e| e.unwrap_err()).collect::<Vec<_>>();
        match case["error"].as_str().unwrap() {
            "" => assert!(error.is_empty(), "{name}"),
            "too_long" => {
                assert_eq!(error.len(), 1, "{name}");
                assert_eq!(error[0].body, "bufio.Scanner: token too long", "{name}");
            }
            _ => {
                assert_eq!(error.len(), 1, "{name}");
                assert_eq!(error[0].body, "read failed", "{name}");
            }
        }
    }
}

/// The stages a timed exchange reported, in order.
#[derive(Default)]
struct Stages(pub(super) Mutex<Vec<UpstreamStage>>);

impl crate::exec::UsageObserver for Stages {
    fn response_body(&self, _: crate::format::Format, _: &[u8]) {}
    fn response_line(&self, _: crate::format::Format, _: &[u8]) {}
    fn request(&self, _: crate::format::Format, _: &[u8]) {}
    fn upstream_stage(&self, stage: UpstreamStage) {
        self.0.lock().unwrap().push(stage);
    }
}

/// A timed request goes out byte for byte as an untimed one (the same head with its
/// `Content-Length`, the same body), and reports its stages in order, its sizes, and
/// whether a connection was dialled for it.
#[tokio::test]
async fn timed_requests_send_the_same_bytes_and_report_their_stages() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    let wire = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let seen = wire.clone();
    tokio::spawn(async move {
        while let Ok((conn, _)) = listener.accept().await {
            let seen = seen.clone();
            tokio::spawn(async move {
                let mut conn = tokio::io::BufReader::new(conn);
                loop {
                    let (mut raw, mut length) = (Vec::new(), 0);
                    loop {
                        let mut line = String::new();
                        if conn.read_line(&mut line).await.unwrap_or(0) == 0 {
                            return;
                        }
                        raw.extend_from_slice(line.as_bytes());
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            length = v.trim().parse().unwrap();
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut body = vec![0; length];
                    conn.read_exact(&mut body).await.unwrap();
                    raw.extend_from_slice(&body);
                    seen.lock().unwrap().push(raw);
                    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
                    conn.get_mut().write_all(reply).await.unwrap();
                }
            });
        }
    });
    // Several pieces, and a tail that is not a whole piece.
    let body = Bytes::from(vec![b'a'; 2 * BODY_PIECE + 123]);
    let clients = GoClients::new(Hooks::default()).timed();
    let route = |_: &url::Url| {
        Ok(Route {
            client: clients.get(&Proxy::Direct),
            order: None,
        })
    };
    let headers = || {
        let mut h = GoHeaders::new();
        h.set("Content-Type", "application/json");
        h
    };
    let stages = Arc::new(Stages::default());
    let sink = UsageSink::new(stages.clone());
    let read = |up: Upstream| async move {
        let chunks: Vec<_> = up.body.collect().await;
        chunks.into_iter().map(Result::unwrap).collect::<Vec<_>>().concat()
    };
    let plain = send_routed(&route, &url, headers(), body.clone(), None, None)
        .await
        .unwrap();
    assert_eq!(read(plain).await, b"hello");
    assert!(
        stages.0.lock().unwrap().is_empty(),
        "an untimed request reports nothing"
    );
    // A new client, so the first timed request dials.
    let clients = GoClients::new(Hooks::default()).timed();
    let route = |_: &url::Url| {
        Ok(Route {
            client: clients.get(&Proxy::Direct),
            order: None,
        })
    };
    for dialled in [true, false] {
        let timed = send_routed(&route, &url, headers(), body.clone(), None, Some(&sink))
            .await
            .unwrap();
        assert_eq!(read(timed).await, b"hello");
        let reported = std::mem::take(&mut *stages.0.lock().unwrap());
        assert_eq!(
            reported,
            [
                UpstreamStage::Started,
                UpstreamStage::Hop { hop: 0, body: true },
                UpstreamStage::Connected { hop: 0 },
                UpstreamStage::BodySent {
                    hop: 0,
                    bytes: body.len() as u64
                },
                UpstreamStage::Headers { dialled },
                UpstreamStage::FirstByte,
                UpstreamStage::BodyRead { bytes: 5 },
            ]
        );
    }
    let wire = wire.lock().unwrap();
    assert_eq!(wire.len(), 3);
    assert!(String::from_utf8_lossy(&wire[0]).contains(&format!("Content-Length: {}", body.len())));
    assert_eq!(wire[0], wire[1], "timed and untimed requests differ on the wire");
    assert_eq!(wire[0], wire[2]);
}

#[test]
fn client_cache_is_bounded_lru() {
    let clients = GoClients::new(Hooks::default());
    for i in 0..=CACHE_CAPACITY {
        clients.get(&Proxy::Url(format!("http://p{i}:1")));
    }
    assert_eq!(clients.cache.lock().unwrap().len(), CACHE_CAPACITY);
    assert!(
        clients
            .cache
            .lock()
            .unwrap()
            .iter()
            .all(|(p, _)| *p != Proxy::Url("http://p0:1".into()))
    );
    clients.get(&Proxy::Url("http://p1:1".into()));
    assert_eq!(clients.cache.lock().unwrap()[0].0, Proxy::Url("http://p1:1".into()));
}
