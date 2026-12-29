//! The proxy sees the decoded credentials. Only an authenticated tunnel reaches the upstream.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::atomic::Ordering::SeqCst;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const HOST: &str = "chatgpt.com";
const USER: &str = "user@:/#%é";
const PASS: &str = "pass@:/#%雪";
const ENCODED: &str = "user%40%3A%2F%23%25%C3%A9:pass%40%3A%2F%23%25%E9%9B%AA";

async fn http(socket: &mut TcpStream, port: u16, password: &str) {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.unwrap());
    }
    let head = String::from_utf8(head).unwrap();
    assert!(head.starts_with(&format!("CONNECT {HOST}:{port} ")));
    let token = STANDARD.encode(format!("{USER}:{password}"));
    assert!(head.lines().any(|line| {
        line.split_once(':').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("Proxy-Authorization") && value.trim() == format!("Basic {token}")
        })
    }));
    let response = if password == PASS {
        "HTTP/1.1 200 Connection established\r\n\r\n"
    } else {
        "HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic\r\n\r\n"
    };
    socket.write_all(response.as_bytes()).await.unwrap();
}

async fn counted(socket: &mut TcpStream) -> Vec<u8> {
    let mut bytes = vec![0; socket.read_u8().await.unwrap() as usize];
    socket.read_exact(&mut bytes).await.unwrap();
    bytes
}

async fn socks(socket: &mut TcpStream, port: u16, password: &str) {
    assert_eq!(socket.read_u8().await.unwrap(), 5);
    assert!(counted(socket).await.contains(&2));
    socket.write_all(&[5, 2]).await.unwrap();
    assert_eq!(socket.read_u8().await.unwrap(), 1);
    assert_eq!(counted(socket).await, USER.as_bytes());
    assert_eq!(counted(socket).await, password.as_bytes());
    if password != PASS {
        socket.write_all(&[1, 1]).await.unwrap();
        return;
    }
    socket.write_all(&[1, 0]).await.unwrap();
    let mut connect = [0; 4];
    socket.read_exact(&mut connect).await.unwrap();
    assert_eq!(connect, [5, 1, 0, 3]);
    assert_eq!(counted(socket).await, HOST.as_bytes());
    assert_eq!(socket.read_u16().await.unwrap(), port);
    socket.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 0]).await.unwrap();
}

async fn tunnel(listener: &TcpListener, scheme: &str, target: SocketAddr, password: &str) {
    let (mut socket, _) = listener.accept().await.unwrap();
    if scheme == "http" {
        http(&mut socket, target.port(), password).await;
    } else {
        socks(&mut socket, target.port(), password).await;
    }
    if password == PASS {
        let mut upstream = TcpStream::connect(target).await.unwrap();
        tokio::spawn(async move {
            let _ = tokio::io::copy_bidirectional(&mut socket, &mut upstream).await;
        });
    }
}

async fn exercise(password: &str) {
    let (ca, addr, accepted) = crate::test_tls::counting_upstream(HOST, b"\x08http/1.1").await;
    let hooks = Hooks {
        trust: Some(CertStore::from_pem_stack(ca).unwrap()),
        resolve: vec![(HOST.into(), addr)],
    };
    let url = format!("https://{HOST}:{}/", addr.port());
    let go = GoClients::new(hooks.clone());
    let tls = crate::tls::Transport::new(hooks.clone());
    let chrome = crate::codex_tls::Transport::new(hooks);
    let login = ENCODED.replace("pass", if password == PASS { "pass" } else { "wrong" });
    for scheme in ["http", "socks5", "socks5h"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = Proxy::parse(&format!("{scheme}://{login}@{}", listener.local_addr().unwrap()));
        let profiles = tls.clients(&proxy, None).unwrap();
        for client in [
            go.get(&proxy),
            profiles.native.clone(),
            profiles.oauth.clone(),
            chrome.for_url(&url, &proxy, false, None),
        ] {
            let before = accepted.load(SeqCst);
            let exchange = async {
                tokio::join!(
                    tunnel(&listener, scheme, addr, password),
                    send(&client, &url, GoHeaders::new(), "{}", None)
                )
            };
            let (_, result) = tokio::time::timeout(std::time::Duration::from_secs(5), exchange)
                .await
                .unwrap();
            if password == PASS {
                let response = result.unwrap();
                assert_eq!(response.status, 200);
                assert_eq!(read_all(response.body, 16, false).await.unwrap(), "ok");
                assert_eq!(accepted.load(SeqCst), before + 1);
            } else {
                assert_eq!(accepted.load(SeqCst), 0);
                let error = result.err().expect("wrong password");
                assert_eq!((error.status, error.scope), (502, FailureScope::Transport));
                assert_eq!(error.body, "proxy connection failed", "{scheme}");
            }
        }
    }
}

#[tokio::test]
async fn authenticated_tunnels_decode_both_fields() {
    exercise(PASS).await;
}

#[tokio::test]
async fn refused_tunnels_name_the_proxy_and_never_dial_directly() {
    exercise("wrong@:/#%雪").await;
}
