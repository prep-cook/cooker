mod echo;
mod receipts;
mod sign_ins;

use super::*;
use receipts::{credential_batch_responses, reject_uncommitted_settings};

// Expected values: Go 1.26 json.Unmarshal into map[string]any.
#[test]
fn json_errors_read_like_go() {
    let err = |b: &[u8]| {
        let e = serde_json::from_slice::<Value>(b).unwrap_err();
        json_error(b, &e)
    };
    assert_eq!(err(b""), "unexpected end of JSON input");
    assert_eq!(err(b" {\"a\":"), "unexpected end of JSON input");
    assert_eq!(err(b"<html>"), "invalid character '<' looking for beginning of value");
    assert_eq!(err(b"{} x"), "invalid character 'x' after top-level value");
    assert_eq!(err(b"'a'"), "invalid character '\\'' looking for beginning of value");
    assert_eq!(err(b"tru"), "invalid character ' ' in literal true (expecting 'e')");
    assert_eq!(err(b"n"), "invalid character ' ' in literal null (expecting 'u')");
    assert_eq!(err(b"-"), "invalid character ' ' in numeric literal");
    assert_eq!(
        err(b"1."),
        "invalid character ' ' after decimal point in numeric literal"
    );
    assert_eq!(err(b"1e+"), "invalid character ' ' in exponent of numeric literal");
    assert_eq!(err(b"[1,"), "unexpected end of JSON input");
    assert_eq!(
        err("é".as_bytes()),
        "invalid character 'Ã' looking for beginning of value"
    );
    assert_eq!(err("{} é".as_bytes()), "invalid character 'Ã' after top-level value");
    assert_eq!(
        type_error(&serde_json::json!([1]), "map[string]interface {}"),
        "json: cannot unmarshal array into Go value of type map[string]interface {}"
    );
}

/// A refused connection reads like Go's url.Error, with the URL redacted: neither a
/// password nor a query value shows.
#[tokio::test]
async fn request_errors_hide_url_credentials() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let client = Client::new(&format!("http://user:fake-url-password@127.0.0.1:{port}"), "k");
    let err = client.get_config().await.unwrap_err();
    assert!(
        err.starts_with(&format!("Get \"http://127.0.0.1:{port}/admin/v0/config/effective\": ")),
        "{err}"
    );
    assert!(!err.contains("fake-url-password") && !err.contains("user"), "{err}");
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "");
    let err = client.get_json("/healthz?key=sk-review-secret").await.unwrap_err();
    assert!(
        err.starts_with(&format!("Get \"http://127.0.0.1:{port}/healthz?key=***\": ")),
        "{err}"
    );
    assert!(!err.contains("sk-review-secret"), "{err}");
}

#[tokio::test]
async fn config_import_preserves_its_condition_and_never_turns_a_redirect_into_success() {
    let followed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = followed.clone();
    let app = axum::Router::new()
        .route(
            "/admin/v0/config/revisions",
            axum::routing::get(|| async { axum::Json(serde_json::json!({"revisions": [{"rev": 7}]})) }),
        )
        .route(
            "/admin/v0/config/import",
            axum::routing::post(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers.get("if-match").unwrap(), "\"7\"");
                axum::response::Redirect::to("/not-an-import")
            }),
        )
        .route(
            "/not-an-import",
            axum::routing::get(move || {
                let observed = observed.clone();
                async move {
                    observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(serde_json::json!({"revision": 7}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let error = crate::management_client::Client::new(&base, "fake-management-key")
        .import_config("{}".into(), true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("without redirects"), "{error}");
    assert_eq!(followed.load(std::sync::atomic::Ordering::SeqCst), 0);
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn login_snapshot_failures_do_not_echo_the_owner_body() {
    let app =
        axum::Router::new().fallback(|| async { (axum::http::StatusCode::UNAUTHORIZED, "fake-echoed-management-key") });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new(&base, "fake-echoed-management-key");
    assert_eq!(client.credential_sources().await.err().as_deref(), Some("HTTP 401"));
    assert_eq!(client.login_config().await.err().as_deref(), Some("HTTP 401"));
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn login_config_reads_only_two_settings_and_tolerates_only_structured_absence() {
    let seen = std::sync::Arc::new(Mutex::new(Vec::<String>::new()));
    let record = seen.clone();
    let app = axum::Router::new()
        .route(
            "/admin/v0/config/resources/setting/requests",
            axum::routing::get(|| async {
                (
                    axum::http::StatusCode::NOT_FOUND,
                    axum::Json(serde_json::json!({"errors": [{"code": "not_found", "detail": "no such resource"}]})),
                )
            }),
        )
        .route(
            "/admin/v0/config/resources/setting/oauth",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({"kind": "setting", "id": "oauth", "spec": {"providers": {"codex": {"signin-with-chatgpt-identifier": "fixture-id"}}}}))
            }),
        )
        .layer(axum::middleware::from_fn(
            move |request: axum::extract::Request, next: axum::middleware::Next| {
                let record = record.clone();
                async move {
                    record.lock().unwrap().push(request.uri().to_string());
                    next.run(request).await
                }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let config = Client::new(&base, "fake-management-key").login_config().await.unwrap();
    assert_eq!(ck_provider::codex_siwc::identifier(&config), "fixture-id");
    assert!(config.document.get("requests").is_none());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "/admin/v0/config/resources/setting/requests?include_secrets=true",
            "/admin/v0/config/resources/setting/oauth"
        ]
    );
    // A plain 404 (a wrong base URL) is an error, not an absent proxy.
    let error = Client::new(&format!("{base}/wrong"), "fake-management-key")
        .login_config()
        .await
        .unwrap_err();
    assert!(error.contains("HTTP 404"), "{error}");
    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn credential_batches_reject_redirects_and_incomplete_acknowledgements() {
    let followed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let app = credential_batch_responses(&followed);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let documents = vec![("test.json".into(), b"{}".to_vec())];
    let error = Client::new(&base, "fake-management-key")
        .save_credentials(&documents, &BTreeMap::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("without redirects"), "{error}");
    assert_eq!(followed.load(std::sync::atomic::Ordering::SeqCst), 0);
    let error = Client::new(&base, "fake-management-key")
        .credential_admission()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("without redirects"), "{error}");
    assert_eq!(followed.load(std::sync::atomic::Ordering::SeqCst), 0);
    let client = Client::new(&base, "fake-management-key");
    assert!(
        client
            .credential_sources()
            .await
            .err()
            .unwrap()
            .contains("without redirects")
    );
    assert!(client.login_config().await.err().unwrap().contains("without redirects"));
    assert_eq!(followed.load(std::sync::atomic::Ordering::SeqCst), 0);
    let error = Client::new(&format!("{base}/wrong"), "fake-management-key")
        .save_credentials(&documents, &BTreeMap::new())
        .await
        .unwrap_err();
    assert!(error.contains("not acknowledged"), "{error}");
    let sources = BTreeMap::from([(
        "test.json".into(),
        CredentialSource {
            bytes: b"{}".to_vec(),
            sha256: "00".repeat(32),
        },
    )]);
    let error = Client::new(&format!("{base}/wrong"), "fake-management-key")
        .apply_credential_changes(&[], &["test.json".into()], &sources)
        .await
        .unwrap_err();
    assert!(
        error.contains("not acknowledged"),
        "a save receipt cannot acknowledge a deletion: {error}"
    );
    server.abort();
    let _ = server.await;
}

/// A one-shot HTTP server answering every request with `reply`; returns its port
/// and the requests it saw.
async fn record(reply: String) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = seen.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = vec![0; 4096];
            let n = sock.read(&mut buf).await.unwrap_or(0);
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = sock.write_all(reply.as_bytes()).await;
        }
    });
    (port, seen)
}

#[tokio::test]
async fn client_key_reads_keep_identity_not_secret_material() {
    let body =
        serde_json::json!({"resources": [{"id": "client-one", "rev": 7, "spec": {"key": "$secret"}}]}).to_string();
    let (port, seen) = record(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "key");
    assert_eq!(
        client.get_client_keys().await.unwrap(),
        [ClientKey {
            id: "client-one".into(),
            rev: 7
        }]
    );
    assert!(seen.lock().unwrap()[0].starts_with("GET /admin/v0/config/resources/client-key "));
}

#[tokio::test]
async fn redaction_markers_cannot_be_written_or_copied_as_keys() {
    let client = Client::new("http://127.0.0.1:1", "key");
    assert!(client.add_client_key("$secret").await.is_err());
    assert!(
        client
            .edit_client_key(
                &ClientKey {
                    id: "client-one".into(),
                    rev: 7
                },
                "$secret"
            )
            .await
            .is_err()
    );
    let body = serde_json::json!({"resources": [{"kind":"client-key", "id":"client-one", "spec":{"key":"$secret"}}]})
        .to_string();
    let (port, seen) = record(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "key");
    assert!(
        client
            .reveal_client_key(&ClientKey {
                id: "client-one".into(),
                rev: 7
            })
            .await
            .is_err()
    );
    assert!(seen.lock().unwrap()[0].starts_with("GET /admin/v0/config/export?include_secrets=true "));
}

#[tokio::test]
async fn client_keys_patch_by_identity_and_revision() {
    // One reply for the revision read and for the apply it conditions.
    let receipt = serde_json::json!({"revision":8, "revisions": [{"rev": 8}]}).to_string();
    let (port, seen) = record(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{receipt}",
        receipt.len()
    ))
    .await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "key");
    client
        .edit_client_key(
            &ClientKey {
                id: "shown".into(),
                rev: 7,
            },
            "edited",
        )
        .await
        .unwrap();
    assert!(seen.lock().unwrap()[0].starts_with("GET /admin/v0/config/revisions?limit=1 "));
    let request = seen.lock().unwrap()[1].clone();
    assert!(request.starts_with("POST /admin/v0/config/apply "));
    assert!(request.to_ascii_lowercase().contains("if-match: \"8\""));
    let (_, body) = request.split_once("\r\n\r\n").unwrap();
    let body: Value = serde_json::from_str(body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({"ops": [{"op":"patch", "kind":"client-key", "id":"shown", "if_rev":7, "patch":{"key":"edited"}}]})
    );
}

// Go TestClient_RemoteServerInteraction and TestNewAppWithBaseURL.
#[tokio::test]
async fn remote_get_config_sends_path_and_bearer() {
    let (port, seen) =
        record("HTTP/1.1 200 OK\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}".into()).await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "remote-secret-key");
    let cfg = client.get_config().await.unwrap();
    assert_eq!(cfg.get("status"), Some(&Value::from("ok")));
    let request = seen.lock().unwrap()[0].clone();
    assert!(
        request.starts_with("GET /admin/v0/config/effective HTTP/1.1\r\n"),
        "{request}"
    );
    assert!(
        request
            .go_lower()
            .contains("authorization: bearer remote-secret-key\r\n"),
        "{request}"
    );
    let app = super::super::app::App::new("https://proxy.example.com", "secret", None);
    assert_eq!(app.base_url(), "https://proxy.example.com");
    // Go TestNewClient_BackwardsCompatibility: the standalone client's local URL.
    assert_eq!(
        normalize_base_url(&format!("http://127.0.0.1:{}", 8317)),
        "http://127.0.0.1:8317"
    );
}

/// URL userinfo never becomes a second Authorization header next to the Bearer key
/// (Go sets Basic auth only when Authorization is unset).
#[tokio::test]
async fn bearer_replaces_url_basic_auth() {
    let (port, seen) = record("HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into()).await;
    let client = Client::new(&format!("http://u:fake-url-password@127.0.0.1:{port}"), "fake-bearer");
    client.get_config().await.unwrap();
    let request = seen.lock().unwrap()[0].go_lower();
    assert_eq!(request.matches("authorization:").count(), 1, "{request}");
    assert!(request.contains("authorization: bearer fake-bearer"));
}

#[tokio::test]
async fn refusing_same_origin_redirect_does_not_echo_the_location() {
    let (port, seen) = record("HTTP/1.1 302 Found\r\nLocation: /loop?code=fake-redirect-code\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into()).await;
    let err = Client::new(&format!("http://127.0.0.1:{port}"), "fixture-key")
        .get_config()
        .await
        .unwrap_err();
    assert!(err.contains("without redirects"));
    assert!(!err.contains("fake-redirect-code"));
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn http_errors_hide_url_credentials_in_the_body() {
    let body = "request failed for http://user:sk-review-secret@127.0.0.1/?code=sk-review-secret#sk-review-secret";
    let (port, _) = record(format!(
        "HTTP/1.1 502 Bad Gateway\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let err = Client::new(&format!("http://127.0.0.1:{port}"), "fake-bearer")
        .get_config()
        .await
        .unwrap_err();
    assert_eq!(err, "HTTP 502: request failed for <redacted url>");
}

#[tokio::test]
async fn an_admin_error_shows_its_detail() {
    let body = r#"{"errors":[{"request_id":"0190b3c4-0000-7000-8000-000000000000","code":"unauthorized","status":401,"title":"the management key is missing or wrong","detail":"invalid management key","links":[]}]}"#;
    let (port, _) = record(format!(
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let err = Client::new(&format!("http://127.0.0.1:{port}"), "fake-bearer")
        .get_config()
        .await
        .unwrap_err();
    assert_eq!(err, "HTTP 401: invalid management key");
}

#[tokio::test]
async fn owner_setting_writes_require_a_direct_committed_receipt() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let root = tempfile::tempdir().unwrap();
    let store = Arc::new(ck_server::store::config_store::ConfigStore::open(&root.path().join("owner.db")).unwrap());
    store
        .import_yaml(
            "observability: {logs: {debug: false}}\n",
            "test",
            "direct owner receipt",
        )
        .unwrap();
    let db = ck_server::store::credential_store::CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let (rt, assembly, _streams) = crate::operator_test::runtime_with_db(config, Vec::new(), db).await;
    let state = ck_server::management::api::Management::with_options(
        rt.clone(),
        store.clone(),
        ck_server::management::api::Options {
            local_password: "fake-owner-key".into(),
            standalone: true,
            update_check_disabled: Some(true),
            ..Default::default()
        },
    );
    let seen = Arc::new(AtomicUsize::new(0));
    let app = ck_server::management::api::router(state.clone()).layer(axum::middleware::from_fn({
        let seen = seen.clone();
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            seen.fetch_add(1, Ordering::SeqCst);
            async move { next.run(request).await }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let owner = tokio::spawn(ck_server::net::listener::serve(
        listener,
        app,
        None,
        state.clone(),
        std::future::pending(),
    ));
    let revision = store.load().unwrap().rev;
    reject_uncommitted_settings(&base, &store, &seen, revision).await;
    let client = Client::new(&base, "fake-owner-key");
    client
        .put_field("observability/logs/debug", Value::Bool(true), revision)
        .await
        .unwrap();
    assert_eq!(
        store.load().unwrap().config.document["observability"]["logs"]["debug"].as_bool(),
        Some(true)
    );
    assert!(store.load().unwrap().rev > revision);
    drop(client);
    state.shutdown().await;
    owner.await.unwrap().unwrap();
    drop(state);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

#[tokio::test]
async fn password_gate_never_follows_a_redirect() {
    let (base, forwarded, owner, other) = redirect_listeners(axum::http::StatusCode::TEMPORARY_REDIRECT).await;
    let mut app = crate::tui::app::App::new(&base, "", None);
    app.paste("fake-bearer");
    let gate = app.key("enter").cmds.pop().unwrap();
    let msg = gate.await;
    app.message(msg);
    assert_eq!(
        forwarded.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "password gate followed another origin"
    );
    assert!(!app.authenticated);
    assert!(app.auth_error.contains("without redirects"));
    for server in [owner, other] {
        server.abort();
        let _ = server.await;
    }
}

#[tokio::test]
async fn oauth_callback_without_bearer_never_replays_its_body() {
    for status in [
        axum::http::StatusCode::TEMPORARY_REDIRECT,
        axum::http::StatusCode::PERMANENT_REDIRECT,
    ] {
        let (base, forwarded, owner, other) = redirect_listeners(status).await;
        let result = Client::new(&base, "")
            .submit_sign_in_callback("fake-id", "http://localhost/?code=fake-code")
            .await;
        assert_eq!(
            forwarded.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "callback was forwarded"
        );
        assert!(result.unwrap_err().contains("without redirects"));
        for server in [owner, other] {
            server.abort();
            let _ = server.await;
        }
    }
}

async fn redirect_listeners(
    status: axum::http::StatusCode,
) -> (
    String,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
) {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let forwarded = Arc::new(AtomicUsize::new(0));
    let counter = forwarded.clone();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let location = format!("http://{}/unselected", other.local_addr().unwrap());
    let target = axum::Router::new().fallback(move |request: axum::extract::Request| {
        let counter = counter.clone();
        async move {
            if request.headers().contains_key("authorization")
                || !axum::body::to_bytes(request.into_body(), 4096)
                    .await
                    .unwrap()
                    .is_empty()
            {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            axum::Json(serde_json::json!({}))
        }
    });
    let other = tokio::spawn(async move { axum::serve(other, target).await.unwrap() });
    let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", owner.local_addr().unwrap());
    let redirector = axum::Router::new().fallback(move || {
        let location = location.clone();
        async move { (status, [(axum::http::header::LOCATION, location)]) }
    });
    let owner = tokio::spawn(async move { axum::serve(owner, redirector).await.unwrap() });
    (base, forwarded, owner, other)
}

/// A server of another version refuses a request that names this one, before it changes anything.
#[tokio::test]
async fn credential_calls_name_the_api_version() {
    let body = r#"{"credentials":[]}"#;
    let (port, seen) = record(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "key");
    let file = AuthFile {
        id: "a.json".into(),
        hash: "0a".into(),
    };
    client.get_auth_files().await.unwrap();
    client.toggle_auth_file(&file, true).await.unwrap();
    client.refresh_auth_file(&file).await.unwrap();
    client.get_config().await.unwrap();
    let named = format!("{API_VERSION_HEADER}: {API_VERSION}\r\n");
    let seen = seen.lock().unwrap();
    let names = seen.iter().map(|request| request.to_ascii_lowercase().contains(&named));
    assert_eq!(names.collect::<Vec<_>>(), [true, true, true, true]);
}
