//! When an HTTP/2 connection ends, seen by a client that writes its own frames.

use super::*;

const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const DATA: u8 = 0;

/// An HTTP/2 frame. The payloads here are short.
fn frame(kind: u8, flags: u8, stream: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0, 0, payload.len() as u8, kind, flags, 0, 0, 0, stream];
    frame.extend_from_slice(payload);
    frame
}

/// The preface, SETTINGS with `settings`, and `GET path` on stream 1.
fn get(settings: &[u8], path: &str) -> Vec<u8> {
    // HPACK: `:method: GET` and `:scheme: https` by index, then `:authority` and `:path`.
    let mut head = vec![0x82, 0x87, 0x01, 1, b'x', 0x04, path.len() as u8];
    head.extend_from_slice(path.as_bytes());
    // END_STREAM and END_HEADERS.
    [PREFACE, &frame(4, 0, 0, settings), &frame(1, 5, 1, &head)].concat()
}

/// The type and payload of the next frame; `None` once the connection has closed.
async fn next<S: tokio::io::AsyncRead + Unpin>(io: &mut S) -> Option<(u8, Vec<u8>)> {
    let mut head = [0; 9];
    io.read_exact(&mut head).await.ok()?;
    let mut payload = vec![0; u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize];
    io.read_exact(&mut payload).await.ok()?;
    Some((head[3], payload))
}

/// The payload of the next DATA frame.
async fn data<S: tokio::io::AsyncRead + Unpin>(io: &mut S) -> Vec<u8> {
    loop {
        let (kind, payload) = next(io).await.expect("the connection is open");
        if kind == DATA {
            return payload;
        }
    }
}

/// An HTTPS server, its certificate and their directory.
async fn https() -> (TestServer, SocketAddr, String, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("cooker-h2-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = self_signed(&dir);
    let tls = cfg(&format!(
        "server: {{tls: {{enable: true, cert: {cert}, key: {key}}}}}\n"
    ));
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let server = test_serve(tcp, tls_acceptor(&tls).unwrap());
    (server, addr, cert, dir)
}

#[tokio::test]
async fn a_connection_without_a_whole_preface_is_closed() {
    let (server, addr, cert, dir) = https().await;
    let mut silent = connect_tls(addr, cert.clone(), Some(b"\x02h2")).await.unwrap();
    let mut half = connect_tls(addr, cert, Some(b"\x02h2")).await.unwrap();
    half.write_all(&PREFACE[..10]).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tokio::time::pause();
    for io in [&mut silent, &mut half] {
        let ended = tokio::time::timeout(HANDSHAKE_DEADLINE * 2, next(io)).await;
        assert_eq!(ended.expect("the connection closes"), None);
    }
    tokio::time::resume();
    server.finish().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// The stream waits for its answer longer than a connection may stay unused. The client then
/// answers neither the GOAWAY nor its ping.
#[tokio::test]
async fn an_unused_connection_is_closed_and_a_waiting_stream_is_not() {
    let (server, addr, cert, dir) = https().await;
    let mut client = connect_tls(addr, cert, Some(b"\x02h2")).await.unwrap();
    client.write_all(&get(&[], "/slow")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    tokio::time::pause();
    assert_eq!(data(&mut client).await, b"slow");
    let answered = tokio::time::Instant::now();
    let ended = async { while next(&mut client).await.is_some() {} };
    tokio::time::timeout(HEAD_DEADLINE * 2, ended)
        .await
        .expect("the connection closes");
    let unused = answered.elapsed();
    assert!(
        (HEAD_DEADLINE..HEAD_DEADLINE + CLOSE_WITHIN * 2).contains(&unused),
        "{unused:?}"
    );
    tokio::time::resume();
    server.finish().await;
    std::fs::remove_dir_all(dir).unwrap();
}

/// The server has the whole answer ready, but the client's window lets only two bytes through.
#[tokio::test]
async fn an_answer_that_waits_for_the_clients_window_is_not_cut() {
    let (server, addr, cert, dir) = https().await;
    let mut client = connect_tls(addr, cert, Some(b"\x02h2")).await.unwrap();
    // SETTINGS_INITIAL_WINDOW_SIZE is 2.
    client.write_all(&get(&[0, 4, 0, 0, 0, 2], "/peer")).await.unwrap();
    assert_eq!(data(&mut client).await, b"HT");
    tokio::time::pause();
    tokio::time::sleep(HEAD_DEADLINE * 2).await;
    // WINDOW_UPDATE.
    client.write_all(&frame(8, 0, 1, &[0, 0, 0, 100])).await.unwrap();
    assert_eq!(data(&mut client).await, b"TP/2.0 127.0.0.1 tls");
    tokio::time::resume();
    drop(client);
    server.finish().await;
    std::fs::remove_dir_all(dir).unwrap();
}
