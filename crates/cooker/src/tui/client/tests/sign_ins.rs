use super::*;

/// The status of a sign-in as the server tells it, and of one it no longer has.
#[tokio::test]
async fn a_forgotten_sign_in_is_a_failed_one() {
    let app = axum::Router::new().route(
        "/admin/v0/sign-ins/{id}",
        axum::routing::get(|axum::extract::Path(id): axum::extract::Path<String>| async move {
            match id.as_str() {
                "known" => Ok(axum::Json(
                    serde_json::json!({"id": id, "status": "failed", "error": "why"}),
                )),
                "broken" => Err(axum::http::StatusCode::INTERNAL_SERVER_ERROR),
                _ => Err(axum::http::StatusCode::NOT_FOUND),
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), "k");
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let failed = |why: &str| Ok(("failed".to_owned(), why.to_owned()));
    assert_eq!(client.sign_in_status("known").await, failed("why"));
    assert_eq!(
        client.sign_in_status("gone").await,
        failed("unknown or expired sign-in")
    );
    assert!(
        client
            .sign_in_status("broken")
            .await
            .unwrap_err()
            .starts_with("HTTP 500")
    );
    server.abort();
}
