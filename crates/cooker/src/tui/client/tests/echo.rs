use super::*;

const KEY: &str = "fake-echoed-\"key";

/// A server that echoes the management key in every error it answers, in the shape `shape`
/// makes of it.
async fn echoing(shape: fn(&str) -> String) -> (Client, tokio::task::JoinHandle<()>) {
    let app = axum::Router::new().fallback(move |headers: axum::http::HeaderMap| async move {
        let sent = headers["authorization"].to_str().unwrap();
        let key = sent.strip_prefix("Bearer ").unwrap();
        (axum::http::StatusCode::UNAUTHORIZED, shape(key))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new(&base, KEY);
    (client, server)
}

#[tokio::test]
async fn an_echoed_management_key_is_never_printed() {
    let detail = |key: &str| serde_json::json!({"errors": [{"detail": format!("unknown key {key}.")}]}).to_string();
    let plain = |key: &str| format!("unknown key {key}.");
    // A body without a detail is printed as sent, where the quote of the key is escaped.
    let escaped = |key: &str| serde_json::json!({"error": key}).to_string();
    // Cutting the key out of a text that is redacted anyway could bring text back.
    let with_url = |key: &str| format!("key {key} at https://user:fake-url-password@example.invalid");
    for (shape, shown) in [
        (detail as fn(&str) -> String, "unknown key ***."),
        (plain, "unknown key ***."),
        (escaped, "***"),
        (with_url, "***"),
    ] {
        let (client, server) = echoing(shape).await;
        let expected = format!("HTTP 401: {shown}");
        assert_eq!(client.get_config().await.unwrap_err(), expected);
        assert_eq!(client.config_for_edit().await.unwrap_err(), expected);
        // The online login reads the revision first.
        assert_eq!(client.credential_admission().await.unwrap_err(), expected);
        assert_eq!(client.put_field("debug", true.into(), 1).await.unwrap_err(), expected);
        server.abort();
    }
}

#[tokio::test]
async fn an_echoed_management_key_is_cut_from_a_sign_in_error() {
    let app = axum::Router::new().fallback(move || async move {
        axum::Json(serde_json::json!({"status": "failed", "error": format!("refused {KEY}")}))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), KEY);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (status, message) = client.sign_in_status("state").await.unwrap();
    assert_eq!((status.as_str(), message.as_str()), ("failed", "refused ***"));
    server.abort();
}

#[tokio::test]
async fn a_sign_in_error_shows_no_password_of_an_address() {
    let app = axum::Router::new().fallback(move || async move {
        axum::Json(
            serde_json::json!({"status": "failed", "error": "failed at https://user:fake-password@example.invalid"}),
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), KEY);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let (_, message) = client.sign_in_status("state").await.unwrap();
    assert_eq!(message, "failed at <redacted url>");
    server.abort();
}

#[test]
fn a_key_spelled_in_two_ways_is_withheld() {
    let client = Client::new("http://127.0.0.1:1", "fake-key");
    let text = r#"{"error":"fake-key","echo":"fake\u002dkey"}"#;
    assert_eq!(client.without_key(text, text), "***");
    let text = r#"{"error":"fake-key"}"#;
    assert_eq!(client.without_key(text, text), r#"{"error":"***"}"#);
}

/// An online login starts with this check, and its error goes to the terminal.
#[tokio::test]
async fn an_online_login_prints_no_control_characters_of_the_server() {
    let app = axum::Router::new().fallback(|| async {
        let body = serde_json::json!({"errors": [{"detail": "bad\u{1b}]52;c;x\u{7}\r\u{9b}2J"}]});
        (axum::http::StatusCode::UNAUTHORIZED, axum::Json(body))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), KEY);
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let error = client.credential_admission().await.unwrap_err();
    assert_eq!(error, "HTTP 401: bad ]52;c;x   2J");
    server.abort();
}
