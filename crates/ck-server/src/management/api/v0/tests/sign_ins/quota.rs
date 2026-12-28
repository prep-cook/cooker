//! The quota a sign-in reads is shown with its credential.

use super::*;

/// A `GetUserStatus` answer with 70% of the day and 40% of the week left.
const STATUS: &[u8] = &[0x0a, 0x06, 0x6a, 0x04, 0x70, 70, 0x78, 40];

#[tokio::test]
async fn a_devin_sign_in_shows_the_quota_it_read() {
    let app = Router::new()
        .route(
            "/auth/cli/token",
            axum::routing::post(|| async { axum::Json(json!({"token": "fake-session-token"})) }),
        )
        .route(
            ck_provider::devin_auth::USER_STATUS_PATH,
            axum::routing::post(|| async { STATUS }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let server = with_provider(&base);
    let (_, _listener) = super::address::listen(&server).await;
    let started = server.start("devin").await;
    let callback = format!("{CALLBACK}?state={}&code=c", started.state);
    let (status, body) = server.open(Method::GET, &callback, "").await;
    assert_eq!((status, body), (200, json!({"status": "ok"})));
    let ended = server.ended(&started.path).await;
    assert!(ended.get("error").is_none(), "{ended}");
    let (status, list) = server.keyed(Method::GET, "/admin/v0/credentials", "").await;
    assert_eq!(status, 200, "{list}");
    let devin = list["credentials"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["provider"] == "devin")
        .unwrap_or_else(|| panic!("no devin credential: {list}"));
    assert_eq!(
        devin["quota"]["signals"],
        json!({"daily_quota_remaining_percent": "70%", "weekly_quota_remaining_percent": "40%"})
    );
}
