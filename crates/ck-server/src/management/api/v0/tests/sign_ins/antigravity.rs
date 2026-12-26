//! An Antigravity sign-in needs the account's project.

use super::*;

/// A provider that answers the sign-in up to the project lookup, which fails.
async fn without_project() -> String {
    let app = Router::new().fallback(|uri: axum::http::Uri| async move {
        let (status, body) = match uri.path() {
            "/token" => (
                200,
                json!({"access_token": "fake-access-token", "refresh_token": "fake-refresh-token",
                    "expires_in": 3600}),
            ),
            "/oauth2/v2/userinfo" => (200, json!({"email": "sign-in@example.invalid"})),
            _ => (500, json!({"error": "fake-upstream-detail"})),
        };
        (axum::http::StatusCode::from_u16(status).unwrap(), axum::Json(body))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn a_sign_in_without_a_project_fails_and_saves_nothing() {
    let server = with_provider(&without_project().await);
    let started = server.start("antigravity").await;
    let address = format!("http://localhost:51121/oauth-callback?state={}&code=c", started.state);
    let paste = format!("{}/callback", started.path);
    let body = json!({"redirect_url": address}).to_string();
    let answer = server.keyed(Method::POST, &paste, &body).await;
    assert_eq!(answer, (200, json!({"status": "ok"})));
    let ended = server.ended(&started.path).await;
    assert_eq!(ended["status"], "failed", "{ended}");
    assert_eq!(ended["error"], "Failed to fetch project ID", "{ended}");
    assert!(server.stored().is_empty());
}
