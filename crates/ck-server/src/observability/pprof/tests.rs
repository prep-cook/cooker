use std::io::Error;

use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, Method, header};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

#[cfg(feature = "pprof")]
mod native;

/// A loopback address no other test or ephemeral socket uses, so a closed port there stays
/// closed.
fn private_addr() -> SocketAddr {
    let id = uuid::Uuid::new_v4().into_bytes();
    SocketAddr::from(([127, id[0] % 254 + 1, id[1], id[2] % 254 + 1], 8316))
}

fn config(enabled: bool, addr: &str) -> Config {
    Config::parse(&format!(
        "observability:\n  pprof: {{enable: {enabled}, addr: '{addr}'}}\n"
    ))
    .unwrap()
}

fn jobs() -> super::native::Jobs {
    super::native::Jobs::new(TaskTracker::new())
}

fn follow(rt: &Runtime) -> Server {
    let work = TaskTracker::new();
    let jobs = super::native::Jobs::new(work.clone());
    Server::follow(rt.subscribe_config(), CancellationToken::new(), work, jobs)
}

/// One routed request over the default address, without a socket.
async fn routed(method: Method, target: &str, body: &str) -> (axum::http::response::Parts, String) {
    let request = Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, DEFAULT_ADDR.to_string())
        .body(Body::from(body.to_owned()))
        .unwrap();
    let (parts, body) = routes::respond(request, DEFAULT_ADDR, DEFAULT_ADDR, &jobs())
        .await
        .into_parts();
    assert_eq!(parts.headers[header::CACHE_CONTROL], "no-store", "{target}");
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts, String::from_utf8(body.to_vec()).unwrap())
}

async fn connect(addr: SocketAddr) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stream) = TcpStream::connect(addr).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the debug listener did not open")
}

async fn refused(addr: SocketAddr) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while TcpStream::connect(addr).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the debug listener stayed open");
}

/// One symbol exchange on a kept-alive connection.
async fn symbol_on(stream: &mut TcpStream, addr: SocketAddr) {
    let request = format!("GET /debug/pprof/symbol HTTP/1.1\r\nHost: {addr}\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        headers.push(stream.read_u8().await.unwrap());
    }
    assert!(headers.starts_with(b"HTTP/1.1 200"));
    let mut body = [0; 15];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"num_symbols: 1\n");
}

/// The peer closed the connection within `limit` without sending anything.
async fn closed(stream: &mut TcpStream, limit: Duration) {
    let mut rest = Vec::new();
    // Unread request bytes turn the close into a reset.
    let _ = tokio::time::timeout(limit, stream.read_to_end(&mut rest))
        .await
        .expect("the connection stayed open");
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
}

#[tokio::test]
async fn pprof_routes_and_symbols() {
    let (redirect, _) = routed(Method::GET, "/debug/pprof?token=sentinel", "").await;
    assert_eq!(redirect.status, 307);
    assert_eq!(redirect.headers[header::LOCATION], "/debug/pprof/");
    let (index, html) = routed(Method::GET, "/debug/pprof/", "").await;
    assert_eq!(index.status, 200);
    assert!(html.contains("goroutine") && !html.contains("cmdline"), "{html}");
    for (method, path, expected) in [
        (Method::HEAD, "/debug/pprof", 307),
        (Method::HEAD, "/debug/pprof/", 200),
        (Method::POST, "/debug/pprof/", 405),
        (Method::PUT, "/debug/pprof/symbol", 405),
        (Method::DELETE, "/debug/pprof/profile", 405),
        (Method::HEAD, "/debug/pprof/heap", 405),
        (Method::GET, "/debug/pprof/cmdline", 404),
        (Method::POST, "/debug/pprof/cmdline", 404),
        (Method::GET, "/debug/pprof/unknown", 404),
        (Method::GET, "/debug/pprofheap", 404),
        (Method::GET, "/v1/models", 404),
    ] {
        let (parts, body) = routed(method.clone(), &format!("{path}?sentinel"), "").await;
        assert_eq!(parts.status, expected, "{method} {path}");
        assert_eq!(parts.headers.contains_key(header::ALLOW), expected == 405);
        assert!(!body.contains("sentinel"), "{body}");
    }
    let (long, _) = routed(Method::GET, &format!("/debug/pprof/symbol?{}", "0".repeat(2049)), "").await;
    assert_eq!(long.status, 414);
    for name in ["allocs", "block", "goroutine", "heap", "mutex", "threadcreate", "trace"] {
        let (parts, _) = routed(Method::GET, &format!("/debug/pprof/{name}"), "").await;
        assert_eq!(parts.status, 501, "{name}");
        assert!(
            parts.headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("text/plain")
        );
    }
    let raw = format!("{:#x}+0x0+garbage", pprof_routes_and_symbols as *const () as usize);
    for (method, query, body) in [(Method::GET, raw.as_str(), ""), (Method::POST, "", raw.as_str())] {
        let (parts, body) = routed(method, &format!("/debug/pprof/symbol?{query}"), body).await;
        assert_eq!(parts.status, 200);
        assert!(body.starts_with("num_symbols: 1\n"));
        #[cfg(feature = "pprof")]
        assert!(body.contains("pprof_routes_and_symbols"), "{body}");
        #[cfg(not(feature = "pprof"))]
        assert_eq!(body, "num_symbols: 1\n");
    }
    #[cfg(not(feature = "pprof"))]
    {
        let (parts, body) = routed(Method::GET, "/debug/pprof/profile", "").await;
        assert_eq!(parts.status, 501);
        assert!(body.contains("ck-server/pprof"));
    }
}

#[tokio::test]
async fn pprof_access_is_local_and_same_origin() {
    let v4: SocketAddr = "127.0.0.1:8316".parse().unwrap();
    let v6: SocketAddr = "[::1]:80".parse().unwrap();
    let remote: SocketAddr = "192.0.2.1:9".parse().unwrap();
    for (peer, bound, headers, expected) in [
        (v4, v4, &[("host", "127.0.0.1:8316")][..], 200),
        (v6, v6, &[("host", "[::1]:80")], 200),
        (v6, v6, &[("host", "[::1]")], 200),
        (v6, v6, &[("host", "::1")], 403),
        (remote, v4, &[("host", "127.0.0.1:8316")], 403),
        (v4, v4, &[], 403),
        (v4, v4, &[("host", "127.0.0.1")], 403),
        (v4, v4, &[("host", "localhost:8316")], 403),
        (v4, v4, &[("host", "attacker.example:8316")], 403),
        (v4, v4, &[("host", "127.0.0.1:8316"), ("host", "127.0.0.1:8316")], 403),
        (
            v4,
            v4,
            &[
                ("host", "attacker.example"),
                ("x-forwarded-host", "127.0.0.1:8316"),
                ("forwarded", "host=127.0.0.1:8316"),
            ],
            403,
        ),
        (
            v4,
            v4,
            &[
                ("host", "127.0.0.1:8316"),
                ("origin", "http://127.0.0.1:8316"),
                ("sec-fetch-site", "same-origin"),
            ],
            200,
        ),
        (v4, v4, &[("host", "127.0.0.1:8316"), ("sec-fetch-site", "none")], 200),
        (v4, v4, &[("host", "127.0.0.1:8316"), ("origin", "null")], 403),
        (
            v4,
            v4,
            &[("host", "127.0.0.1:8316"), ("origin", "http://127.0.0.1:1")],
            403,
        ),
        (
            v4,
            v4,
            &[("host", "127.0.0.1:8316"), ("sec-fetch-site", "same-site")],
            403,
        ),
        (
            v4,
            v4,
            &[("host", "127.0.0.1:8316"), ("sec-fetch-site", "cross-site")],
            403,
        ),
    ] {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(HeaderName::from_static(name), value.parse().unwrap());
        }
        let mut request = Request::builder().uri("/debug/pprof/").body(Body::empty()).unwrap();
        *request.headers_mut() = map;
        let response = routes::respond(request, peer, bound, &jobs()).await;
        assert_eq!(response.status(), expected, "{peer} {bound} {headers:?}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    }
}

#[test]
fn pprof_is_off_by_default_and_accepts_only_loopback_addresses() {
    assert_eq!(settings(&Config::parse("observability: {}\n").unwrap()), None);
    assert_eq!(settings(&config(false, "")), None);
    for (addr, expected) in [
        ("", "127.0.0.1:8316"),
        (" 127.0.0.1:9000 ", "127.0.0.1:9000"),
        ("127.8.9.10:1", "127.8.9.10:1"),
        ("[::1]:9000", "[::1]:9000"),
    ] {
        assert_eq!(settings(&config(true, addr)), Some(expected.parse().unwrap()), "{addr}");
    }
    for addr in [
        ":8316",
        "8316",
        "127.0.0.1",
        "0.0.0.0:8316",
        "[::]:8316",
        "[::ffff:127.0.0.1]:8316",
        "192.0.2.1:8316",
        "localhost:8316",
    ] {
        assert_eq!(settings(&config(true, addr)), None, "{addr}");
    }
}

#[tokio::test]
async fn pprof_listener_reload_failure_and_shutdown() {
    let addr = private_addr();
    let rt = crate::testing::runtime("observability: {}\n").await;
    let publish = |enabled, addr: SocketAddr| assert!(rt.publish_config(config(enabled, &addr.to_string())));
    let occupied = TcpListener::bind(addr).await.unwrap();
    let server = follow(&rt);
    publish(true, addr);
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A failed bind is retried on a later same-address publication, not on a timer.
    drop(occupied);
    tokio::time::sleep(Duration::from_millis(50)).await;
    refused(addr).await;
    publish(true, addr);
    let mut keep = connect(addr).await;
    symbol_on(&mut keep, addr).await;
    // A same-address reload does not close an existing connection.
    publish(true, addr);
    tokio::time::sleep(Duration::from_millis(50)).await;
    symbol_on(&mut keep, addr).await;
    // Transient accept errors back off, but neither the socket nor its connections close.
    let started = Instant::now();
    for _ in 0..9 {
        server.faults.send(io::ErrorKind::ConnectionAborted.into()).unwrap();
    }
    let mut woken = connect(addr).await;
    symbol_on(&mut woken, addr).await;
    symbol_on(&mut keep, addr).await;
    let mut late = connect(addr).await;
    symbol_on(&mut late, addr).await;
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "accept errors did not back off"
    );
    // A disable closes the socket and its connections, also during a backoff.
    for _ in 0..9 {
        server.faults.send(io::ErrorKind::ConnectionAborted.into()).unwrap();
    }
    drop(connect(addr).await);
    publish(false, addr);
    tokio::time::timeout(Duration::from_millis(500), refused(addr))
        .await
        .unwrap();
    closed(&mut keep, Duration::from_millis(500)).await;
    publish(true, addr);
    let mut keep = connect(addr).await;
    symbol_on(&mut keep, addr).await;
    // An address change replaces the socket; a refused address leaves none.
    let next = private_addr();
    publish(true, next);
    symbol_on(&mut connect(next).await, next).await;
    refused(addr).await;
    closed(&mut keep, Duration::from_millis(500)).await;
    assert!(rt.publish_config(config(true, "0.0.0.0:8316")));
    refused(next).await;
    publish(true, next);
    // A terminal accept failure waits for the next publication.
    let mut keep = connect(next).await;
    symbol_on(&mut keep, next).await;
    server.faults.send(Error::other("terminal accept failure")).unwrap();
    drop(connect(next).await);
    refused(next).await;
    publish(true, next);
    let mut keep = connect(next).await;
    symbol_on(&mut keep, next).await;
    server.shutdown().await;
    refused(next).await;
    closed(&mut keep, Duration::from_millis(500)).await;
    publish(true, next);
    refused(next).await;
}

#[tokio::test]
async fn pprof_stays_closed_after_resource_exhaustion() {
    let rt = crate::testing::runtime("observability: {}\n").await;
    for errno in [libc::EMFILE, libc::ENFILE, libc::ENOMEM, libc::ENOBUFS] {
        let addr = private_addr();
        rt.publish_config(config(true, &addr.to_string()));
        let server = follow(&rt);
        symbol_on(&mut connect(addr).await, addr).await;
        server.faults.send(Error::from_raw_os_error(errno)).unwrap();
        drop(connect(addr).await);
        refused(addr).await;
        let next = private_addr();
        for addr in [addr, next] {
            rt.publish_config(config(true, &addr.to_string()));
            tokio::time::sleep(Duration::from_millis(50)).await;
            refused(addr).await;
        }
        server.shutdown().await;
    }
}

#[tokio::test]
async fn pprof_bounds_connections_heads_and_idle_time() {
    let addr = private_addr();
    let rt = crate::testing::runtime("observability: {}\n").await;
    rt.publish_config(config(true, &addr.to_string()));
    let server = follow(&rt);
    let mut large = connect(addr).await;
    let head = format!(
        "GET /debug/pprof/ HTTP/1.1\r\nHost: {addr}\r\nX-Sentinel: {}",
        "a".repeat(MAX_HEADER_BYTES)
    );
    large.write_all(head.as_bytes()).await.unwrap();
    let mut answer = [0; 12];
    large.read_exact(&mut answer).await.unwrap();
    assert_eq!(&answer, b"HTTP/1.1 431");
    drop(large);
    let started = Instant::now();
    let mut held = Vec::new();
    while held.len() < MAX_CONNECTIONS {
        let mut stream = connect(addr).await;
        symbol_on(&mut stream, addr).await;
        held.push(stream);
    }
    closed(&mut connect(addr).await, Duration::from_secs(1)).await;
    // An unfinished head and idle keep-alive connections all end at the deadline.
    held[0].write_all(b"GET /debug").await.unwrap();
    for stream in &mut held {
        closed(stream, READ_TIMEOUT + Duration::from_secs(2)).await;
    }
    assert!(started.elapsed() >= READ_TIMEOUT);
    symbol_on(&mut connect(addr).await, addr).await;
    server.shutdown().await;
}

/// Management's own transport stop, without the process shutdown signal, closes the debug
/// listener while the main listener still waits for a request.
#[tokio::test]
async fn pprof_stops_before_the_main_listener_drains() {
    let root = tempfile::tempdir().unwrap();
    let addr = private_addr();
    let store = Arc::new(crate::testing::config_store(&root.path().join("cooker.db")).unwrap());
    let yaml = format!("observability:\n  pprof: {{enable: true, addr: '{addr}'}}\n");
    store.import_yaml(&yaml, "test", "").unwrap();
    let db = crate::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let rt = crate::testing::runtime_with_db(config, Vec::new(), db);
    let management = Management::new(rt.clone(), store);
    let server = Server::start(&rt, &management);
    symbol_on(&mut connect(addr).await, addr).await;
    let (entered, release) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
    let gates = (entered.clone(), release.clone());
    let app = axum::Router::new().fallback(move || async move {
        gates.0.add_permits(1);
        let _ = gates.1.acquire().await;
        "done"
    });
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let main = socket.local_addr().unwrap();
    let serving = tokio::spawn(crate::net::listener::serve(
        socket,
        app,
        None,
        management.clone(),
        std::future::pending(),
    ));
    let mut exchange = TcpStream::connect(main).await.unwrap();
    exchange
        .write_all(b"GET / HTTP/1.1\r\nHost: main\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    entered.acquire().await.unwrap().forget();
    management.shutdown().await;
    refused(addr).await;
    assert!(!serving.is_finished());
    release.add_permits(1);
    let mut response = String::new();
    exchange.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    serving.await.unwrap().unwrap();
    server.shutdown().await;
}
