use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::Runtime;
use super::stream_upstream::{Reply, StreamUpstream};

const MODEL: &str = "gemini-2.5-pro";
const GOOGLE_COUNT: &str = r#"{"totalTokens":23}"#;
const INSTRUCTIONS: &str = "Follow the orbit.";
const HISTORY: [&str; 3] = ["Where is the moon?", "Near the horizon.", "What about Mars?"];

async fn count(rt: Arc<Runtime>, model: &str) -> (StatusCode, Value) {
    let body = json!({
        "model": model,
        "instructions": INSTRUCTIONS,
        "tools": [{"type":"function","name":"lookup","parameters":{"type":"object",
            "properties":{"planet":{"type":"string"}}}}],
        "input": [
            {"role":"user","content":HISTORY[0]},
            {"role":"assistant","content":HISTORY[1]},
            {"role":"user","content":HISTORY[2]},
        ],
    });
    post_count(rt, "/v1/responses/input_tokens", body).await
}

async fn post_count(rt: Arc<Runtime>, path: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::post(path)
        .header("authorization", "Bearer demo-key")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = crate::router(rt).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn counted(rt: Arc<Runtime>, model: &str, upstream: &StreamUpstream, path: &str) -> Value {
    let (status, body) = count(rt, model).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"object":"response.input_tokens","input_tokens":23}));
    let captured = upstream.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].method, "POST");
    assert_eq!(captured[0].path, path);
    serde_json::from_slice(&captured[0].body).unwrap()
}

fn assert_google_context(body: &Value) {
    assert_eq!(body["systemInstruction"]["parts"][0]["text"], INSTRUCTIONS);
    let tools = &body["tools"][0]["functionDeclarations"][0];
    assert_eq!(tools["name"], "lookup");
    assert!(tools.to_string().contains("planet"), "{tools}");
    let contents = body["contents"].as_array().unwrap();
    assert_eq!(contents.len(), HISTORY.len());
    for ((turn, role), text) in contents.iter().zip(["user", "model", "user"]).zip(HISTORY) {
        assert_eq!(turn["role"], role);
        assert_eq!(turn["parts"][0]["text"], text);
    }
}

async fn google_key(provider: &str, upstream: &StreamUpstream) -> Arc<Runtime> {
    crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  {provider}:\n    - {{base-url: '{}', keys: [{{api-key: fixture}}]}}\n",
        upstream.url()
    ))
    .await
}

#[tokio::test]
async fn gemini_api_key_counts_responses_context() {
    let upstream = StreamUpstream::start([Reply::json(GOOGLE_COUNT)]).await;
    let rt = google_key("gemini", &upstream).await;
    let body = counted(rt, MODEL, &upstream, &format!("/v1beta/models/{MODEL}:countTokens")).await;
    assert_google_context(&body["generateContentRequest"]);
}

#[tokio::test]
async fn vertex_counts_responses_context() {
    let upstream = StreamUpstream::start([Reply::json(GOOGLE_COUNT)]).await;
    let rt = google_key("vertex", &upstream).await;
    let path = format!("/v1/publishers/google/models/{MODEL}:countTokens");
    let body = counted(rt, MODEL, &upstream, &path).await;
    assert_google_context(&body);
}

#[tokio::test]
async fn antigravity_counts_responses_context() {
    let upstream = StreamUpstream::start([Reply::json(GOOGLE_COUNT)]).await;
    let rt = crate::testing::runtime("access: {api-keys: [demo-key]}\n").await;
    let config = rt.config();
    let login = json!({"type":"antigravity","access_token":"fake-access","project_id":"p",
        "expired":"2099-01-01T00:00:00Z","base_url":upstream.url()});
    let credential = ck_provider::credentials::from_file(
        &config.auth_dir,
        &config.auth_dir.join("count.json"),
        login.to_string().as_bytes(),
    )
    .unwrap()
    .unwrap();
    assert!(rt.store().add_runtime(credential));
    let body = counted(rt, "gemini-3.5-flash-lite", &upstream, "/v1internal:countTokens").await;
    assert_google_context(&body["request"]);
}

#[tokio::test]
async fn claude_counts_responses_context() {
    const MODEL: &str = "claude-sonnet-4-5-20250929";
    let upstream = StreamUpstream::start([Reply::json(r#"{"input_tokens":23}"#)]).await;
    let mut rt = crate::testing::runtime(&format!(
        "access: {{api-keys: [demo-key]}}\napi-keys:\n  claude:\n    - {{keys: [{{api-key: fixture}}], models: [{{name: {MODEL}}}]}}\n"
    ))
    .await;
    let tls = claude_loopback(&mut rt, &upstream).await;
    let body = counted(rt, MODEL, &upstream, "/v1/messages/count_tokens?beta=true").await;
    tls.abort();
    let _ = tls.await;
    assert!(body["system"].to_string().contains(INSTRUCTIONS), "{body}");
    assert_eq!(body["tools"][0]["name"], "lookup");
    assert_eq!(
        body["tools"][0]["input_schema"]["properties"]["planet"]["type"],
        "string"
    );
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), HISTORY.len());
    for ((turn, role), text) in messages.iter().zip(["user", "assistant", "user"]).zip(HISTORY) {
        assert_eq!(turn["role"], role);
        assert!(turn["content"].to_string().contains(text), "{turn}");
    }
}

#[tokio::test]
async fn compatible_claude_counts_each_protocol_without_charging_or_cooling() {
    const MODEL: &str = "compatible-model";
    const COUNT: &str = r#"{"input_tokens":31}"#;
    const REFUSAL: &str = "this account has no token-counting endpoint";
    const UNAUTHORIZED: &str = "fixture key rejected";
    let upstream = StreamUpstream::start(
        [401, 404, 405, 501]
            .map(|status| Reply::status(status, "text/plain", UNAUTHORIZED))
            .into_iter()
            .chain((0..3).map(|_| Reply::json(COUNT))),
    )
    .await;
    let entries = format!(
        "api-keys:\n  claude:\n    - {{base-url: '{}/anthropic/', keys: [{{api-key: fixture}}], models: [{{name: {MODEL}}}]}}\n",
        upstream.url()
    );
    let dir = tempfile::tempdir().unwrap();
    let (counts, writer, rt) = super::chat_rejection::configured_quota_runtime(&dir, &entries, "claude").await;
    for (status, message) in [(401, UNAUTHORIZED), (400, REFUSAL), (400, REFUSAL), (400, REFUSAL)] {
        let (got, body) = count(rt.clone(), MODEL).await;
        assert_eq!(got, status, "{body}");
        assert_eq!(body["error"]["message"], message);
        assert_no_claude_cooldown(&rt);
    }
    assert_eq!(
        count(rt.clone(), MODEL).await,
        (
            StatusCode::OK,
            json!({"object":"response.input_tokens","input_tokens":31})
        )
    );
    assert_eq!(
        post_count(
            rt.clone(),
            "/v1/messages/count_tokens",
            json!({"model":MODEL,"messages":[{"role":"user","content":HISTORY[0]}]})
        )
        .await,
        (StatusCode::OK, json!({"input_tokens":31}))
    );
    assert_eq!(
        post_count(
            rt.clone(),
            &format!("/v1beta/models/{MODEL}:countTokens"),
            json!({"contents":[{"role":"user","parts":[{"text":HISTORY[0]}]}]})
        )
        .await,
        (StatusCode::OK, json!({"totalTokens":31}))
    );
    let requests = upstream.captured();
    assert_eq!(requests.len(), 7);
    for captured in &requests {
        assert_eq!(captured.method, "POST");
        assert_eq!(captured.path, "/anthropic/v1/messages/count_tokens?beta=true");
        let body: Value = serde_json::from_slice(&captured.body).unwrap();
        assert_eq!(body["model"], MODEL);
        assert!(
            body["messages"][0]["content"].to_string().contains(HISTORY[0]),
            "{body}"
        );
        assert!(body.get("max_tokens").is_none(), "{body}");
    }
    let body: Value = serde_json::from_slice(&requests[4].body).unwrap();
    assert!(body["system"].to_string().contains(INSTRUCTIONS), "{body}");
    assert_eq!(body["tools"][0]["name"], "lookup");
    rt.finish_shutdown().await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(counts.used("key-2"), 0);
}

fn assert_no_claude_cooldown(rt: &Runtime) {
    let selector = rt.control.selector().upstream();
    for credential in rt.store.snapshot() {
        assert!(
            selector
                .records(
                    &credential.id,
                    "claude",
                    std::time::Instant::now(),
                    std::time::SystemTime::now()
                )
                .is_empty()
        );
    }
}

// Keep the official HTTPS origin and pin its connection to the loopback mock.
pub(super) async fn claude_loopback(rt: &mut Arc<Runtime>, upstream: &StreamUpstream) -> tokio::task::JoinHandle<()> {
    use btls::asn1::Asn1Time;
    use btls::bn::BigNum;
    use btls::ec::{EcGroup, EcKey};
    use btls::hash::MessageDigest;
    use btls::nid::Nid;
    use btls::pkey::PKey;
    use btls::ssl::{Ssl, SslAcceptor, SslMethod};
    use btls::x509::{X509, X509NameBuilder, extension::SubjectAlternativeName};
    use tokio::net::{TcpListener, TcpStream};

    const HOST: &str = "api.anthropic.com";
    let key =
        PKey::from_ec_key(EcKey::generate(&EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()).unwrap()).unwrap();
    let mut name = X509NameBuilder::new().unwrap();
    name.append_entry_by_nid(Nid::COMMONNAME, HOST).unwrap();
    let name = name.build();
    let mut cert = X509::builder().unwrap();
    cert.set_version(2).unwrap();
    cert.set_serial_number(&BigNum::from_u32(1).unwrap().to_asn1_integer().unwrap())
        .unwrap();
    cert.set_subject_name(&name).unwrap();
    cert.set_issuer_name(&name).unwrap();
    cert.set_pubkey(&key).unwrap();
    cert.set_not_before(&Asn1Time::days_from_now(0).unwrap()).unwrap();
    cert.set_not_after(&Asn1Time::days_from_now(1).unwrap()).unwrap();
    let san = SubjectAlternativeName::new()
        .dns(HOST)
        .build(&cert.x509v3_context(None, None))
        .unwrap();
    cert.append_extension(&san).unwrap();
    cert.sign(&key, MessageDigest::sha256()).unwrap();
    let cert = cert.build();
    let mut acceptor = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
    acceptor.set_certificate(&cert).unwrap();
    acceptor.set_private_key(&key).unwrap();
    let acceptor = acceptor.build();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trust = wreq::tls::trust::CertStore::from_pem_certs([cert.to_pem().unwrap().as_slice()]).unwrap();
    let client = wreq::Client::builder()
        .no_proxy()
        .redirect(wreq::redirect::Policy::none())
        .resolve(HOST, listener.local_addr().unwrap())
        .tls_cert_store(trust)
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let target = upstream.url().trim_start_matches("http://").to_owned();
    Arc::get_mut(rt).unwrap().executors.claude =
        ck_provider::claude::ClaudeExecutor::with_client(client, "https://api.anthropic.com");
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            let mut tls = tokio_btls::SslStream::new(Ssl::new(acceptor.context()).unwrap(), tcp).unwrap();
            std::pin::Pin::new(&mut tls).accept().await.unwrap();
            let mut mock = TcpStream::connect(&target).await.unwrap();
            let _ = tokio::io::copy_bidirectional(&mut tls, &mut mock).await;
        }
    })
}
