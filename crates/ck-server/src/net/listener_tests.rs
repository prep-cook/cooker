use super::*;
use btls::asn1::Asn1Time;
use btls::bn::BigNum;
use btls::ec::{EcGroup, EcKey};
use btls::hash::MessageDigest;
use btls::nid::Nid;
use btls::pkey::PKey;
use btls::ssl::SslConnector;
use btls::x509::extension::SubjectAlternativeName;
use btls::x509::{X509, X509NameBuilder};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "http2_tests.rs"]
mod http2_connections;

fn cfg(yaml: &str) -> Config {
    Config::parse(yaml).unwrap()
}

fn error(yaml: &str) -> String {
    match tls_acceptor(&cfg(yaml)) {
        Ok(_) => panic!("expected an error for {yaml}"),
        Err(e) => e.to_string(),
    }
}

/// A throwaway self-signed P-256 certificate for 127.0.0.1, written as PEM files.
fn self_signed(dir: &std::path::Path) -> (String, String) {
    let key =
        PKey::from_ec_key(EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_nid(Nid::COMMONNAME, "127.0.0.1").unwrap();
    let name = name.build();
    let mut x509 = X509::builder().unwrap();
    x509.set_version(2).unwrap();
    x509.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap())
        .unwrap();
    x509.set_subject_name(&name).unwrap();
    x509.set_issuer_name(&name).unwrap();
    x509.set_pubkey(&key).unwrap();
    x509.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    x509.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    let san = SubjectAlternativeName::new()
        .ip("127.0.0.1")
        .build(&x509.x509v3_context(None, None))
        .unwrap();
    x509.append_extension(&san).unwrap();
    x509.sign(&key, MessageDigest::sha256()).unwrap();
    let (cert, key_path) = (dir.join("cert.pem"), dir.join("key.pem"));
    std::fs::write(&cert, x509.build().to_pem().unwrap()).unwrap();
    std::fs::write(&key_path, key.private_key_to_pem_pkcs8().unwrap()).unwrap();
    (cert.display().to_string(), key_path.display().to_string())
}

#[cfg(target_os = "linux")]
#[test]
fn a_burst_of_connections_waits_to_be_accepted_on_a_named_host() {
    for host in ["127.0.0.1", "localhost"] {
        let listener = bind(host, 0).unwrap();
        let addr = listener.local_addr().unwrap();
        let burst: Vec<_> = (0..400)
            .map(|i| {
                std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(900))
                    .unwrap_or_else(|e| panic!("{host}, connection {i}: {e}"))
            })
            .collect();
        assert_eq!(burst.len(), 400);
    }
}

#[test]
fn tls_settings_follow_go_start() {
    assert!(tls_acceptor(&cfg("{}\n")).unwrap().is_none());
    assert!(
        tls_acceptor(&cfg("server: {tls: {enable: false, cert: x, key: y}}\n"))
            .unwrap()
            .is_none()
    );
    let err = error("server: {tls: {enable: true, cert: ' ', key: k.pem}}\n");
    assert_eq!(err, "failed to start HTTPS server: tls.cert or tls.key is empty");
    // A certificate path that does not open is named.
    let err = error("server:\n  tls: {enable: true, cert: /nonexistent/c.pem, key: /nonexistent/k.pem}\n");
    assert!(
        err.starts_with("failed to start HTTPS server: open /nonexistent/c.pem"),
        "{err}"
    );
    let dir = std::env::temp_dir().join(format!("cooker-tls-mismatch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, _) = self_signed(&dir);
    let other = dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let (_, key) = self_signed(&other);
    let err = error(&format!(
        "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
    ));
    assert!(err.starts_with("failed to start HTTPS server: "), "{err}");
    std::fs::remove_dir_all(dir).unwrap();
}

/// The route every listener test serves: the protocol version the server saw, the
/// peer address from connect info, and ` tls` when the listener marked the request.
/// `/late` answers after 31 seconds, `/slow` after two head deadlines, `/never` does not,
/// and `/echo` upgrades to a socket that sends back every byte.
fn app() -> Router {
    let late = || async {
        tokio::time::sleep(std::time::Duration::from_secs(31)).await;
        "late"
    };
    let slow = || async {
        tokio::time::sleep(HEAD_DEADLINE * 2).await;
        "slow"
    };
    let echo = |request: axum::extract::Request| async move {
        let upgrade = hyper::upgrade::on(request);
        tokio::spawn(async move {
            let mut io = hyper_util::rt::TokioIo::new(upgrade.await.unwrap());
            let mut byte = [0];
            while io.read_exact(&mut byte).await.is_ok() && io.write_all(&byte).await.is_ok() {}
        });
        let headers = [
            (axum::http::header::CONNECTION, "upgrade"),
            (axum::http::header::UPGRADE, "echo"),
        ];
        (axum::http::StatusCode::SWITCHING_PROTOCOLS, headers)
    };
    let peer = axum::routing::get(
        |axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>, req: axum::extract::Request| async move {
            let tls = if req.extensions().get::<Tls>().is_some() {
                " tls"
            } else {
                ""
            };
            format!("{:?} {}{tls}", req.version(), peer.ip())
        },
    );
    Router::new()
        .route("/peer", peer)
        .route("/late", axum::routing::get(late))
        .route("/slow", axum::routing::get(slow))
        .route("/echo", axum::routing::get(echo))
        .route("/never", axum::routing::get(std::future::pending::<()>))
}

struct TestServer {
    stop: CancellationToken,
    served: tokio::task::JoinHandle<io::Result<()>>,
    management: Arc<Management>,
    dir: std::path::PathBuf,
}

impl TestServer {
    async fn finish(self) {
        self.stop.cancel();
        self.served.await.unwrap().unwrap();
        self.management.shutdown().await;
        let rt = self.management.rt.clone();
        drop(self.management);
        rt.finish_shutdown().await.unwrap();
        std::fs::remove_dir_all(self.dir).unwrap();
    }
}

fn test_serve(tcp: TcpListener, tls: Option<Arc<SslAcceptor>>) -> TestServer {
    let yaml = "observability: {usage: {usage-statistics-enabled: true}}\n";
    let dir = std::path::Path::new("/var/tmp").join(format!("listener-resp-unit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let store = Arc::new(crate::testing::config_store(&dir.join("test.db")).unwrap());
    store.import_yaml(yaml, "test", "listener").unwrap();
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    let mut config = cfg(yaml);
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::runtime_with_db(config, vec![], db);
    let management = Management::with_options(
        rt,
        store,
        crate::management::api::Options {
            management_password: Some("fixture-password".into()),
            ..Default::default()
        },
    );
    let stop = CancellationToken::new();
    let served = tokio::spawn(serve(
        tcp,
        app(),
        tls,
        management.clone(),
        stop.clone().cancelled_owned(),
    ));
    TestServer {
        stop,
        served,
        management,
        dir,
    }
}

/// Sends the HTTP/2 client preface and returns what came back before the connection
/// closed or went quiet.
async fn h2_preface<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(mut io: S) -> Vec<u8> {
    io.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n").await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), io.read_to_end(&mut buf)).await;
    buf
}

/// An HTTP/2 SETTINGS frame header (type 4) starts the server's h2 preface.
fn is_h2_settings(reply: &[u8]) -> bool {
    reply.len() >= 9 && reply[3] == 4
}

/// A TLS connection to `addr` that trusts `cert` and offers `alpn`.
async fn connect_tls(
    addr: SocketAddr,
    cert: String,
    alpn: Option<&'static [u8]>,
) -> Result<tokio_btls::SslStream<TcpStream>, btls::ssl::Error> {
    let mut connector = SslConnector::builder(SslMethod::tls()).unwrap();
    connector
        .cert_store_mut()
        .add_cert(X509::from_pem(&std::fs::read(&cert).unwrap()).unwrap())
        .unwrap();
    if let Some(alpn) = alpn {
        connector.set_alpn_protos(alpn).unwrap();
    }
    let ssl = connector.build().configure().unwrap().into_ssl("127.0.0.1").unwrap();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let mut tls = tokio_btls::SslStream::new(ssl, tcp).unwrap();
    std::pin::Pin::new(&mut tls).connect().await.map(|()| tls)
}

/// HTTPS end to end with a locally generated certificate, against Go's
/// `NextProtos: {"h2", "http/1.1"}` and `negotiateALPN`: the server's preference
/// wins, `h2` is served as HTTP/2, `http/1.1` and no ALPN as HTTP/1.1, a client
/// without a common protocol fails the handshake, and handlers see the peer address.
#[tokio::test]
async fn serves_https_h2_and_http1_by_alpn() {
    let dir = std::env::temp_dir().join(format!("cooker-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = self_signed(&dir);
    let acceptor = tls_acceptor(&cfg(&format!(
        "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
    )))
    .unwrap()
    .unwrap();
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, Some(acceptor));

    let handshake = |alpn| connect_tls(addr, cert.clone(), alpn);
    let selected = |tls: &tokio_btls::SslStream<TcpStream>| tls.ssl().selected_alpn_protocol().map(<[u8]>::to_vec);
    // Server preference, whatever the client's order.
    let both = handshake(Some(b"\x08http/1.1\x02h2")).await.unwrap();
    assert_eq!(selected(&both), Some(b"h2".to_vec()));
    drop(both);
    // No common protocol: Go sends no_application_protocol and fails the handshake.
    assert!(handshake(Some(b"\x06spdy/3")).await.is_err());

    // A real HTTP/2 request.
    let cert_pem = std::fs::read(&cert).unwrap();
    let trust = wreq::tls::trust::CertStore::from_pem_certs([cert_pem.as_slice()]).unwrap();
    let client = wreq::Client::builder()
        .tls_cert_store(trust)
        .http2_only()
        .build()
        .unwrap();
    let res = client.get(format!("https://{addr}/peer")).send().await.unwrap();
    assert_eq!(res.version(), wreq::Version::HTTP_2);
    assert_eq!(res.text().await.unwrap(), "HTTP/2.0 127.0.0.1 tls");

    // http/1.1, and no ALPN at all, are served as HTTP/1.1.
    for alpn in [Some(&b"\x08http/1.1"[..]), None] {
        let mut http1 = handshake(alpn).await.unwrap();
        let want = alpn.map(|_| b"http/1.1".to_vec());
        assert_eq!(selected(&http1), want);
        http1
            .write_all(b"GET /peer HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut reply = String::new();
        http1.read_to_string(&mut reply).await.unwrap();
        assert!(reply.starts_with("HTTP/1.1 200 OK"), "{reply}");
        assert!(reply.ends_with("HTTP/1.1 127.0.0.1 tls"), "{reply}");
    }
    let mut resp = handshake(None).await.unwrap();
    resp.write_all(b"*2\r\n$4\r\nAUTH\r\n$16\r\nfixture-password\r\n")
        .await
        .unwrap();
    let mut reply = [0; 5];
    tokio::time::timeout(std::time::Duration::from_secs(3), resp.read_exact(&mut reply))
        .await
        .expect("TLS RESP peer did not answer AUTH")
        .unwrap();
    assert_eq!(&reply, b"+OK\r\n");
    drop(resp);

    // Without ALPN, Go hands the connection to the HTTP/1.1 server: no HTTP/2.
    let reply = h2_preface(handshake(None).await.unwrap()).await;
    assert!(!is_h2_settings(&reply), "{reply:?}");

    // Plain HTTP on the TLS port fails the handshake and is never served.
    let mut plain = TcpStream::connect(addr).await.unwrap();
    plain.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), plain.read_to_end(&mut buf)).await;
    assert!(!String::from_utf8_lossy(&buf).contains("200 OK"));
    server.finish().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// Plain HTTP is HTTP/1.1 only, as Go's server without `UnencryptedHTTP2`: no h2c by
/// prior knowledge.
#[tokio::test]
async fn plain_http_is_http1_only() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, None);
    let res = wreq::Client::new()
        .get(format!("http://{addr}/peer"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.version(), wreq::Version::HTTP_11);
    assert_eq!(res.text().await.unwrap(), "HTTP/1.1 127.0.0.1");
    let reply = h2_preface(TcpStream::connect(addr).await.unwrap()).await;
    assert!(!is_h2_settings(&reply), "{reply:?}");
    server.finish().await;
}

/// A shutdown closes an idle connection at once, and drops one whose request nothing answers,
/// such as a long management call, once the limit and the time to close are over. An answer
/// within the time to close is still sent.
#[tokio::test]
async fn an_unanswered_request_is_dropped_after_the_limit() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, None);
    let mut idle = TcpStream::connect(addr).await.unwrap();
    idle.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    let mut reply = Vec::new();
    while !reply.ends_with(b"HTTP/1.1 127.0.0.1") {
        assert_ne!(idle.read_buf(&mut reply).await.unwrap(), 0);
    }
    let mut waiting = TcpStream::connect(addr).await.unwrap();
    waiting
        .write_all(b"GET /never HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let mut late = TcpStream::connect(addr).await.unwrap();
    late.write_all(b"GET /late HTTP/1.1\r\nHost: x\r\n\r\n").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    let limit = std::time::Duration::from_secs(30);
    let signalled = tokio::time::Instant::now();
    server.management.rt.cut_responses_after(limit);
    server.stop.cancel();
    let closed = tokio::time::timeout(std::time::Duration::from_secs(5), idle.read(&mut [0])).await;
    assert_eq!(closed.expect("the idle connection closes at once").unwrap(), 0);
    assert!(!server.served.is_finished());
    tokio::time::pause();
    tokio::time::timeout(limit * 2, async {
        while !server.served.is_finished() {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the listener ends");
    let waited = signalled.elapsed();
    assert!((limit..limit + CLOSE_WITHIN * 2).contains(&waited), "{waited:?}");
    assert_eq!(waiting.read(&mut [0]).await.unwrap(), 0);
    let mut reply = String::new();
    late.read_to_string(&mut reply).await.unwrap();
    assert!(reply.ends_with("\r\n\r\nlate"), "{reply:?}");
    tokio::time::resume();
    server.finish().await;
}

/// Go net `newTCPConn` on accepted connections: no delay, keep-alive 15 s / 15 s / 9.
#[tokio::test]
async fn accepted_sockets_get_go_defaults() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _client = TcpStream::connect(tcp.local_addr().unwrap()).await.unwrap();
    let (accepted, _) = tcp.accept().await.unwrap();
    go_socket_defaults(&accepted);
    assert!(accepted.nodelay().unwrap());
    let socket = socket2::SockRef::from(&accepted);
    assert!(socket.keepalive().unwrap());
    // Windows cannot read keep-alive timings back.
    #[cfg(target_os = "linux")]
    {
        assert_eq!(socket.tcp_keepalive_time().unwrap(), std::time::Duration::from_secs(15));
        assert_eq!(
            socket.tcp_keepalive_interval().unwrap(),
            std::time::Duration::from_secs(15)
        );
        assert_eq!(socket.tcp_keepalive_retries().unwrap(), 9);
    }
}

#[tokio::test]
async fn errors_subscription_uses_the_runtime_queue() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, None);
    let mut conn = tokio::io::BufReader::new(TcpStream::connect(addr).await.unwrap());
    conn.write_all(b"*2\r\n$4\r\nAUTH\r\n$16\r\nfixture-password\r\n")
        .await
        .unwrap();
    let mut ok = [0; 5];
    conn.read_exact(&mut ok).await.unwrap();
    assert_eq!(&ok, b"+OK\r\n");
    conn.write_all(b"*2\r\n$9\r\nSUBSCRIBE\r\n$6\r\nerrors\r\n")
        .await
        .unwrap();
    let subscribed = b"*3\r\n$9\r\nsubscribe\r\n$6\r\nerrors\r\n:1\r\n";
    let mut answer = vec![0; subscribed.len()];
    conn.read_exact(&mut answer).await.unwrap();
    assert_eq!(answer, subscribed);
    let event = r#"{"auth_index":"auth-1","status_code":401}"#;
    server.management.rt.usage_queue().enqueue_error(event.as_bytes());
    let message = format!("*3\r\n$7\r\nmessage\r\n$6\r\nerrors\r\n${}\r\n{event}\r\n", event.len());
    let mut answer = vec![0; message.len()];
    tokio::time::timeout(std::time::Duration::from_secs(3), conn.read_exact(&mut answer))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer, message.as_bytes());
    server.finish().await;
    assert_eq!(conn.read(&mut [0]).await.unwrap(), 0);
}

#[tokio::test]
async fn idle_sniff_has_a_deadline_and_does_not_block_plain_http() {
    let tcp = TcpListener::from_std(bind("", 0).unwrap()).unwrap();
    let local = tcp.local_addr().unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, local.port()));
    let server = test_serve(tcp, None);
    let mut idle = TcpStream::connect(addr).await.unwrap();
    let res = wreq::Client::new()
        .get(format!("http://{addr}/peer"))
        .send()
        .await
        .unwrap();
    let peer = if local.is_ipv6() {
        "::ffff:127.0.0.1"
    } else {
        "127.0.0.1"
    };
    assert_eq!(res.text().await.unwrap(), format!("HTTP/1.1 {peer}"));
    assert_eq!(
        tokio::time::timeout(
            HANDSHAKE_DEADLINE + std::time::Duration::from_secs(2),
            idle.read(&mut [0])
        )
        .await
        .expect("idle sniff must close within the deadline")
        .unwrap(),
        0
    );
    server.finish().await;
}

/// Reads from `io` until what came ends with `end`; a close before that fails.
async fn read_through(io: &mut TcpStream, end: &[u8]) -> Vec<u8> {
    let mut reply = Vec::new();
    while !reply.ends_with(end) {
        let read = io.read_buf(&mut reply).await.unwrap();
        assert_ne!(read, 0, "closed after {:?}", String::from_utf8_lossy(&reply));
    }
    reply
}

/// A request head that never ends is cut. The first byte has arrived, so the handshake
/// deadline no longer applies to the connection.
#[tokio::test]
async fn half_a_request_head_is_cut() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, None);
    let mut half = TcpStream::connect(addr).await.unwrap();
    half.write_all(b"GET /peer HTTP/1.1\r\nHost: x\r\n").await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tokio::time::pause();
    let started = tokio::time::Instant::now();
    let mut reply = Vec::new();
    tokio::time::timeout(HEAD_DEADLINE * 2, half.read_to_end(&mut reply))
        .await
        .expect("the connection closes")
        .unwrap();
    assert!(reply.is_empty(), "{reply:?}");
    assert!(started.elapsed() > HANDSHAKE_DEADLINE, "{:?}", started.elapsed());
    tokio::time::resume();
    server.finish().await;
}

/// The head deadline ends neither the reuse of a connection that was idle as long as a
/// client pool keeps one, nor an answer or an upgraded socket that outlasts the deadline.
#[tokio::test]
async fn the_head_deadline_spares_reuse_long_answers_and_upgrades() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, None);
    let request = b"GET /peer HTTP/1.1\r\nHost: x\r\n\r\n";
    let mut kept = TcpStream::connect(addr).await.unwrap();
    kept.write_all(request).await.unwrap();
    read_through(&mut kept, b"HTTP/1.1 127.0.0.1").await;
    let mut upgraded = TcpStream::connect(addr).await.unwrap();
    upgraded
        .write_all(b"GET /echo HTTP/1.1\r\nHost: x\r\nConnection: upgrade\r\nUpgrade: echo\r\n\r\n")
        .await
        .unwrap();
    let head = read_through(&mut upgraded, b"\r\n\r\n").await;
    assert!(head.starts_with(b"HTTP/1.1 101"), "{head:?}");
    let mut slow = TcpStream::connect(addr).await.unwrap();
    slow.write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tokio::time::pause();

    tokio::time::sleep(std::time::Duration::from_secs(90)).await;
    kept.write_all(request).await.unwrap();
    read_through(&mut kept, b"HTTP/1.1 127.0.0.1").await;
    let mut answer = String::new();
    slow.read_to_string(&mut answer).await.unwrap();
    assert!(answer.ends_with("\r\n\r\nslow"), "{answer:?}");
    upgraded.write_all(b"x").await.unwrap();
    assert_eq!(upgraded.read_u8().await.unwrap(), b'x');
    tokio::time::resume();
    drop(upgraded);
    server.finish().await;
}
