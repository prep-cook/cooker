use super::*;
use crate::realtime::api::dialer::{build, proxy_scheme};

#[test]
fn relay_and_config_accept_the_same_proxy_settings() {
    for raw in ["", " direct ", "NONE"] {
        assert!(ck_config::usable_proxy(raw));
        assert!(build(raw).unwrap().is_none());
    }
    for raw in [
        "ftp://host",
        "http:host",
        "http://host:",
        "http://:8080",
        "socks5://host:65536",
    ] {
        assert!(!ck_config::usable_proxy(raw));
        assert!(build(raw).is_err());
    }
    for (raw, host, port) in [
        (" HTTP://ExAmPle.org ", "example.org", 80),
        ("https://[2001:db8::1]", "2001:db8::1", 443),
        ("socks5://user:pa ss@host", "host", 1080),
        ("socks5h://[::1]:999", "::1", 999),
    ] {
        assert!(ck_config::usable_proxy(raw));
        let dialer = build(raw).unwrap().unwrap();
        assert_eq!(dialer.address(), (host, port));
    }
    assert_eq!(proxy_scheme(" SOCKS5://u:p@host"), "socks5");
}

/// One scripted SOCKS5 exchange (`runSocks` in the Go harness); returns what the client sent.
async fn socks_server(listener: TcpListener, case: Value) -> Vec<u8> {
    let Ok((mut conn, _)) = listener.accept().await else {
        return vec![];
    };
    let mut sent = Vec::new();
    async fn read(conn: &mut TcpStream, n: usize, sent: &mut Vec<u8>) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; n];
        conn.read_exact(&mut buf).await.ok()?;
        sent.extend_from_slice(&buf);
        Some(buf)
    }
    let method = case["method"].as_u64().unwrap() as u8;
    let reply = unhex(case["reply"].as_str().unwrap());
    let run = async {
        let head = read(&mut conn, 2, &mut sent).await?;
        read(&mut conn, usize::from(head[1]), &mut sent).await?;
        conn.write_all(&[5, method]).await.ok()?;
        if method == 0xff {
            return None;
        }
        if method == 2 {
            let v = read(&mut conn, 2, &mut sent).await?;
            read(&mut conn, usize::from(v[1]), &mut sent).await?;
            let pl = read(&mut conn, 1, &mut sent).await?;
            read(&mut conn, usize::from(pl[0]), &mut sent).await?;
            let ok = case["auth_ok"].as_bool().unwrap();
            conn.write_all(&[1, u8::from(!ok)]).await.ok()?;
            if !ok {
                return None;
            }
        }
        let request = read(&mut conn, 4, &mut sent).await?;
        let address = match request[3] {
            1 => 4,
            4 => 16,
            _ => usize::from(read(&mut conn, 1, &mut sent).await?[0]),
        };
        read(&mut conn, address + 2, &mut sent).await?;
        conn.write_all(&reply).await.ok()?;
        if reply[1] == 0 {
            conn.write_all(b"hello").await.ok()?;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Some(())
    };
    let _ = run.await;
    sent
}

/// `runConnect`: the request headers, then the scripted response.
async fn connect_server(listener: TcpListener, response: String) -> Vec<u8> {
    let Ok((mut conn, _)) = listener.accept().await else {
        return vec![];
    };
    let mut sent = Vec::new();
    let mut byte = [0u8; 1];
    while !sent.ends_with(b"\r\n\r\n") && conn.read_exact(&mut byte).await.is_ok() {
        sent.push(byte[0]);
    }
    let _ = conn.write_all(response.as_bytes()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    sent
}

#[tokio::test]
async fn proxy_dialers_send_credentials_and_preserve_early_bytes() {
    for case in golden()["dialers"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let server = if case["kind"] == "socks" {
            tokio::spawn(socks_server(listener, case.clone()))
        } else {
            tokio::spawn(connect_server(listener, case["response"].as_str().unwrap().to_owned()))
        };
        let url = case["url"].as_str().unwrap().replacen("HOST", &host, 1);
        let target: SocketAddr = case["target"].as_str().unwrap().parse().unwrap();
        let dialed = build(&url).unwrap().unwrap().dial(target).await;
        match case["error"].as_str() {
            Some(_) if case["kind"] != "socks" => assert!(dialed.is_err(), "{name}"),
            Some(want) => assert_eq!(dialed.err().unwrap().replace(&host, "HOST"), want, "{name}"),
            None => {
                let mut conn = dialed.unwrap_or_else(|e| panic!("{name}: {e}"));
                let mut first = vec![0u8; 64];
                let n = tokio::time::timeout(Duration::from_millis(300), conn.read(&mut first))
                    .await
                    .map_or(0, |r| r.unwrap_or(0));
                assert_eq!(&first[..n], case["first_read"].as_str().unwrap().as_bytes(), "{name}");
            }
        }
        let sent = server.await.unwrap();
        let sent = if case["kind"] == "socks" {
            hex(&sent)
        } else {
            String::from_utf8(sent).unwrap()
        };
        assert_eq!(sent, case["sent"].as_str().unwrap(), "{name}");
    }
}

/// An `https` proxy: TLS to the proxy (verified, ALPN http/1.1), then `CONNECT` inside.
#[tokio::test]
async fn https_proxy_wraps_connect_in_tls() {
    use btls::ssl::{AlpnError, SslAcceptor, SslMethod};
    let (cert, key) = proxy_certificate();
    let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
    acceptor.set_private_key(&key).unwrap();
    acceptor.set_certificate(&cert).unwrap();
    let (alpn_tx, mut alpn_rx) = mpsc::unbounded_channel();
    acceptor.set_alpn_select_callback(move |_, offered| {
        let _ = alpn_tx.send(offered.to_vec());
        btls::ssl::select_next_proto(b"\x08http/1.1", offered).ok_or(AlpnError::NOACK)
    });
    let acceptor = acceptor.build();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        // The first client does not trust the certificate and aborts its handshake.
        let mut tls = loop {
            let (tcp, _) = listener.accept().await.unwrap();
            let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
            let mut tls = tokio_btls::SslStream::new(ssl, tcp).unwrap();
            if std::pin::Pin::new(&mut tls).accept().await.is_ok() {
                break tls;
            }
        };
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            tls.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        tls.write_all(b"HTTP/1.1 200 OK\r\n\r\ninside").await.unwrap();
        tls.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        String::from_utf8(request).unwrap()
    });

    let untrusted = build(&format!("https://u:p@{host}"))
        .unwrap()
        .unwrap()
        .dial(TARGET.parse().unwrap())
        .await;
    assert!(
        untrusted
            .err()
            .unwrap()
            .starts_with("HTTPS proxy TLS handshake failed: "),
        "a proxy certificate outside the trusted roots fails"
    );
    let mut conn = build(&format!("https://u:p@{host}"))
        .unwrap()
        .unwrap()
        .trusting(cert)
        .dial(TARGET.parse().unwrap())
        .await
        .unwrap();
    let mut first = [0u8; 6];
    conn.read_exact(&mut first).await.unwrap();
    assert_eq!(&first, b"inside");
    assert_eq!(
        server.await.unwrap(),
        "CONNECT 20.42.0.20:443 HTTP/1.1\r\nHost: 20.42.0.20:443\r\nUser-Agent: Go-http-client/1.1\r\nProxy-Authorization: Basic dTpw\r\n\r\n"
    );
    let mut offered = None;
    while let Ok(alpn) = alpn_rx.try_recv() {
        offered = Some(alpn);
    }
    assert_eq!(offered.as_deref(), Some(&b"\x08http/1.1"[..]));
}

fn proxy_certificate() -> (btls::x509::X509, btls::pkey::PKey<btls::pkey::Private>) {
    use btls::asn1::Asn1Time;
    use btls::bn::BigNum;
    use btls::ec::{EcGroup, EcKey};
    use btls::hash::MessageDigest;
    use btls::nid::Nid;
    use btls::pkey::PKey;
    use btls::x509::extension::SubjectAlternativeName;
    use btls::x509::{X509, X509NameBuilder};

    let key =
        PKey::from_ec_key(EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_nid(Nid::COMMONNAME, "proxy.test").unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_serial_number(&BigNum::from_u32(7).unwrap().to_asn1_integer().unwrap())
        .unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    let san = SubjectAlternativeName::new()
        .ip("127.0.0.1")
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(&san).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let cert = cert.build();

    (cert, key)
}

#[tokio::test]
async fn connect_bounds_the_response_head() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let head = format!("HTTP/1.1 200 OK\r\nX: {}\r\n\r\n", "a".repeat(64 << 10));
    let server = tokio::spawn(connect_server(listener, head));
    let dialer = build(&url).unwrap().unwrap();
    assert!(dialer.dial(TARGET.parse().unwrap()).await.is_err());
    server.await.unwrap();
}
