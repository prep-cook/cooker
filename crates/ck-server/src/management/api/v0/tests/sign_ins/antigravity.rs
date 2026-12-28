//! An Antigravity sign-in needs the account's project.

use super::*;
use axum::response::IntoResponse as _;
use std::sync::Arc;
use tokio::sync::Notify;

/// A provider that answers the sign-in up to onboarding, which fails.
async fn without_project(mode: u8, asked: Arc<Notify>) -> String {
    let app = Router::new().fallback(move |uri: axum::http::Uri| {
        let asked = asked.clone();
        async move {
            let body = match uri.path() {
                "/token" => json!({"access_token": "fake-access-token", "refresh_token": "fake-refresh-token",
                    "expires_in": 3600}),
                "/oauth2/v2/userinfo" => json!({"email": "sign-in@example.invalid"}),
                "/v1internal:loadCodeAssist" => json!({}),
                "/v1internal:onboardUser" => match mode {
                    0 => return (axum::http::StatusCode::BAD_GATEWAY, "fake-upstream-detail").into_response(),
                    1 => return interrupted_response(false),
                    2 => return "not JSON".into_response(),
                    _ => {
                        asked.notify_one();
                        return std::future::pending().await;
                    }
                },
                path => panic!("unexpected provider request: {path}"),
            };
            axum::Json(body).into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test(start_paused = true)]
async fn a_sign_in_without_a_project_fails_and_saves_nothing() {
    for (mode, cause) in [
        (0, "HTTP 502"),
        (1, "transport failure"),
        (2, "invalid response"),
        (3, "timed out"),
    ] {
        let asked = Arc::new(Notify::new());
        let server = with_provider(&without_project(mode, asked.clone()).await);
        let started = server.start("antigravity").await;
        let address = format!("http://localhost:51121/oauth-callback?state={}&code=c", started.state);
        let paste = format!("{}/callback", started.path);
        let body = json!({"redirect_url": address}).to_string();
        let answer = server.keyed(Method::POST, &paste, &body).await;
        assert_eq!(answer, (200, json!({"status": "ok"})));
        if mode == 3 {
            asked.notified().await;
            tokio::time::advance(Duration::from_secs(31)).await;
        }
        let ended = server.ended(&started.path).await;
        assert_eq!(ended["status"], "failed", "{ended}");
        assert_eq!(
            ended["error"],
            format!("Failed to fetch project ID: {cause}"),
            "{ended}"
        );
        assert!(server.stored().is_empty());
    }
}

#[tokio::test]
async fn antigravity_sign_in_reports_http_status_for_unreadable_bodies_and_refused_redirects() {
    use axum::http::StatusCode;

    for (fails_at, cause, step) in [
        ("/token", "HTTP 503", "Failed to exchange token"),
        ("/oauth2/v2/userinfo", "HTTP 503", "Failed to fetch user info"),
        ("/v1internal:loadCodeAssist", "HTTP 503", "Failed to fetch project ID"),
        ("/v1internal:onboardUser", "HTTP 503", "Failed to fetch project ID"),
        ("/token", "HTTP 307", "Failed to exchange token"),
    ] {
        let app = Router::new().fallback(move |uri: axum::http::Uri| async move {
            if uri.path() == fails_at {
                if cause == "HTTP 307" {
                    return (StatusCode::TEMPORARY_REDIRECT, [("location", "http://127.0.0.1:1/")]).into_response();
                }
                let mut response = interrupted_response(false);
                *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                return response;
            }
            axum::Json(match uri.path() {
                "/token" => json!({"access_token":"fake-access", "expires_in":3600}),
                "/oauth2/v2/userinfo" => json!({"email":"sign-in@example.invalid"}),
                "/v1internal:loadCodeAssist" => json!({}),
                path => panic!("unexpected provider request: {path}"),
            })
            .into_response()
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = with_provider(&base);
        let started = server.start("antigravity").await;
        let callback = format!("{CALLBACK}?state={}&code=c", started.state);
        assert_eq!(server.open(Method::GET, &callback, "").await.0, 200);
        let ended = server.ended(&started.path).await;
        assert_eq!(ended["status"], "failed", "{ended}");
        assert_eq!(ended["error"], format!("{step}: {cause}"), "{fails_at}");
        assert!(server.stored().is_empty());
    }
}
