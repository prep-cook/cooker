//! Endpoint addresses, and the service-account steps against `tests/fixtures/vertex_go.json`,
//! recorded from Go's token exchange, key normalization and `-vertex-import`.
//! Google hosts are reached through a local CONNECT proxy that
//! terminates TLS with the fixture's test CA, as in the Go generator.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};

use super::*;

#[path = "vertex_tests/credentials.rs"]
mod credentials;

fn fixture() -> &'static Value {
    static PARSED: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    PARSED.get_or_init(|| serde_json::from_str(include_str!("../tests/fixtures/vertex_go.json")).unwrap())
}

/// The JWT clock for the scenario running (Go's recorded `iat` + 10 s).
static NOW: AtomicI64 = AtomicI64::new(0);

fn now() -> i64 {
    NOW.load(Ordering::SeqCst)
}

fn acceptor() -> btls::ssl::SslAcceptor {
    let tls = &fixture()["tls"];
    let cert = btls::x509::X509::from_pem(tls["leaf_pem"].as_str().unwrap().as_bytes()).unwrap();
    let key = btls::pkey::PKey::private_key_from_pem(tls["leaf_key_pem"].as_str().unwrap().as_bytes()).unwrap();
    let mut builder = btls::ssl::SslAcceptor::mozilla_intermediate_v5(btls::ssl::SslMethod::tls()).unwrap();
    builder.set_certificate(&cert).unwrap();
    builder.set_private_key(&key).unwrap();
    builder.build()
}

async fn read_request<S: AsyncRead + Unpin>(reader: &mut BufReader<S>) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut length = 0;
    loop {
        let mut line = Vec::new();
        if reader.read_until(b'\n', &mut line).await.unwrap_or(0) == 0 {
            return raw;
        }
        raw.extend_from_slice(&line);
        if let Some(v) = String::from_utf8_lossy(&line)
            .to_ascii_lowercase()
            .strip_prefix("content-length:")
        {
            length = v.trim().parse().unwrap_or(0);
        }
        if line == b"\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    raw.extend_from_slice(&body);
    raw
}

async fn answer<S: AsyncRead + AsyncWrite + Unpin>(stream: S, reply: &Value, sink: &Mutex<Vec<String>>) {
    let mut reader = BufReader::new(stream);
    let raw = read_request(&mut reader).await;
    sink.lock().unwrap().push(String::from_utf8(raw).unwrap());
    let status = reply["status"].as_u64().unwrap() as u16;
    let body = reply["body"].as_str().unwrap();
    let mut out = format!("HTTP/1.1 {status} X\r\n");
    for h in reply["headers"].as_array().into_iter().flatten() {
        out.push_str(&format!("{}: {}\r\n", h[0].as_str().unwrap(), h[1].as_str().unwrap()));
    }
    out.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    let _ = reader.get_mut().write_all(out.as_bytes()).await;
    let _ = reader.get_mut().shutdown().await;
}

/// A CONNECT proxy that terminates the TLS of its first tunnel and answers the request in it
/// with `reply`: its address and the requests it read.
async fn token_endpoint(reply: Value) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let requests: Arc<Mutex<Vec<String>>> = Arc::default();
    let sink = requests.clone();
    tokio::spawn(async move {
        let Ok((mut socket, _)) = listener.accept().await else {
            return;
        };
        let mut head = BufReader::new(&mut socket);
        read_request(&mut head).await;
        socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
        let ssl = btls::ssl::Ssl::new(acceptor().context()).unwrap();
        let mut stream = tokio_btls::SslStream::new(ssl, socket).unwrap();
        std::pin::Pin::new(&mut stream).accept().await.unwrap();
        answer(stream, &reply, &sink).await;
    });
    (addr, requests)
}

/// The recorded service-account credential of `s`, whose proxy is `proxy`.
fn credential(s: &Value, proxy: &str) -> Credential {
    let text = serde_json::to_string(&s["metadata"]).unwrap().replace("PROXY", proxy);
    let mut metadata: serde_json::Map<String, Value> = serde_json::from_str(&text).unwrap();
    if let (Some(Value::Object(sa)), Some(key)) = (metadata.get_mut("service_account"), s["key"].as_str()) {
        sa.insert("private_key".into(), fixture()["keys"][key].clone());
    }
    crate::credentials::from_document(
        std::path::Path::new("/fixture"),
        std::path::Path::new("/fixture/vertex-test.json"),
        metadata,
    )
    .unwrap()
    .unwrap()
}

/// Go's `iat` from the recorded token exchange `request`.
fn recorded_iat(request: &str) -> i64 {
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let assertion = body.strip_prefix("assertion=").unwrap().split('&').next().unwrap();
    let claims = assertion.split('.').nth(1).unwrap();
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(claims).unwrap();
    serde_json::from_slice::<Value>(&claims).unwrap()["iat"]
        .as_i64()
        .unwrap()
}

/// A differently cased key is an unrelated field. With no exact type, the key
/// has no type. With only unused fields changed, the signed request is identical.
fn expected_exchange(s: &Value) -> &Value {
    let name = match s["name"].as_str().unwrap() {
        "keyfile_type_folded" => "keyfile_type_missing",
        "keyfile_client_id_number"
        | "keyfile_project_id_number"
        | "keyfile_universe_domain_bool"
        | "keyfile_delegates_string"
        | "keyfile_credential_source_string"
        | "keyfile_token_uri_folded"
        | "keyfile_audience_folded" => "sa_generate_default_location",
        _ => return s,
    };
    fixture()["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap()
}

/// The token exchange of every recorded service-account request: the bytes the token endpoint
/// reads, the token the model request then carries, and the errors.
#[tokio::test]
async fn token_exchanges_match_the_recordings() {
    let ca = fixture()["tls"]["ca_pem"].as_str().unwrap().as_bytes();
    let trust = wreq::tls::trust::CertStore::from_pem_certs([ca]).unwrap();
    let hooks = Hooks {
        trust: Some(trust),
        resolve: vec![],
    };
    let executor = VertexExecutor::with_hooks(hooks, now);
    let cfg = Config::default();
    let capture = crate::kimi_fixture::LogCapture::default();
    let _guard = capture.install();
    let mut ran = 0;
    for s in fixture()["scenarios"].as_array().unwrap() {
        let name = s["name"].as_str().unwrap();
        // A model request that was refused before its token was exchanged.
        let refused = matches!(name, "sa_compact_alt_rejected" | "sa_imagen_no_prompt") || name.ends_with("_bad_host");
        if s["config_auth"] != -1 || refused || name == "file_access_token_as_api_key" {
            continue;
        }
        let expected = expected_exchange(s);
        let recorded = expected["requests"].as_array().cloned().unwrap_or_default();
        let exchange = recorded.first().and_then(Value::as_str);
        if let Some(exchange) = exchange {
            NOW.store(recorded_iat(exchange) + 10, Ordering::SeqCst);
        }
        let (proxy, requests) = token_endpoint(s["replies"][0].clone()).await;
        let cred = credential(s, &proxy);
        capture.0.lock().unwrap().clear();
        let token = match auth_for(&cred) {
            Ok(Auth::ServiceAccount { account, .. }) => executor.mint(&executor.client(&cred, &cfg), &account).await,
            Ok(Auth::ApiKey { .. }) => panic!("{name}: no service account"),
            Err(error) => Err(error),
        };
        let sent = requests.lock().unwrap().clone();
        assert_eq!(sent.first().map(String::as_str), exchange, "{name}: exchange");
        // Only the exact access_token field supplies the bearer. Neither expiry
        // nor id_token is used to authorize the model request.
        let bearer = match name {
            "token_fold_later_wins" => Some("ya29.a"),
            _ if name.starts_with("token_id_") => Some("ya29.id"),
            _ if name.starts_with("token_expiry_") => Some("ya29.x"),
            _ => None,
        };
        match token {
            result if bearer.is_some() => assert_eq!(result.ok().as_deref(), bearer, "{name}"),
            Ok(token) => {
                assert_ne!(
                    expected["error"]["message"], "internal server error",
                    "{name}: accepted"
                );
                if let Some(model_request) = recorded.get(1).and_then(Value::as_str) {
                    let bearer = model_request
                        .lines()
                        .find_map(|line| line.strip_prefix("Authorization: Bearer "));
                    assert_eq!(token, bearer.unwrap_or_default(), "{name}: token");
                }
            }
            Err(error) if expected["error"]["status"] == 500 => {
                let cause = match expected["name"].as_str().unwrap() {
                    "sa_token_rejected" => "HTTP 400",
                    "sa_wrong_credential_type" | "keyfile_type_missing" => "invalid service account",
                    _ => "invalid token response",
                };
                assert_eq!(error.status, 500, "{name}");
                assert_eq!(error.body, format!("token exchange failed: {cause}"), "{name}");
                let logs = capture.0.lock().unwrap().concat();
                assert!(logs.contains(cause), "{name}");
                assert!(!logs.contains("invalid_grant") && !logs.contains("Invalid JWT Signature"));
            }
            Err(error) => assert_eq!(
                String::from_utf8_lossy(&error.body),
                expected["error"]["message"].as_str().unwrap_or_default(),
                "{name}: error"
            ),
        }
        ran += 1;
    }
    assert!(ran >= 20, "fixture lost service accounts: {ran}");
}

/// Google hosts follow the location; an API key's base gets `/v1` unless it names a version
/// or the whole model collection.
#[test]
fn model_addresses_follow_the_location_or_the_base() {
    let key = |base: &str| {
        models_url(&Auth::ApiKey {
            key: "k".into(),
            base: base.into(),
        })
    };
    let models = "publishers/google/models";
    assert_eq!(key(""), format!("https://aiplatform.googleapis.com/v1/{models}"));
    assert_eq!(key("http://relay/api//"), format!("http://relay/api/v1/{models}"));
    assert_eq!(key("http://relay/v1beta1/"), format!("http://relay/v1beta1/{models}"));
    assert_eq!(
        key("http://relay/v1/custom"),
        format!("http://relay/v1/custom/v1/{models}")
    );
    let collection = format!("http://relay/v1/projects/p-1/locations/us-central1/{models}");
    assert_eq!(key(&format!("{collection}/")), collection);
    for (location, host) in [
        ("us-central1", "us-central1-aiplatform.googleapis.com"),
        ("global", "aiplatform.googleapis.com"),
        ("Global", "aiplatform.googleapis.com"),
        ("eu", "aiplatform.eu.rep.googleapis.com"),
    ] {
        let auth = Auth::ServiceAccount {
            project: "p-1".into(),
            location: location.into(),
            account: Map::new(),
        };
        assert_eq!(
            models_url(&auth),
            format!(
                "https://{host}/v1/projects/p-1/locations/{}/{models}",
                location.to_ascii_lowercase()
            )
        );
    }
}

/// A proxy that refuses every request and counts the connections it saw.
async fn refusing_proxy() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let _ = socket
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        }
    });
    (addr, hits)
}

/// TestVertexAccessTokenUsesCredentialProxyNotRequestProxy: the service-account token
/// exchange goes through the credential's proxy, not the global `proxy-url`. (Rust has
/// no request-scoped proxy override, the third proxy of Go's case.)
#[tokio::test]
async fn token_exchange_uses_the_credential_proxy() {
    let (credential_proxy, credential_hits) = refusing_proxy().await;
    let (global_proxy, global_hits) = refusing_proxy().await;
    let cfg = Config::parse(&format!("requests:\n  proxy-url: http://{global_proxy}\n")).unwrap();
    let s = fixture()["scenarios"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "sa_generate_default_location")
        .unwrap();
    let cred = credential(s, &credential_proxy);
    let executor = VertexExecutor::default();
    let sa = cred.metadata["service_account"].as_object().unwrap().clone();
    let result = vertex_auth::access_token(&executor.client(&cred, &cfg), &sa, now()).await;
    assert_eq!(result.unwrap_err(), "token request failed");
    assert!(
        credential_hits.load(Ordering::SeqCst) > 0,
        "the credential proxy was not used"
    );
    assert_eq!(global_hits.load(Ordering::SeqCst), 0, "the global proxy was used");
}

/// Call IDs leave function calls and responses, nested `id` fields and large integers stay
/// exact, and a payload without IDs is unchanged.
#[test]
fn tool_call_ids_are_stripped() {
    let without = br#"{"contents":[{"role":"model","parts":[{"functionCall":{"name":"lookup","args":{"id":9007199254740993}}}]}]}"#;
    assert_eq!(strip_call_ids(without.to_vec()), without.to_vec());
    let with = br#"{"contents":[{"role":"model","parts":[{"functionCall":{"id":"call_1","name":"lookup","args":{"id":9007199254740993}}}]},{"role":"user","parts":[{"functionResponse":{"id":"call_1","name":"lookup","response":{"id":"keep"}}}]}]}"#;
    let out = strip_call_ids(with.to_vec());
    let get = |path: &str| crate::json::get(&out, path);
    assert!(!get("contents.0.parts.0.functionCall.id").exists());
    assert!(!get("contents.1.parts.0.functionResponse.id").exists());
    assert_eq!(get("contents.1.parts.0.functionResponse.response.id").str(), "keep");
    assert_eq!(
        get("contents.0.parts.0.functionCall.args.id").raw(),
        b"9007199254740993"
    );
}
