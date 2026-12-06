use super::*;
use crate::realtime::api::dialer::build;
use std::sync::Mutex;
use std::time::Duration;

#[tokio::test]
async fn tunnel_logs_proxy_failure_without_peer_header() {
    use std::io::Write;
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    const MARKER: &str = "peer-private-proxy-marker";
    let log = Log::default();
    let writer = log.clone();
    let _scope =
        tracing::subscriber::set_default(tracing_subscriber::fmt().with_writer(move || writer.clone()).finish());
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dialer = build(&format!("http://{}", proxy.local_addr().unwrap()))
        .unwrap()
        .unwrap();
    let mock = tokio::spawn(async move {
        let (mut conn, _) = proxy.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(conn.read_u8().await.unwrap());
        }
        assert!(request.starts_with(b"CONNECT "));
        conn.write_all(format!("HTTP/1.1 200 OK\r\nMalformed {MARKER}\r\n\r\n").as_bytes())
            .await
            .unwrap();
    });
    let (address, task) = open(
        "20.42.0.20:443".parse().unwrap(),
        Arc::new(dialer),
        "remote:local",
        "remote-password",
        Arc::new(|| {}),
    )
    .unwrap();
    let mut client = TcpStream::connect(address).await.unwrap();
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/codex_live_tunnel_go.json")).unwrap();
    let valid = fixtures["frames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["name"] == "valid")
        .unwrap()["frame"]
        .as_str()
        .unwrap();
    let frame: Vec<_> = (0..valid.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&valid[i..i + 2], 16).unwrap())
        .collect();
    client.write_all(&frame).await.unwrap();
    let mut reply = Vec::new();
    tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert!(reply.is_empty());
    mock.await.unwrap();
    task.abort();
    let bytes = log.0.lock().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("connect fixed upstream candidate failed"), "{text}");
    assert!(!text.contains(MARKER));
}
