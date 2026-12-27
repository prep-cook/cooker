//! Session bindings of different client keys.

use super::*;

/// Two client keys that send the same session ID each keep a credential of their own. The
/// rotation alone would answer the last two requests the other way round.
#[tokio::test]
async fn client_keys_with_the_same_session_id_do_not_share_a_binding() {
    use tokio::io::AsyncWriteExt as _;
    let replies = || vec![stream_upstream::Reply::json(REPLY); 4];
    let a = stream_upstream::StreamUpstream::start(replies()).await;
    let b = stream_upstream::StreamUpstream::start(replies()).await;
    let text = format!(
        "{}access:\n  api-keys: [first-key, second-key]\nrouting:\n  strategy: round-robin\n",
        two_entries(&a.url(), &b.url())
    );
    let (rt, addr, server) = serving(&text).await;
    let mut served = Vec::new();
    for key in ["first-key", "second-key", "second-key", "first-key"] {
        let before = a.requests();
        let session = format!("\r\nauthorization: Bearer {key}\r\nx-session-id: shared\r\n\r\n");
        let head = head(BODY).replacen("\r\n\r\n", &session, 1);
        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        client.write_all(format!("{head}{BODY}").as_bytes()).await.unwrap();
        let status = status_line(&mut client).await;
        assert!(status.contains(" 200 "), "{key}: {status}");
        served.push(if a.requests() > before { "a" } else { "b" });
    }
    assert_ne!(served[0], served[1], "the second key took the first key's binding");
    assert_eq!((served[2], served[3]), (served[1], served[0]), "a key lost its binding");
    server.abort();
    let _ = server.await;
    rt.finish_shutdown().await.unwrap();
}
