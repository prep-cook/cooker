use super::tests::{account_jwt, codex_file, started_state};
use super::*;

/// Shutdown waits for a claimed commit past its limit: the production commit is paused
/// while it writes the binding.
#[tokio::test]
async fn shutdown_waits_for_the_write_of_a_claimed_siwc_binding() {
    use ck_utils::config_db::installation::{self, Stage};
    let (dir, owner, backend, state) = stored_fixture(Some(token_endpoint().await));
    let file = backend.auth_dir().join("codex.json");
    let sid = started_state(&state, bind(state.clone(), "codex.json".into()).await);
    // The commit's first publication of the database is the binding's write.
    let live = PathBuf::from(crate::testing::database_connection(&owner).path().unwrap());
    let (entered, writing) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let _paused = installation::once(&live, Stage::BeforeReplace, move || {
        let _ = entered.send(());
        let _ = released.recv();
        Ok(())
    });
    let req = CallbackRequest {
        state: sid.clone(),
        code: "c".into(),
        client_id: "oaiapp_issued".into(),
        ..Default::default()
    };
    assert_eq!(callback(&state, &req, None).unwrap(), Ok(()));
    tokio::time::timeout(Duration::from_secs(5), writing)
        .await
        .expect("the commit writes the binding")
        .unwrap();
    tokio::time::pause();
    let mut shutdown = Box::pin(state.shutdown());
    crate::testing::poll_past_the_shutdown_limit(&state.rt, shutdown.as_mut()).await;
    assert!(state.oauth.details(&sid).is_none(), "the pending session ends");
    tokio::time::resume();
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown).await.unwrap();
    let bound: Value = serde_json::from_slice(&backend.read(&file).unwrap().unwrap()).unwrap();
    assert_eq!(bound["siwc"]["refresh_token"], "siwc-rt");
    drop((state, backend, owner));
    std::fs::remove_dir_all(dir).unwrap();
}

/// `codex.json` for account "old" in an on-disk credential database the test can reach.
pub(super) fn stored_fixture(
    login_base: Option<String>,
) -> (
    PathBuf,
    Arc<crate::store::config_store::ConfigStore>,
    Arc<crate::store::credential_store::CredentialDb>,
    Arc<Management>,
) {
    let dir = std::env::temp_dir().join(format!("siwc-stored-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let owner = Arc::new(crate::testing::config_store(&dir.join("state.db")).unwrap());
    let backend = crate::store::credential_store::CredentialDb::initialize(owner.clone()).unwrap();
    let file = backend.auth_dir().join("codex.json");
    backend.save(&file, codex_file("old").as_bytes()).unwrap();
    let mut cfg = owner.load().unwrap().config;
    cfg.auth_dir = backend.auth_dir();
    let scan = backend.scan(&cfg).unwrap();
    let rt = crate::testing::management_runtime_with_db(
        cfg,
        scan.credentials,
        ck_provider::executors::Executors {
            claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
            codex: Default::default(),
            devices: Default::default(),
            openai: Default::default(),
            google: Default::default(),
        },
        backend.clone(),
    );
    let options = crate::management::api::Options {
        login_base,
        ..Default::default()
    };
    let state = Management::with_options(rt, owner.clone(), options);
    (dir, owner, backend, state)
}

/// The base URL of a loopback token endpoint that answers every exchange.
pub(super) async fn token_endpoint() -> String {
    let answer = format!(
        r#"{{"access_token":"siwc-at","refresh_token":"siwc-rt","id_token":"{}","scope":"openid chatgpt.tokens.use.direct","expires_in":3600}}"#,
        account_jwt("old")
    );
    let app = axum::Router::new().route(
        "/api/accounts/oauth/token",
        axum::routing::post(move || std::future::ready(answer.clone())),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}
