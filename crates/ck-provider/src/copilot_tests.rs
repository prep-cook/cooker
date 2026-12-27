use std::path::Path;

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};

use super::*;
use crate::oauth::{SIGN_IN_AGAIN, needs_person};

fn credential(expires_in: TimeDelta) -> Credential {
    let metadata = json!({"type": "copilot", "access_token": "fake-old-token",
        "refresh_token": "fake-github-token", "expired": (Utc::now() + expires_in).to_rfc3339()});
    let dir = Path::new("/nowhere");
    let metadata = metadata.as_object().unwrap().clone();
    crate::credentials::from_document(dir, &dir.join("copilot-7.json"), metadata)
        .unwrap()
        .unwrap()
}

fn cfg() -> Config {
    Config::parse("access:\n  api-keys: [client-key]\n").unwrap()
}

/// An executor whose token exchange answers `status` and `body` to the GitHub token.
async fn executor(status: u16, body: Value) -> CopilotExecutor {
    let answer = move |headers: axum::http::HeaderMap| {
        let body = body.clone();
        async move {
            assert_eq!(headers["authorization"], "Bearer fake-github-token");
            (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
        }
    };
    let app = axum::Router::new().route("/copilot_internal/v2/token", axum::routing::get(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    CopilotExecutor::default().with_oauth_host(&base)
}

#[test]
fn the_token_is_due_five_minutes_before_it_expires() {
    let executor = CopilotExecutor::default();
    let expiry: DateTime<Utc> = "2030-01-01T12:00:00Z".parse().unwrap();
    let mut credential = credential(TimeDelta::zero());
    credential.metadata.insert("expired".into(), json!(expiry.to_rfc3339()));
    let due = |left: TimeDelta| executor.needs_prepare_at(&credential, &cfg(), expiry - left);
    assert!(!due(TimeDelta::minutes(5) + TimeDelta::milliseconds(1)));
    assert!(due(TimeDelta::minutes(5)));
}

#[tokio::test]
async fn a_renewal_writes_the_new_token_and_address() {
    let expires = Utc::now().timestamp() + 1800;
    let body = json!({"token": "fake-new-token", "expires_at": expires,
        "endpoints": {"api": "https://api.business.githubcopilot.com"}});
    let executor = executor(200, body).await;
    let credential = credential(TimeDelta::minutes(1));
    let patch = executor.prepare(&credential, &cfg()).await.unwrap();
    assert_eq!(patch.set["access_token"], "fake-new-token");
    assert_eq!(patch.set["base_url"], "https://api.business.githubcopilot.com");
    assert!(!patch.set.contains_key("refresh_token"));
    let mut renewed = credential.clone();
    patch.apply(&mut renewed.metadata);
    assert!(!executor.needs_prepare_at(&renewed, &cfg(), Utc::now()));
}

#[tokio::test]
async fn only_a_refused_github_token_asks_for_a_new_sign_in() {
    let credential = credential(TimeDelta::minutes(1));
    for (status, person) in [
        (401, Some(SIGN_IN_AGAIN)),
        (403, Some(SIGN_IN_AGAIN)),
        (500, None),
        (503, None),
    ] {
        let executor = executor(status, json!({"message": "planted-secret"})).await;
        let error = executor.prepare(&credential, &cfg()).await.unwrap_err();
        assert_eq!(needs_person(&error), person, "{status}");
        assert!(!String::from_utf8_lossy(&error.body).contains("planted"), "{status}");
    }
    let unreachable = CopilotExecutor::default().with_oauth_host("http://127.0.0.1:1");
    let error = unreachable.prepare(&credential, &cfg()).await.unwrap_err();
    assert_eq!(needs_person(&error), None);
}

#[tokio::test]
async fn a_refusal_whose_body_never_arrives_still_asks_for_a_new_sign_in() {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    for status in [401, 403] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
            }
            // The head promises a body, and the connection closes without one.
            let head = format!("HTTP/1.1 {status} Refused\r\ncontent-length: 64\r\n\r\n");
            stream.write_all(head.as_bytes()).await.unwrap();
        });
        let executor = CopilotExecutor::default().with_oauth_host(&base);
        let credential = credential(TimeDelta::minutes(1));
        let error = executor.prepare(&credential, &cfg()).await.unwrap_err();
        assert_eq!(needs_person(&error), Some(SIGN_IN_AGAIN), "{status}");
    }
}

#[test]
fn a_token_goes_only_to_a_copilot_host() {
    let executor = CopilotExecutor::default();
    let with = |base: &str, token: &str| {
        let mut credential = credential(TimeDelta::hours(1));
        credential.metadata.insert("base_url".into(), json!(base));
        credential.metadata.insert("access_token".into(), json!(token));
        executor.target(&credential, "/chat/completions")
    };
    for host in ["api", "api.individual", "api.business", "api.enterprise"] {
        let base = format!("https://{host}.githubcopilot.com");
        let (url, token) = with(&base, "fake-token").unwrap();
        assert_eq!(url, format!("{base}/chat/completions"));
        assert_eq!(token, "fake-token");
    }
    for (base, token) in [
        ("", "fake-token"),
        ("http://api.githubcopilot.com", "fake-token"),
        ("https://api.githubcopilot.com.evil.example", "fake-token"),
        ("https://api.githubcopilot.com", ""),
    ] {
        assert_eq!(with(base, token).unwrap_err().status, 401, "{base}");
    }
}
