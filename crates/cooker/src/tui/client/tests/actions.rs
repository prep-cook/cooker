use super::*;

#[tokio::test]
async fn a_refused_credential_action_says_why() {
    let app = axum::Router::new().fallback(|| async {
        let body = serde_json::json!({"errors": [{"detail": "no grant"}]});
        (axum::http::StatusCode::BAD_REQUEST, axum::Json(body))
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = Client::new(&format!("http://{}", listener.local_addr().unwrap()), "key");
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let file = AuthFile {
        id: "a.json".into(),
        hash: "0a".into(),
    };
    let refused = Err("HTTP 400: no grant".to_owned());
    assert_eq!(client.refresh_auth_file(&file).await, refused);
    let address = "http://localhost/?code=fake";
    assert_eq!(client.submit_sign_in_callback("id", address).await, refused);
    assert_eq!(client.cancel_sign_in("id").await, refused);
    assert_eq!(client.delete_auth_file("a.json", "0a").await, refused);
    // The command line's write errors reach logs, so they keep the owner's text out.
    let documents = [("a.json".to_owned(), Vec::new())];
    let saved = client.save_credentials(&documents, &BTreeMap::new()).await;
    assert_eq!(saved, Err("HTTP 400".to_owned()));
    server.abort();
}

#[tokio::test]
async fn logs_resume_from_the_marker_of_the_next_link() {
    let body = r#"{"lines":["a"],"links":[{"rel":"next","href":"//elsewhere.invalid/x?limit=9&marker=abc"}]}"#;
    let (port, seen) = record(format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
    .await;
    let client = Client::new(&format!("http://127.0.0.1:{port}"), "key");
    let page = client.get_logs(None, 200).await.unwrap();
    assert_eq!((page.lines.as_slice(), page.reset), (&["a".to_owned()][..], false));
    client.get_logs(page.marker.as_deref(), 200).await.unwrap();
    let seen = seen.lock().unwrap();
    assert!(seen[0].starts_with("GET /admin/v0/logs?limit=200 "), "{}", seen[0]);
    assert!(
        seen[1].starts_with("GET /admin/v0/logs?limit=200&marker=abc "),
        "{}",
        seen[1]
    );
}
