use super::*;

pub(super) async fn kimi(owner: &Owner<'_>, kimi_grants: &AtomicUsize) {
    let &Owner {
        root,
        store,
        db,
        base,
        client,
        ..
    } = owner;
    for provider in ["kimi", "kimi-ai"] {
        for case in ["success", "storage"] {
            client.credential_admission().await.unwrap();
            let sources = client.credential_sources().await.unwrap();
            let scratch = Arc::new(
                tempfile::Builder::new()
                    .prefix("cooker-login-")
                    .tempdir_in(root)
                    .unwrap(),
            );
            let (save, failure) = online_login_save(
                scratch.clone(),
                client.clone(),
                sources.documents,
                tokio::runtime::Handle::current(),
            );
            let before = db.documents().unwrap();
            let blocked = (case == "storage").then(|| operator_test::block_checkpoint_install(store));
            let flow = ck_provider::kimi_auth::DeviceFlow::new(
                wreq::Client::builder().no_proxy().build().unwrap(),
                "kimi.com",
                "e61bbe28-07ef-466d-8e5d-a344f94ab305",
            )
            .with_oauth_host(base);
            // The credential save, not the device polling interval, is under test here.
            tokio::time::pause();
            let result = ck_provider::kimi_auth::login_with(flow, provider, scratch.path(), true, Some(save)).await;
            tokio::time::resume();
            let error = failure.lock().unwrap().take();
            if case == "success" {
                let path = result.unwrap();
                assert!(error.is_none());
                let bytes = db
                    .read(&db.auth_dir().join(path.file_name().unwrap()))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    bytes,
                    std::fs::read(path).unwrap(),
                    "commit exact provider-rendered bytes"
                );
                let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(doc["type"], provider);
                assert_eq!(doc["access_token"], "kimi-FAKE");
                assert_eq!(doc["refresh_token"], "kimi-FAKE-REFRESH");
                assert_eq!(db.documents().unwrap().len(), before.len() + 1);
            } else {
                assert!(result.is_err());
                assert!(error.unwrap().contains("HTTP 500"));
                assert_eq!(
                    db.documents().unwrap(),
                    before,
                    "failed new login must not alter earlier credentials"
                );
            }
            drop(blocked);
            Arc::try_unwrap(scratch).unwrap().close().unwrap();
        }
    }
    assert_eq!(
        kimi_grants.load(Ordering::SeqCst),
        4,
        "one local token exchange per Kimi/Kimi.ai invocation"
    );
}

pub(super) async fn xai(owner: &Owner<'_>, xai_case: &serde_json::Value, xai_grants: &AtomicUsize) {
    let &Owner {
        root,
        store,
        db,
        base,
        client,
        ..
    } = owner;
    let xai_target = db.auth_dir().join(xai_case["existing_name"].as_str().unwrap());
    let xai_seed = xai_case["existing"].as_str().unwrap().as_bytes();
    for case in ["success", "storage", "replaced"] {
        db.save(&xai_target, xai_seed).unwrap();
        client.credential_admission().await.unwrap();
        let sources = client.credential_sources().await.unwrap();
        let scratch = Arc::new(
            tempfile::Builder::new()
                .prefix("cooker-login-")
                .tempdir_in(root)
                .unwrap(),
        );
        let (save, failure) = online_login_save(
            scratch.clone(),
            client.clone(),
            sources.documents,
            tokio::runtime::Handle::current(),
        );
        let replacement = br#"{"type":"xai","access_token":"replacement","opaque":"never overwrite"}"#;
        if case == "replaced" {
            db.save(&xai_target, replacement).unwrap();
        }
        let blocked = (case == "storage").then(|| operator_test::block_checkpoint_install(store));
        let auth = ck_provider::xai_auth::XaiAuth::new(wreq::Client::builder().no_proxy().build().unwrap())
            .with_issuer_origin(base);
        let result = ck_provider::xai_auth::login_with(auth, scratch.path(), true, Some(save)).await;
        let error = failure.lock().unwrap().take();
        if case == "success" {
            let path = result.unwrap();
            assert!(error.is_none());
            assert_eq!(path.file_name(), xai_target.file_name());
            let bytes = db.read(&xai_target).unwrap().unwrap();
            assert_eq!(bytes, std::fs::read(path).unwrap());
            let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(doc["access_token"], "at-2");
            assert_eq!(doc["note"], "<kept>");
            assert_eq!(doc["prefix"], "team");
            assert_eq!(doc["disabled"], true);
        } else {
            assert!(result.is_err());
            assert!(
                error
                    .unwrap()
                    .contains(if case == "storage" { "HTTP 500" } else { "HTTP 412" })
            );
            assert_eq!(
                db.read(&xai_target).unwrap().unwrap(),
                if case == "storage" { xai_seed } else { replacement }
            );
        }
        drop(blocked);
        Arc::try_unwrap(scratch).unwrap().close().unwrap();
    }
    assert_eq!(xai_grants.load(Ordering::SeqCst), 3);
}

pub(super) async fn claude(owner: &Owner<'_>, claude_grants: &AtomicUsize) {
    let &Owner { db, .. } = owner;
    // The file the login writes: org-1 hashes to c24787a7 (credential_file_name).
    let existing = db.auth_dir().join("claude-c24787a7-a@example.invalid.json");
    let mut canonical: Option<PathBuf> = None;
    for case in ["success", "storage", "replaced"] {
        if let Some(path) = canonical.take() {
            db.delete(&path).unwrap();
        }
        canonical = claude_case(owner, &existing, case).await;
    }
    assert_eq!(claude_grants.load(Ordering::SeqCst), 3);
}

async fn claude_case(owner: &Owner<'_>, existing: &Path, case: &str) -> Option<PathBuf> {
    let &Owner {
        root,
        store,
        db,
        base,
        client,
        ..
    } = owner;
    db.save(existing, CLAUDE_SEED).unwrap();
    client.credential_admission().await.unwrap();
    let sources = client.credential_sources().await.unwrap();
    let scratch = Arc::new(
        tempfile::Builder::new()
            .prefix("cooker-login-")
            .tempdir_in(root)
            .unwrap(),
    );
    hydrate_claude_sources(scratch.path(), &sources.documents).unwrap();
    let (save, failure) = online_login_save(
        scratch.clone(),
        client.clone(),
        sources.documents,
        tokio::runtime::Handle::current(),
    );
    if case == "replaced" {
        db.save(
            existing,
            br#"{"type":"claude","access_token":"replacement","note":"never delete"}"#,
        )
        .unwrap();
    }
    let before = db.documents().unwrap();
    let blocked = (case == "storage").then(|| operator_test::block_checkpoint_install(store));
    let (port, url, provider) = start_claude_provider(base, &scratch, save).await;
    let auth = url::Url::parse(&url.await.unwrap()).unwrap();
    let state = auth
        .query_pairs()
        .find(|(key, _)| key == "state")
        .unwrap()
        .1
        .into_owned();
    wreq::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!("http://127.0.0.1:{port}/callback?code=fake-code&state={state}"))
        .send()
        .await
        .unwrap();
    let result = provider.await.unwrap();
    let error = failure.lock().unwrap().take();
    let canonical = if case == "success" {
        Some(assert_claude_saved(db, existing, result.unwrap(), error))
    } else {
        assert!(result.is_err());
        assert!(
            error
                .unwrap()
                .contains(if case == "storage" { "HTTP 500" } else { "HTTP 412" })
        );
        assert_eq!(
            db.documents().unwrap(),
            before,
            "a failed login must not partially commit"
        );
        None
    };
    drop(blocked);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
    canonical
}

fn assert_claude_saved(db: &CredentialDb, existing: &Path, path: PathBuf, error: Option<String>) -> PathBuf {
    assert!(error.is_none());
    let target = db.auth_dir().join(path.file_name().unwrap());
    assert_eq!(target, existing);
    let bytes = db.read(&target).unwrap().unwrap();
    assert_eq!(bytes, std::fs::read(path).unwrap());
    let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(doc["access_token"], "sk-ant-oat-login-fake");
    assert_eq!(doc["note"], "<kept>");
    assert_eq!(doc["proxy_url"], "socks5://keep:1");
    target
}

async fn start_claude_provider(
    base: &str,
    scratch: &Arc<tempfile::TempDir>,
    save: ck_provider::login_store::LoginSave,
) -> (
    u16,
    tokio::sync::oneshot::Receiver<String>,
    tokio::task::JoinHandle<Result<PathBuf, ck_provider::exec::ExecError>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (shown, url) = tokio::sync::oneshot::channel::<String>();
    let interaction = ck_provider::claude_login::Interaction {
        manual_delay: std::time::Duration::from_secs(3600),
        prompt: None,
        show_url: Box::new(move |url| {
            let _ = shown.send(url.to_owned());
        }),
    };
    let oauth = ck_provider::oauth::OAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &format!("{base}/mock/claude/token"),
        &format!("{base}/mock/claude/profile"),
        &format!("{base}/mock/claude/roles"),
    );
    let owner = scratch.clone();
    let provider = tokio::spawn(async move {
        ck_provider::claude_login::login_with(owner.path(), listener, oauth, interaction, Some(save)).await
    });
    (port, url, provider)
}
