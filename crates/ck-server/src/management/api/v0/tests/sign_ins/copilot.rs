//! A Copilot sign-in, from its start to the account in the credential list.

use std::sync::atomic::{AtomicUsize, Ordering};

use super::logs::logged;
use super::*;

/// GitHub approving at once, with new tokens for each sign-in; the Copilot token exchange
/// answers `status`.
async fn github(status: u16) -> String {
    let device = || async {
        axum::Json(json!({"device_code": "planted-device-code", "user_code": "FAKE-CODE",
            "verification_uri": "https://github.com/login/device", "expires_in": 600, "interval": 1}))
    };
    let issued = Arc::new(AtomicUsize::new(0));
    let token = move || {
        let number = issued.fetch_add(1, Ordering::SeqCst) + 1;
        async move { axum::Json(json!({"access_token": format!("planted-github-token-{number}")})) }
    };
    let user = || async { axum::Json(json!({"id": 7, "login": "octo-fake"})) };
    let exchange = move |headers: axum::http::HeaderMap| async move {
        // The Copilot token carries the number of the GitHub token it was asked with.
        let number = headers["authorization"].to_str().unwrap().rsplit('-').next().unwrap();
        let token = format!("planted-copilot-token-{number};proxy-ep=proxy.business.githubcopilot.com");
        let body = json!({"token": token, "expires_at": chrono::Utc::now().timestamp() + 1800});
        (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
    };
    let app = Router::new()
        .route("/login/device/code", axum::routing::post(device))
        .route("/login/oauth/access_token", axum::routing::post(token))
        .route("/user", axum::routing::get(user))
        .route("/copilot_internal/v2/token", axum::routing::get(exchange));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

impl Served {
    /// A Copilot sign-in, run until it has ended.
    async fn copilot_sign_in(&self) -> Value {
        let (status, started) = self.keyed(Method::POST, START, r#"{"provider":"copilot"}"#).await;
        assert_eq!(status, 202, "{started}");
        let id = started["id"].as_str().unwrap();
        assert_eq!(
            started,
            json!({"id": id, "provider": "copilot", "flow": "device", "status": "pending",
                "url": "https://github.com/login/device", "user_code": "FAKE-CODE", "expires_in": 600})
        );
        self.ended(&format!("{START}/{id}")).await
    }
}

#[tokio::test]
async fn a_copilot_sign_in_stores_one_account_that_serves_no_model_yet() {
    let (log, _guard) = logged();
    let server = with_provider(&github(200).await);
    for _ in 0..2 {
        let ended = server.copilot_sign_in().await;
        assert_eq!(ended["status"], "completed", "{ended}");
    }
    let stored = server.stored();
    assert_eq!(stored.len(), 1, "the same account replaces its credential");
    let document: Value = serde_json::from_slice(&stored[0].1).unwrap();
    assert_eq!(document["refresh_token"], "planted-github-token-2");
    let second = "planted-copilot-token-2;proxy-ep=proxy.business.githubcopilot.com";
    assert_eq!(document["access_token"], second);
    assert_eq!(document["base_url"], "https://api.business.githubcopilot.com");

    let (status, list) = server.keyed(Method::GET, "/admin/v0/credentials", "").await;
    assert_eq!(status, 200, "{list}");
    let rows = list["credentials"].as_array().unwrap();
    let row = rows.iter().find(|row| row["type"] == "copilot").unwrap();
    assert_eq!(row["name"], "copilot-7.json");
    assert_eq!(row["label"], "octo-fake");
    assert_eq!(row["status"], "active");
    assert_eq!(
        row["status_message"],
        "signed in; no model is served for this provider yet"
    );
    assert_eq!(row["unavailable"], true);

    let written = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    for secret in [
        "planted-device-code",
        "FAKE-CODE",
        "planted-github-token",
        "planted-copilot-token",
    ] {
        assert!(!written.contains(secret), "{secret}");
        assert!(!list.to_string().contains(secret), "{secret}");
    }
}

#[tokio::test]
async fn a_copilot_account_without_a_subscription_is_refused_and_not_saved() {
    let server = with_provider(&github(403).await);
    let ended = server.copilot_sign_in().await;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert_eq!(
        ended["error"],
        "Authentication failed: copilot: this GitHub account has no Copilot subscription"
    );
    assert!(server.stored().is_empty());
}
