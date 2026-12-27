use super::*;
use std::sync::atomic::AtomicBool;

pub(super) fn codex_fixture() -> (String, serde_json::Value) {
    let go: serde_json::Value =
        serde_json::from_str(include_str!("../../../../ck-provider/tests/fixtures/codex_go.json")).unwrap();
    let name = go["oauth"]["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "device")
        .unwrap()["result"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let token = serde_json::json!({"access_token":"at-FAKE", "refresh_token":"rt-FAKE",
        "id_token":go["oauth"]["id_token"], "token_type":"Bearer", "expires_in":3600,
        "scope":"openid chatgpt.tokens.use.direct"});
    (name, token)
}

pub(super) fn xai_fixture() -> serde_json::Value {
    let xai_fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../ck-provider/tests/fixtures/xai_auth_go.json")).unwrap();
    xai_fixture["login"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "subject_only_merges_existing_file")
        .unwrap()
        .clone()
}

pub(super) fn provider_routes(
    app: axum::Router,
    token: serde_json::Value,
    grants: &Arc<AtomicUsize>,
    kimi_grants: &Arc<AtomicUsize>,
    claude_grants: &Arc<AtomicUsize>,
    reply_ready: &Arc<Notify>,
    reply_release: &Arc<Notify>,
) -> axum::Router {
    use axum::middleware::Next;
    let observed = grants.clone();
    let kimi_observed = kimi_grants.clone();
    let claude_observed = claude_grants.clone();
    let first = Arc::new(AtomicBool::new(true));
    let ready = reply_ready.clone();
    let release = reply_release.clone();
    app
        .route("/mock/usercode", axum::routing::post(|| async { axum::Json(serde_json::json!({
            "device_auth_id":"loopback", "usercode":"FAKE-CODE", "interval":"1"})) }))
        .route("/mock/device", axum::routing::post(|| async { axum::Json(serde_json::json!({
            "authorization_code":"loopback-code", "code_verifier":"loopback-verifier", "code_challenge":"loopback-challenge"})) }))
        .route("/mock/token", axum::routing::post(move || {
            let token = token.clone(); let observed = observed.clone();
            async move { observed.fetch_add(1, Ordering::SeqCst); axum::Json(token) }
        }))
        .route("/mock/claude/token", axum::routing::post(move || {
            let observed = claude_observed.clone();
            async move { observed.fetch_add(1, Ordering::SeqCst); axum::Json(serde_json::json!({
                "access_token":"sk-ant-oat-login-fake", "refresh_token":"fake-r", "expires_in":3600,
                "account":{"uuid":"acct-1","email_address":"a@example.invalid"}, "organization":{"uuid":"org-1","name":"Org"}})) }
        }))
        .route("/mock/claude/profile", axum::routing::get(|| async { axum::Json(serde_json::json!({
            "account":{"uuid":"acct-1","email":"a@example.invalid"}, "organization":{"uuid":"org-1","name":"Org"}})) }))
        .route("/mock/claude/roles", axum::routing::get(|| async { axum::Json(serde_json::json!({})) }))
        .route("/api/oauth/device_authorization", axum::routing::post(|| async { axum::Json(serde_json::json!({
            "device_code":"loopback", "user_code":"FAKE-KIMI", "verification_uri":"https://127.0.0.1:9/never-opened",
            "expires_in":60, "interval":5})) }))
        .route("/api/oauth/token", axum::routing::post(move || {
            let observed = kimi_observed.clone();
            async move { observed.fetch_add(1, Ordering::SeqCst); axum::Json(serde_json::json!({
                "access_token":"kimi-FAKE", "refresh_token":"kimi-FAKE-REFRESH", "token_type":"Bearer", "expires_in":3600})) }
        }))
        .layer(axum::middleware::from_fn(move |request: axum::extract::Request, next: Next| {
            let (ready, release, first) = (ready.clone(), release.clone(), first.clone());
            async move {
                let batch = request.uri().path() == "/admin/v0/credential-sources/batch";
                let response = next.run(request).await;
                if batch && first.swap(false, Ordering::SeqCst) {
                    ready.notify_one(); release.notified().await;
                }
                response
            }
        }))
}

pub(super) fn xai_routes(
    mut app: axum::Router,
    xai_case: &serde_json::Value,
    xai_grants: &Arc<AtomicUsize>,
) -> axum::Router {
    for reply in xai_case["script"].as_array().unwrap() {
        let body = reply["body"].as_str().unwrap().to_owned();
        let token = reply["path"] == "/oauth2/token";
        let observed = xai_grants.clone();
        app = app.route(
            reply["path"].as_str().unwrap(),
            axum::routing::any(move || {
                let (body, observed) = (body.clone(), observed.clone());
                async move {
                    if token {
                        observed.fetch_add(1, Ordering::SeqCst);
                    }
                    ([(axum::http::header::CONTENT_TYPE, "application/json")], body)
                }
            }),
        );
    }
    app
}

pub(super) async fn serve_fixture(app: axum::Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap()
    });
    (base, server)
}
