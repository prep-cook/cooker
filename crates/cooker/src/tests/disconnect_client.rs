//! The raw client and the slow upstream of the disconnect test.

use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;

use super::stream_upstream::Reply;

/// Forty events, 64 bytes every 40 ms: the response is still streaming when the client leaves.
pub(super) fn slow_reply() -> Reply {
    let mut events = String::new();
    for i in 0..40 {
        events.push_str(&format!(
            "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"up-model\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"x{i}\"}}}}]}}\n\n"
        ));
    }
    events.push_str("data: [DONE]\n\n");
    Reply::sse(events).throttle(64, Duration::from_millis(40))
}

/// Starts a streamed chat request and reads until its first event: (connection, bytes read).
pub(super) async fn open_stream(addr: SocketAddr) -> (TcpStream, Vec<u8>) {
    let body = r#"{"model":"fast","stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
    let mut client = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\nauthorization: Bearer plain-key\r\nx-ck-stream-cursor: v1.e.0\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(head.as_bytes()).await.unwrap();
    let mut seen = Vec::new();
    let mut buf = [0u8; 1024];
    while !seen.windows(5).any(|w| w == b"data:") {
        let n = tokio::time::timeout(Duration::from_secs(10), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert!(n > 0, "the response ended before its first event");
        seen.extend_from_slice(&buf[..n]);
    }
    (client, seen)
}

/// Resuming stream `id` answers that it is gone.
pub(super) async fn assert_stream_gone(addr: SocketAddr, id: &str) {
    let mut resume = TcpStream::connect(addr).await.unwrap();
    resume.write_all(format!(
        "GET /v1/streams?after=invalid HTTP/1.1\r\nhost: x\r\nauthorization: Bearer plain-key\r\nx-ck-stream-id: {id}\r\nconnection: close\r\n\r\n",
    ).as_bytes()).await.unwrap();
    let mut response = String::new();
    tokio::time::timeout(Duration::from_secs(5), resume.read_to_string(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(
        response.starts_with("HTTP/1.1 410 ") && response.contains("stream.gone"),
        "{response}"
    );
}
