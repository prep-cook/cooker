//! Source: cooker-next P2C `ck-translate/tests/exec_vertex/imagen.rs`; shared loopback TLS fixture.
#![allow(dead_code)]
use serde_json::{Value, json};

pub const TOKEN: &str = r#"{"access_token":"ya29.vertex-test","token_type":"Bearer","expires_in":3600}"#;
/// `vertex_go.json` `sa_imagen_predict`'s answer.
pub const PREDICTIONS: &str = r#"{"predictions":[{"bytesBase64Encoded":"iVBORw0KGgo=","mimeType":"image/jpeg"},{"bytesBase64Encoded":"AAAA"},{"mimeType":"image/png"}]}"#;

pub fn fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/vertex_go.json")).unwrap()
}

pub fn scenario(name: &str) -> Value {
    let fixture = fixture();
    fixture["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == name)
        .unwrap()
        .clone()
}

/// The client body `name` recorded from the old route.
pub fn recorded_output(name: &str) -> Value {
    serde_json::from_str(scenario(name)["output"].as_str().unwrap()).unwrap()
}

/// The upload bytes `name` recorded at `:predict`.
pub fn recorded_predict_text(name: &str) -> String {
    let case = scenario(name);
    let request = case["requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|r| r.contains(":predict "))
        .unwrap();
    request.split_once("\r\n\r\n").unwrap().1.to_owned()
}

/// Each request's target and body, in arrival order.
type Requests = std::sync::Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

/// A service account always reaches Google's hosts; here every connection goes through a
/// local CONNECT proxy that terminates TLS with `vertex_go.json`'s certificate for
/// `*.googleapis.com` and answers the scripted replies in order. The resolve hooks send the
/// Google hosts to a closed local port, so a request that skipped the proxy fails locally.
pub struct GoogleProxy {
    pub addr: std::net::SocketAddr,
    requests: Requests,
}

impl GoogleProxy {
    pub async fn start(replies: Vec<&'static str>) -> Self {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Requests::default();
        let sink = requests.clone();
        let tls = &fixture()["tls"];
        let cert = btls::x509::X509::from_pem(tls["leaf_pem"].as_str().unwrap().as_bytes()).unwrap();
        let key = btls::pkey::PKey::private_key_from_pem(tls["leaf_key_pem"].as_str().unwrap().as_bytes()).unwrap();
        let mut builder = btls::ssl::SslAcceptor::mozilla_intermediate_v5(btls::ssl::SslMethod::tls()).unwrap();
        builder.set_certificate(&cert).unwrap();
        builder.set_private_key(&key).unwrap();
        let acceptor = builder.build();
        tokio::spawn(async move {
            for reply in replies {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).await.unwrap();
                    head.push(byte[0]);
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
                let mut stream = tokio_btls::SslStream::new(ssl, socket).unwrap();
                std::pin::Pin::new(&mut stream).accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let (mut target, mut length) = (String::new(), 0);
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    if target.is_empty() {
                        target = line.split(' ').nth(1).unwrap_or_default().to_owned();
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                sink.lock().unwrap().push((target, body));
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                let stream = reader.get_mut();
                stream.write_all(answer.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            }
        });
        Self { addr, requests }
    }

    pub fn requests(&self) -> Vec<(String, Vec<u8>)> {
        self.requests.lock().unwrap().clone()
    }

    /// The production executor with only the mock certificate and local addresses.
    pub fn executor(&self) -> ck_provider::vertex::VertexExecutor {
        let ca = fixture()["tls"]["ca_pem"].as_str().unwrap().as_bytes().to_vec();
        let closed = "127.0.0.1:9".parse().unwrap();
        let hooks = ck_provider::proxy::Hooks {
            trust: Some(wreq::tls::trust::CertStore::from_pem_certs([ca.as_slice()]).unwrap()),
            resolve: [
                "us-central1-aiplatform.googleapis.com",
                "oauth2.googleapis.com",
                "aiplatform.googleapis.com",
            ]
            .map(|host| (host.to_owned(), closed))
            .into(),
        };
        ck_provider::vertex::VertexExecutor::with_hooks(hooks, now)
    }

    pub fn metadata(&self) -> serde_json::Map<String, Value> {
        json!({
            "type": "vertex",
            "project_id": "proj",
            "proxy_url": format!("http://{}", self.addr),
            "service_account": {
                "type": "service_account",
                "project_id": "proj",
                "client_email": "runner@proj.iam.gserviceaccount.com",
                "private_key": fixture()["keys"]["pkcs8"],
                "token_uri": "https://oauth2.googleapis.com/token"
            }
        })
        .as_object()
        .unwrap()
        .clone()
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}
