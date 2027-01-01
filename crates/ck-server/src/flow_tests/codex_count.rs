use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::Request;
use ck_provider::codex::CodexExecutor;
use ck_provider::codex_oauth::CodexOAuth;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt as _;

use super::Runtime;
use super::chat_rejection::configured_quota_runtime;
use super::codex_bootstrap::WHOLE;
use super::stream_upstream::{Reply, StreamUpstream};

const BASE: &str = "https://api.openai.com/v1";
const MODEL: &str = "gpt-6-luna";
const COUNT: &str = "/v1/responses/input_tokens";
const ANSWER: &str = r#"{"object":"response.input_tokens","input_tokens":8}"#;

fn keys(base: &str) -> String {
    format!(
        "api-keys:
  codex:
    - base-url: '{base}'
      keys: [{{api-key: mock-key}}]
      models: [{{name: {MODEL}}}]
      request-scoped-errors:
        - {{status: 400, match: [unknown_parameter], action: stop-and-cooldown}}
"
    )
}

fn login(rt: &Runtime, base: &str) -> ck_provider::credential::Credential {
    let config = rt.config();
    let path = config.auth_dir.join("codex.json");
    let body = json!({"type":"codex","plan_type":"plus","access_token":"mock-login","priority":10});
    let mut credential = ck_provider::credentials::from_file(&config.auth_dir, &path, body.to_string().as_bytes())
        .unwrap()
        .unwrap();
    credential.attributes.insert("base_url".into(), base.into());
    credential
}

async fn tunnel(socket: TcpStream, target: SocketAddr, acceptor: btls::ssl::SslAcceptor) {
    let mut proxy = BufReader::new(socket);
    let mut line = String::new();
    proxy.read_line(&mut line).await.unwrap();
    assert_eq!(line, "CONNECT api.openai.com:443 HTTP/1.1\r\n");
    loop {
        line.clear();
        assert_ne!(proxy.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    let mut socket = proxy.into_inner();
    socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    let ssl = btls::ssl::Ssl::new(acceptor.context()).unwrap();
    let mut tls = tokio_btls::SslStream::new(ssl, socket).unwrap();
    Pin::new(&mut tls).accept().await.unwrap();
    let mut upstream = TcpStream::connect(target).await.unwrap();
    tokio::io::copy_bidirectional(&mut tls, &mut upstream).await.unwrap();
}

/// Keep the official origin and TLS handshake while sending all its traffic to the mock.
async fn install_proxy(rt: &mut Arc<Runtime>, upstream: &StreamUpstream) -> JoinHandle<()> {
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
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let client = wreq::Client::builder()
        .proxy(wreq::Proxy::https(&proxy).unwrap())
        .tls_cert_store(trust)
        .tls_verify_hostname(false)
        .http1_only()
        .build()
        .unwrap();
    Arc::get_mut(rt).unwrap().executors.codex = CodexExecutor::with_client(client.clone(), CodexOAuth::new(client));
    let target = upstream.addr();
    tokio::spawn(async move {
        let mut tunnels = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let (socket, _) = accepted.unwrap();
                    tunnels.spawn(tunnel(socket, target, acceptor.clone()));
                }
                Some(joined) = tunnels.join_next() => joined.unwrap(),
            }
        }
    })
}

async fn post(rt: &Arc<Runtime>, path: &str, key: &str, body: &Value) -> (u16, Value) {
    let request = Request::post(path)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let reply = crate::router(rt.clone()).oneshot(request).await.unwrap();
    let status = reply.status().as_u16();
    let bytes = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&bytes))),
    )
}

fn responses() -> Value {
    json!({"model":MODEL,"input":[{"role":"user","content":"first"},{"role":"assistant","content":"earlier"},
        {"role":"user","content":"again"}], "instructions":"be brief", "max_output_tokens":64, "store":false,
        "tools":[{"type":"function","name":"lookup","parameters":{"type":"object","properties":{}}},
            {"type":"web_search"}], "tool_choice":"auto", "parallel_tool_calls":false, "reasoning":{"effort":"high"},
        "text":{"format":{"type":"text"}}, "truncation":"disabled", "include":["reasoning.encrypted_content"],
        "prompt_cache_key":"cache", "temperature":0.5, "service_tier":"default", "metadata":{"a":"b"},
        "user":"fixture", "safety_identifier":"fixture"})
}

fn messages() -> Value {
    json!({"model":MODEL,"system":"be brief","max_tokens":64,"messages":[{"role":"user","content":"first"},
        {"role":"assistant","content":"earlier"},{"role":"user","content":"again"}],
        "tools":[{"name":"lookup","input_schema":{"type":"object","properties":{}}}]})
}

fn gemini() -> Value {
    json!({"systemInstruction":{"parts":[{"text":"be brief"}]}, "contents":[{"role":"user","parts":[{"text":"first"}]},
        {"role":"model","parts":[{"text":"earlier"}]},{"role":"user","parts":[{"text":"again"}]}],
        "tools":[{"functionDeclarations":[{"name":"lookup","parameters":{"type":"object","properties":{}}}]}]})
}

#[tokio::test]
async fn codex_count_projects_generation_for_all_clients_without_debit() {
    let upstream = StreamUpstream::start((0..3).flat_map(|_| [Reply::sse(WHOLE), Reply::json(ANSWER)])).await;
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, mut rt) = configured_quota_runtime(&dir, &keys(BASE), "codex").await;
    let proxy = install_proxy(&mut rt, &upstream).await;
    let gemini_base = format!("/v1beta/models/{MODEL}");
    for (generate, count, body, expected) in [
        (
            "/v1/responses",
            COUNT,
            responses(),
            serde_json::from_str(ANSWER).unwrap(),
        ),
        (
            "/v1/messages",
            "/v1/messages/count_tokens",
            messages(),
            json!({"input_tokens":8}),
        ),
        (
            &format!("{gemini_base}:generateContent"),
            &format!("{gemini_base}:countTokens"),
            gemini(),
            json!({"totalTokens":8}),
        ),
    ] {
        let (status, reply) = post(&rt, generate, "plain-key", &body).await;
        assert_eq!(status, 200, "{generate}: {reply}");
        assert_eq!(post(&rt, count, "demo-key", &body).await, (200, expected));
    }
    let seen = upstream.captured();
    assert_eq!(seen.len(), 6);
    let (pairs, []) = seen.as_chunks::<2>() else {
        unreachable!()
    };
    for [generation, count] in pairs {
        assert_eq!(generation.path, "/v1/responses");
        assert_eq!((count.method.as_str(), count.path.as_str()), ("POST", COUNT));
        assert_eq!(count.header("accept"), Some("application/json"));
        assert_eq!(count.header("authorization"), Some("Bearer mock-key"));
        let mut sent: Value = serde_json::from_slice(&generation.body).unwrap();
        let actual: Value = serde_json::from_slice(&count.body).unwrap();
        sent.as_object_mut().unwrap().retain(|field, _| {
            matches!(
                field.as_str(),
                "model"
                    | "input"
                    | "instructions"
                    | "tools"
                    | "tool_choice"
                    | "parallel_tool_calls"
                    | "reasoning"
                    | "text"
                    | "truncation"
            )
        });
        assert_eq!(actual, sent);
        assert_eq!(actual["model"], MODEL);
        assert!(actual.to_string().contains("be brief"), "{actual}");
        assert_eq!(actual["tools"][0]["name"], "lookup", "{actual}");
        for entry in ["first", "earlier", "again"] {
            assert!(actual["input"].to_string().contains(entry), "{actual}");
        }
    }
    proxy.abort();
    rt.finish_shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 0);
}

#[tokio::test]
async fn codex_count_skips_the_preferred_sign_in_and_a_400_does_not_cool_the_key() {
    let login_upstream = StreamUpstream::start([Reply::sse(WHOLE)]).await;
    let refusal =
        r#"{"error":{"type":"invalid_request_error","code":"unknown_parameter","message":"unrecognized parameter"}}"#;
    let missing = r#"{"error":{"code":"model_not_found","type":"invalid_request_error","message":"Model not found"}}"#;
    let key_upstream = StreamUpstream::start([
        Reply::status(400, "application/json", refusal),
        Reply::json(ANSWER),
        Reply::status(404, "application/json", missing),
    ])
    .await;
    let mut rt = crate::testing::runtime(&keys(BASE)).await;
    let proxy = install_proxy(&mut rt, &key_upstream).await;
    let mut credentials = ck_provider::credentials::from_config(&rt.config());
    credentials.push(login(&rt, &login_upstream.url()));
    rt.store().reconcile(credentials);
    let body = json!({"model":MODEL,"input":"hi","store":false});
    assert_eq!(post(&rt, "/v1/responses", "plain-key", &body).await.0, 200);
    assert_eq!(
        login_upstream.captured()[0].header("authorization"),
        Some("Bearer mock-login")
    );
    assert!(key_upstream.captured().is_empty());
    let (status, error) = post(&rt, COUNT, "plain-key", &body).await;
    assert_eq!(status, 400, "{error}");
    assert_eq!(
        post(&rt, COUNT, "plain-key", &body).await,
        (200, serde_json::from_str(ANSWER).unwrap())
    );
    let (status, error) = post(&rt, COUNT, "plain-key", &body).await;
    assert_eq!(status, 404, "{error}");
    assert_eq!(error["error"]["code"], "model_not_found");
    assert_eq!(login_upstream.requests(), 1);
    assert_eq!(key_upstream.requests(), 3);
    rt.finish_shutdown().await.unwrap();
    proxy.abort();
}

#[tokio::test]
async fn codex_count_refuses_a_sign_in_and_a_key_on_another_base() {
    let upstream = StreamUpstream::start([]).await;
    let mut rt = crate::testing::runtime(&keys(&upstream.url())).await;
    let proxy = install_proxy(&mut rt, &upstream).await;
    let body = json!({"model":MODEL,"input":"hi"});
    for with_login in [false, true] {
        if with_login {
            rt.store().reconcile(vec![login(&rt, BASE)]);
        }
        let (status, answer) = post(&rt, COUNT, "plain-key", &body).await;
        assert_eq!(status, 400, "{answer}");
        assert_eq!(answer["error"]["message"], ck_provider::pipeline::LOCAL_COUNT);
    }
    assert_eq!(upstream.requests(), 0);
    rt.finish_shutdown().await.unwrap();
    proxy.abort();
}
