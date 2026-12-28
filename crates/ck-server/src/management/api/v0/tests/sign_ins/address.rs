//! The provider's address that a sign-in answers.

use super::*;

pub(super) async fn listen(server: &Served) -> (SocketAddr, impl Future<Output = std::io::Result<()>> + use<>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let local = listener.local_addr().unwrap();
    // The tests call the router directly, so the listener need not accept connections.
    let mut serving = Box::pin(crate::net::listener::serve(
        listener,
        server.app.clone(),
        None,
        server.state.clone(),
        std::future::pending(),
    ));
    assert!(futures_util::poll!(&mut serving).is_pending());
    (local, serving)
}

#[tokio::test]
async fn listed_served_devin_uses_the_running_port() {
    let server = offline();
    let (local, serving) = listen(&server).await;
    let started = server.start("devin").await;
    let redirect = started.address.query_pairs().find(|(name, _)| name == "redirect_uri");
    assert_eq!(redirect.unwrap().1, format!("http://{local}/callback"));
    drop(serving);
    let (status, refusal) = server.keyed(Method::POST, START, r#"{"provider":"devin"}"#).await;
    assert_eq!(status, 500, "{refusal}");
    assert_eq!(refusal["errors"][0]["detail"], "callback server unavailable");
}

/// The addresses of the Go recording, with each parameter but the random ones.
#[tokio::test]
async fn a_sign_in_opens_the_recorded_address() {
    let recorded: Value = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/manage_go.json"
    )))
    .unwrap();
    let scenarios = recorded["credentials"].as_array().unwrap();
    let scenario = scenarios.iter().find(|one| one["name"] == "oauth_sessions").unwrap();
    // Random values are compared by their length.
    let known = |address: &url::Url| -> (String, Vec<(String, String)>) {
        let query = address.query_pairs().into_owned().map(|(name, value)| {
            let random = matches!(name.as_str(), "state" | "code_challenge");
            let value = if random { value.len().to_string() } else { value };
            (name, value)
        });
        (address[..url::Position::AfterPath].to_owned(), query.collect())
    };
    let server = offline();
    let mut compared = 0;
    for step in scenario["steps"].as_array().unwrap() {
        let Some(address) = step["response"]["url"].as_str() else {
            continue;
        };
        let (_, provider) = step["path"].as_str().unwrap().split_once("provider=").unwrap();
        let started = server.start(provider).await;
        assert_eq!(
            known(&started.address),
            known(&url::Url::parse(address).unwrap()),
            "{provider}"
        );
        compared += 1;
    }
    assert_eq!(compared, 2);
}

#[tokio::test]
async fn a_claude_sign_in_is_answered_on_its_registered_address_and_by_its_name() {
    let server = offline();
    for way in ["registered", "api"] {
        let started = server.start("claude").await;
        let status = if way == "registered" {
            let answer = format!("/anthropic/callback?state={}&error=access_denied", started.state);
            server.open(Method::GET, &answer, "").await.0
        } else {
            let body = json!({"state": started.state, "provider": "claude", "error": "access_denied"});
            server.open(Method::POST, CALLBACK, &body.to_string()).await.0
        };
        assert_eq!(status, 200, "{way}");
        assert_eq!(server.ended(&started.path).await["error"], "Bad request", "{way}");
    }
}

#[tokio::test(start_paused = true)]
async fn claude_token_failures_distinguish_transport_timeout_and_invalid_responses() {
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use std::sync::Arc;
    use tokio::sync::Notify;

    for (mode, cause) in [
        (0, "transport failure"),
        (1, "transport failure"),
        (2, "invalid response"),
        (3, "timed out"),
        (4, "HTTP 503"),
        (5, "HTTP 503"),
    ] {
        let asked = Arc::new(Notify::new());
        let app = Router::new().fallback({
            let asked = asked.clone();
            move || {
                let asked = asked.clone();
                async move {
                    match mode {
                        0 | 1 => interrupted_response(mode == 1),
                        2 => ([("content-encoding", "gzip")], "not a gzip stream").into_response(),
                        4 => {
                            let mut response = interrupted_response(false);
                            *response.status_mut() = StatusCode::SERVICE_UNAVAILABLE;
                            response
                        }
                        5 => (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [("content-encoding", "gzip")],
                            "not a gzip stream",
                        )
                            .into_response(),
                        _ => {
                            asked.notify_one();
                            std::future::pending().await
                        }
                    }
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = with_provider(&base);
        let started = server.start("claude").await;
        let callback = format!("{CALLBACK}?state={}&code=c", started.state);
        assert_eq!(server.open(Method::GET, &callback, "").await.0, 200);
        if mode == 3 {
            asked.notified().await;
            tokio::time::advance(Duration::from_secs(31)).await;
        }
        let ended = server.ended(&started.path).await;
        assert_eq!(
            ended["error"],
            format!("Failed to exchange authorization code for tokens: {cause}")
        );
        assert!(server.stored().is_empty());
    }
}
