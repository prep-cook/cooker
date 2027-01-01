use std::pin::Pin;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::*;

async fn head<R: tokio::io::AsyncBufRead + Unpin>(reader: &mut R) -> String {
    let mut head = String::new();
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        head.push_str(&line);
        if line == "\r\n" {
            return head;
        }
    }
}

async fn answer(socket: TcpStream, acceptor: btls::ssl::SslAcceptor) {
    let mut proxy = BufReader::new(socket);
    let connect = head(&mut proxy).await;
    assert_eq!(connect.lines().next(), Some("CONNECT api.x.ai:443 HTTP/1.1"));
    let mut socket = proxy.into_inner();
    socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
    let mut tls = tokio_btls::SslStream::new(ssl, socket).unwrap();
    Pin::new(&mut tls).accept().await.unwrap();
    let mut tls = BufReader::new(tls);
    let request = head(&mut tls).await.to_ascii_lowercase();
    assert_eq!(request.lines().next(), Some("post /v1/tokenize-text http/1.1"));
    assert!(request.lines().any(|line| line == "authorization: bearer test-sign-in"));
    let body = format!(r#"{{"model":"{MODEL}","text":"hi"}}"#);
    let mut actual = vec![0; body.len()];
    tls.read_exact(&mut actual).await.unwrap();
    assert_eq!(actual, body.as_bytes());
    let reply = r#"{"token_ids":[{"token_id":1,"string_token":"hi","token_bytes":[104,105]}]}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    );
    tls.get_mut().write_all(response.as_bytes()).await.unwrap();
    tls.get_mut().shutdown().await.unwrap();
}

#[tokio::test]
async fn xai_count_uses_the_native_api_for_a_chat_proxy_sign_in() {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../ck-provider/tests/fixtures/vertex_go.json")).unwrap();
    let pem = |name: &str| fixture["tls"][name].as_str().unwrap().as_bytes();
    let mut acceptor = btls::ssl::SslAcceptor::mozilla_intermediate_v5(btls::ssl::SslMethod::tls()).unwrap();
    acceptor
        .set_certificate(&btls::x509::X509::from_pem(pem("leaf_pem")).unwrap())
        .unwrap();
    acceptor
        .set_private_key(&btls::pkey::PKey::private_key_from_pem(pem("leaf_key_pem")).unwrap())
        .unwrap();
    let acceptor = acceptor.build();
    let trust = wreq::tls::trust::CertStore::from_pem_certs([pem("ca_pem")]).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let upstream = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        answer(socket, acceptor).await;
    });
    let client = wreq::Client::builder()
        .proxy(wreq::Proxy::all(&proxy).unwrap())
        .tls_cert_store(trust)
        .tls_verify_hostname(false)
        .http1_only()
        .build()
        .unwrap();
    let mut executors = executors();
    executors.openai.xai = ck_provider::xai::XaiExecutor::with_client(client);
    let mut credential = credential(ck_provider::xai_auth::CLI_CHAT_PROXY_BASE_URL);
    credential.source = Source::Runtime;
    credential.attributes.remove("api_key");
    credential.metadata = json!({"auth_kind":"oauth","access_token":"test-sign-in"})
        .as_object()
        .unwrap()
        .clone();
    let exchange = Exchange::new(credential, MODEL, "/v1/responses/input_tokens");
    let body = format!(r#"{{"model":"{MODEL}","input":"hi"}}"#);
    let streams = Streams::new();
    let run = run_on(
        &streams,
        &executors,
        &exchange,
        Client::Responses,
        Operation::CountTokens,
        (&body, 32, Sessions::default()),
    )
    .await;
    let (result, published, _) = produce(&streams, run.started.unwrap()).await;
    result.unwrap();
    upstream.await.unwrap();
    assert_eq!(published.terminal, Some(Terminal::Done));
    assert!(
        records(&published)
            .iter()
            .any(|record| record.contains("\"input_tokens\":5"))
    );
}
