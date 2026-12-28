use std::net::SocketAddr;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;

/// Only builds with the profiler open the debug listener. It closes before the main
/// listener finishes draining.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serve_respects_the_pprof_feature() {
    let root = scratch();
    // A loopback address no ephemeral socket uses.
    let id = std::process::id().to_be_bytes();
    let debug = SocketAddr::from(([127, 101, id[2], id[3] % 254 + 1], 8316));
    let file = root.path().join("config.yaml");
    std::fs::write(
        &file,
        format!(
            "server: {{host: 127.0.0.1, port: 0}}\nmodels: {{prices: off}}\naccess: {{api-keys: [test-key]}}\nobservability:\n  pprof: {{enable: true, addr: '{debug}'}}\n"
        ),
    )
    .unwrap();
    let (store, mut config) = load_config(&root.path().join("cooker.db"), &file, FirstImport::Required).unwrap();
    let backend = CredentialDb::initialize(store.clone()).unwrap();
    config.auth_dir = backend.auth_dir();
    let (listening, bound) = tokio::sync::oneshot::channel();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let assembly = assemble(Arc::new(config.clone()), store.clone()).await.unwrap();
        let options = ServeOptions {
            management: Default::default(),
            local_model: true,
        };
        let shutdown = async move {
            let _ = stopped.await;
        };
        let served = serve(&config, &assembly, store, backend, options, shutdown, Some(listening)).await;
        assembly.shutdown().await.unwrap();
        served
    });
    let (main, _) = bound.await.unwrap();
    #[cfg(feature = "pprof")]
    check_index(debug).await;
    // The main listener holds this request until its body arrives.
    let mut exchange = TcpStream::connect(main).await.unwrap();
    let head = "POST /v1/chat/completions HTTP/1.1\r\nHost: main\r\nAuthorization: Bearer test-key\r\nContent-Type: application/json\r\nContent-Length: 2\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n";
    exchange.write_all(head.as_bytes()).await.unwrap();
    let mut interim = [0; 25];
    exchange.read_exact(&mut interim).await.unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    #[cfg(not(feature = "pprof"))]
    assert_eq!(
        TcpStream::connect(debug).await.unwrap_err().kind(),
        std::io::ErrorKind::ConnectionRefused
    );
    stop.send(()).unwrap();
    #[cfg(feature = "pprof")]
    tokio::time::timeout(Duration::from_secs(5), async {
        while TcpStream::connect(debug).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the debug listener outlived the stop signal");
    assert!(!server.is_finished());
    exchange.write_all(b"{}").await.unwrap();
    let mut response = String::new();
    exchange.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 4"), "{response}");
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(feature = "pprof")]
async fn check_index(debug: SocketAddr) {
    let mut index = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(stream) = TcpStream::connect(debug).await {
                return stream;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("serve did not open the debug listener");
    let request = format!("GET /debug/pprof/ HTTP/1.1\r\nHost: {debug}\r\nConnection: close\r\n\r\n");
    index.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    index.read_to_string(&mut response).await.unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
}
