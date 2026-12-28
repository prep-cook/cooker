use std::net::SocketAddr;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, Version, header};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt as _;

use crate::management::api::{Management, Options};

const WAIT: Duration = Duration::from_secs(10);
const MIB: usize = 1 << 20;

async fn response_head(client: &mut BufReader<TcpStream>, status: u16) -> String {
    tokio::time::timeout(WAIT, async {
        let mut head = String::new();
        loop {
            let n = client.read_line(&mut head).await.unwrap();
            assert_ne!(n, 0, "connection ended before the response head: {head}");
            if head.ends_with("\r\n\r\n") {
                break;
            }
        }
        assert!(
            head.starts_with(&format!("HTTP/1.1 {status} ")),
            "expected {status}: {head}"
        );
        head.to_ascii_lowercase()
    })
    .await
    .unwrap()
}

async fn refuse(addr: SocketAddr, key: &str, length: usize, status: u16) -> String {
    let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
    let mut request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer {key}\r\ncontent-type: application/json\r\ncontent-length: {length}\r\n\r\n"
    ).into_bytes();
    request.resize(request.len() + length, b' ');
    client.write_all(&request).await.unwrap();
    response_head(&mut client, status).await
}

async fn assert_reusable(addr: SocketAddr, framed_body: &str) {
    let mut client = BufReader::new(TcpStream::connect(addr).await.unwrap());
    let request = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: localhost\r\nauthorization: Bearer allowed\r\ncontent-type: application/json\r\n{framed_body}"
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let head = response_head(&mut client, 400).await;
    assert!(!head.contains("\r\nconnection: close\r\n"), "{head}");
    let length = head.lines().find_map(|s| s.strip_prefix("content-length: "));
    let mut body = vec![0; length.unwrap().parse().unwrap()];
    tokio::time::timeout(WAIT, client.read_exact(&mut body))
        .await
        .unwrap()
        .unwrap();
    client
        .write_all(b"GET /healthz HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .unwrap();
    response_head(&mut client, 200).await;
}

#[tokio::test]
async fn early_close_http1_refusals_advertise_close() {
    let config = concat!(
        "server: {max-request-body-bytes: 1048576}\n",
        "access: {api-keys: [allowed, {key: limited, requests-per-minute: 1}]}\n",
    );
    let rt = crate::testing::runtime(config).await;
    let store = rt.store().credential_backend().config_store();
    store.import_yaml(config, "test", "early refusals").unwrap();
    let logs = tempfile::tempdir().unwrap();
    let management = Management::with_options(
        rt.clone(),
        store,
        Options {
            log_dir: Some(logs.path().to_owned()),
            ..Options::default()
        },
    );
    let view = rt.control.view();
    assert!(rt.control.admit(view.resolve(b"limited").unwrap()).is_ok());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = crate::routes::http_service(&rt, management.clone());
    let server = tokio::spawn(axum::serve(listener, app).into_future());

    assert_reusable(addr, "content-length: 1\r\n\r\n{").await;
    assert_reusable(addr, "transfer-encoding: chunked\r\n\r\n1\r\n{\r\n0\r\n\r\n").await;

    let mut missing = Vec::new();
    for (key, length, status) in [("wrong", MIB, 401), ("limited", MIB, 429), ("allowed", MIB + 1, 413)] {
        let head = refuse(addr, key, length, status).await;
        if !head.contains("\r\nconnection: close\r\n") {
            missing.push(status);
        }
    }
    server.abort();
    let _ = server.await;
    management.shutdown().await;
    rt.finish_shutdown().await.unwrap();
    assert!(missing.is_empty(), "no Connection: close on {missing:?}");
}

#[tokio::test]
async fn early_close_does_not_send_a_connection_header_on_http2() {
    let service = axum::Router::new()
        .fallback(|| async { axum::http::StatusCode::UNAUTHORIZED })
        .layer(axum::middleware::from_fn(super::early_close::advertise));
    let request = Request::post("/")
        .version(Version::HTTP_2)
        .body(Body::from("unread"))
        .unwrap();
    let response = service.oneshot(request).await.unwrap();
    assert_eq!(response.status(), 401);
    assert!(!response.headers().contains_key(header::CONNECTION));
}
