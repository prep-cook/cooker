use super::*;
use crate::login::{hydrate_claude_sources, hydrate_login_source, online_login_save};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::Notify;

mod fixtures;
mod provider_cases;

use fixtures::{codex_fixture, provider_routes, serve_fixture, xai_fixture, xai_routes};

struct Owner<'a> {
    root: &'a Path,
    store: &'a Arc<ConfigStore>,
    db: &'a CredentialDb,
    base: &'a str,
    client: &'a Arc<tui::Client>,
}

const CLAUDE_SEED: &[u8] = br#"{"type":"claude","email":"a@example.invalid","organization_uuid":"org-1","access_token":"old","note":"<kept>","proxy_url":"socks5://keep:1"}"#;

pub(super) async fn run() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let store = Arc::new(ConfigStore::open(&root.join("service.db")).unwrap());
    store.import_yaml("oauth: {}\n", "test", "device flow").unwrap();
    let db = CredentialDb::initialize(store.clone()).unwrap();
    let mut config = store.load().unwrap().config;
    config.auth_dir = db.auth_dir();
    let (rt, assembly, _streams) = operator_test::runtime_with_db(config, Vec::new(), db.clone()).await;
    let state = ck_server::management::api::Management::with_options(
        rt.clone(),
        store.clone(),
        ck_server::management::api::Options {
            management_password: Some("device-fixture-key".into()),
            ..Default::default()
        },
    );
    let (name, token) = codex_fixture();
    let grants = Arc::new(AtomicUsize::new(0));
    let kimi_grants = Arc::new(AtomicUsize::new(0));
    let claude_grants = Arc::new(AtomicUsize::new(0));
    let reply_ready = Arc::new(tokio::sync::Notify::new());
    let reply_release = Arc::new(tokio::sync::Notify::new());
    let app = provider_routes(
        ck_server::management::api::router(state.clone()),
        token,
        &grants,
        &kimi_grants,
        &claude_grants,
        &reply_ready,
        &reply_release,
    );
    let xai_case = xai_fixture();
    let xai_grants = Arc::new(AtomicUsize::new(0));
    let app = xai_routes(app, &xai_case, &xai_grants);
    let (base, server) = serve_fixture(app).await;
    let client = Arc::new(tui::Client::new(&base, "device-fixture-key"));
    let target = db.auth_dir().join(&name);
    let owner = Owner {
        root: &root,
        store: &store,
        db: &db,
        base: &base,
        client: &client,
    };
    for case in ["success", "storage", "replaced", "deleted"] {
        codex_device_case(&owner, &target, &name, case, &reply_ready, &reply_release).await;
    }
    assert_eq!(
        grants.load(Ordering::SeqCst),
        4,
        "one local grant per invocation, no provider retries"
    );
    siwc_login_config(&owner).await;
    for case in ["success", "storage", "deleted"] {
        siwc_case(&owner, &target, case).await;
    }
    assert_eq!(
        grants.load(Ordering::SeqCst),
        7,
        "SIWC also consumes only one local grant per invocation"
    );
    provider_cases::kimi(&owner, &kimi_grants).await;
    provider_cases::xai(&owner, &xai_case, &xai_grants).await;
    provider_cases::claude(&owner, &claude_grants).await;
    rendered_read_failure(&owner).await;
    repeated_writes(&owner).await;
    overlapping_writes(&owner).await;
    server.abort();
    let _ = server.await;
    state.shutdown().await;
    drop((client, state, db, store));
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

async fn codex_device_case(
    owner: &Owner<'_>,
    target: &Path,
    name: &str,
    case: &str,
    reply_ready: &Notify,
    reply_release: &Notify,
) {
    let &Owner {
        root,
        store,
        db,
        base,
        client,
        ..
    } = owner;
    let seed = br#"{"type":"codex","disabled":false,"access_token":"old-fixture","opaque":{"keep":[1,true]}}"#;
    db.save(target, seed).unwrap();
    client.credential_admission().await.unwrap();
    let sources = client.credential_sources().await.unwrap();
    let replacement = br#"{"type":"codex","replacement":"never overwrite"}"#;
    if case == "replaced" {
        db.save(target, replacement).unwrap();
    }
    if case == "deleted" {
        db.delete(target).unwrap();
    }
    let blocked = (case == "storage").then(|| operator_test::block_checkpoint_install(store));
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
    let oauth = ck_provider::codex_oauth::CodexOAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &format!("{base}/mock/token"),
        &format!("{base}/mock/usercode"),
        &format!("{base}/mock/device"),
    );
    let dir = scratch.path().to_owned();
    let provider = tokio::spawn(async move {
        ck_provider::codex_oauth::device_login_with(
            &dir,
            &ck_provider::codex_oauth::LoginOptions {
                callback_port: 0,
                no_browser: true,
            },
            Some(save),
            oauth,
        )
        .await
    });
    if case == "success" {
        tokio::time::timeout(std::time::Duration::from_secs(8), reply_ready.notified())
            .await
            .unwrap();
        assert!(
            !provider.is_finished(),
            "a provider save must not return Ok before its API acknowledgement"
        );
        reply_release.notify_one();
    }
    let result = provider.await.unwrap();
    let error = failure.lock().unwrap().take();
    assert_codex_result(owner, target, name, case, result, error, (seed, replacement));
    drop(blocked);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
}

fn assert_codex_result(
    owner: &Owner<'_>,
    target: &Path,
    name: &str,
    case: &str,
    result: Result<PathBuf, ck_provider::exec::ExecError>,
    error: Option<String>,
    (seed, replacement): (&[u8], &[u8]),
) {
    let &Owner { root, store, db, .. } = owner;
    match case {
        "success" => {
            result.unwrap();
            assert!(error.is_none());
            let bytes = db.read(target).unwrap().unwrap();
            let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(doc["access_token"], "at-FAKE");
            assert_eq!(doc["opaque"]["keep"], serde_json::json!([1, true]));
            let copy = root.join("portable.db");
            std::fs::copy(store.path().unwrap(), &copy).unwrap();
            let cold = Arc::new(ConfigStore::open(&copy).unwrap());
            let restored = CredentialDb::initialize(cold.clone()).unwrap();
            assert_eq!(restored.read(&restored.auth_dir().join(name)).unwrap().unwrap(), bytes);
            drop((restored, cold));
        }
        "storage" => {
            assert!(result.is_err());
            assert!(error.unwrap().contains("HTTP 500"));
            assert_eq!(db.read(target).unwrap().unwrap(), seed);
        }
        "replaced" => {
            assert!(result.is_err());
            assert!(error.unwrap().contains("HTTP 412"));
            assert_eq!(db.read(target).unwrap().unwrap(), replacement);
        }
        _ => {
            assert!(result.is_err());
            assert!(error.unwrap().contains("HTTP 412"));
            assert!(
                db.read(target).unwrap().is_none(),
                "a returned grant cannot resurrect a deleted source"
            );
        }
    }
}

async fn siwc_login_config(owner: &Owner<'_>) {
    let &Owner { store, client, .. } = owner;
    store
        .edit("test", "SIWC options", |document| {
            document["oauth"]["providers"]["codex"]["signin-with-chatgpt-identifier"] =
                serde_json::json!("owned-fixture");
            document["requests"]["proxy-url"] = serde_json::json!("http://fixture-user:fixture-password@127.0.0.1:9");
            document["artificial-analysis"] =
                serde_json::json!({"url": "http://127.0.0.1:9", "api-key": "unneeded-server-secret"});
            Ok(())
        })
        .unwrap();
    // A built-in login reads only the proxy and the SIWC identifier, never the
    // complete secret-bearing configuration (the compiler adds `config-version`).
    let minimal = client.login_config(true).await.unwrap();
    let sections: Vec<_> = minimal.document.as_mapping().unwrap().keys().cloned().collect();
    assert!(
        sections
            .iter()
            .all(|key| key == "requests" || key == "oauth" || key == "config-version"),
        "{sections:?}"
    );
    assert!(
        !serde_json::to_string(&minimal.document)
            .unwrap()
            .contains("unneeded-server-secret")
    );
}

async fn siwc_case(owner: &Owner<'_>, target: &Path, case: &str) {
    let &Owner {
        root,
        store,
        db,
        base,
        client,
        ..
    } = owner;
    let siwc_seed = br#"{"type":"codex","access_token":"outer-at","refresh_token":"outer-rt","opaque":{"keep":true},"siwc":{"device_id":"E61BBE28-07EF-466D-8E5D-A344F94AB305"}}"#;
    db.save(target, siwc_seed).unwrap();
    client.credential_admission().await.unwrap();
    let mut config = client.login_config(true).await.unwrap();
    assert_eq!(ck_provider::codex_siwc::identifier(&config), "owned-fixture");
    assert_eq!(
        config.document["requests"]["proxy-url"].as_str().unwrap(),
        "http://fixture-user:fixture-password@127.0.0.1:9"
    );
    let sources = client.credential_sources().await.unwrap();
    let selected = online_siwc_target(target.to_str().unwrap(), &sources).unwrap();
    let scratch = Arc::new(
        tempfile::Builder::new()
            .prefix("cooker-login-")
            .tempdir_in(root)
            .unwrap(),
    );
    hydrate_login_source(
        scratch.path(),
        &scratch.path().join(&selected),
        &sources.documents[&selected].bytes,
    )
    .unwrap();
    config.auth_dir = scratch.path().to_owned();
    let (save, failure) = online_login_save(
        scratch.clone(),
        client.clone(),
        sources.documents,
        tokio::runtime::Handle::current(),
    );
    let (port, shown, provider) = start_siwc_provider(base, config, selected, save);
    let auth = url::Url::parse(&shown.await.unwrap()).unwrap();
    let query = |key: &str| auth.query_pairs().find(|(name, _)| name == key).unwrap().1.into_owned();
    assert_eq!(query("agent_name_hint"), "owned-fixture");
    assert_eq!(
        query("ext_agent_host_id"),
        "urn:uuid:e61bbe28-07ef-466d-8e5d-a344f94ab305",
        "the captured device ID must exist in scratch before upstream work"
    );
    let blocked = (case == "storage").then(|| operator_test::block_checkpoint_install(store));
    if case == "deleted" {
        db.delete(target).unwrap();
    }
    wreq::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!(
            "http://127.0.0.1:{port}/auth/callback?code=local-code&state={}&client_id=oaiapp_fixture",
            query("state")
        ))
        .send()
        .await
        .unwrap();
    let result = provider.await.unwrap();
    let error = failure.lock().unwrap().take();
    assert_siwc_result(db, target, case, result, error, siwc_seed);
    drop(blocked);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
}

fn start_siwc_provider(
    base: &str,
    config: Config,
    selected: String,
    save: ck_provider::login_store::LoginSave,
) -> (
    u16,
    tokio::sync::oneshot::Receiver<String>,
    tokio::task::JoinHandle<Result<PathBuf, ck_provider::codex_siwc_bind::BindError>>,
) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let (show, shown) = tokio::sync::oneshot::channel::<String>();
    let interaction = ck_provider::claude_login::Interaction {
        manual_delay: std::time::Duration::from_secs(3600),
        prompt: None,
        show_url: Box::new(move |url| {
            let _ = show.send(url.to_owned());
        }),
    };
    let oauth = ck_provider::codex_oauth::CodexOAuth::with_endpoints(
        wreq::Client::builder().no_proxy().build().unwrap(),
        &format!("{base}/mock/token"),
        &format!("{base}/mock/usercode"),
        &format!("{base}/mock/device"),
    )
    .with_siwc_token_url(&format!("{base}/mock/token"));
    let provider = tokio::spawn(async move {
        ck_provider::codex_siwc_bind::bind_with(&config, &selected, port, oauth, interaction, Some(save)).await
    });
    (port, shown, provider)
}

fn assert_siwc_result(
    db: &CredentialDb,
    target: &Path,
    case: &str,
    result: Result<PathBuf, ck_provider::codex_siwc_bind::BindError>,
    error: Option<String>,
    siwc_seed: &[u8],
) {
    if case == "success" {
        result.unwrap();
        assert!(error.is_none());
        let bytes = db.read(target).unwrap().unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["access_token"], "outer-at");
        assert_eq!(doc["refresh_token"], "outer-rt");
        assert_eq!(doc["opaque"]["keep"], true);
        assert_eq!(doc["use_siwc"], true);
        assert_eq!(doc["siwc"]["client_id"], "oaiapp_fixture");
        assert_eq!(doc["siwc"]["device_id"], "e61bbe28-07ef-466d-8e5d-a344f94ab305");
    } else {
        assert!(result.is_err());
        assert!(
            error
                .unwrap()
                .contains(if case == "storage" { "HTTP 500" } else { "HTTP 412" })
        );
        if case == "storage" {
            assert_eq!(db.read(target).unwrap().unwrap(), siwc_seed);
        } else {
            assert!(db.read(target).unwrap().is_none());
        }
    }
}

async fn rendered_read_failure(owner: &Owner<'_>) {
    let &Owner { db, client, root, .. } = owner;
    let guarded = db.auth_dir().join("guarded.json");
    db.save(&guarded, CLAUDE_SEED).unwrap();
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
    let target = scratch.path().join("guarded.json");
    let failed_read = tokio::task::spawn_blocking(move || {
        ck_provider::login_store::save_login(Some(&save), std::slice::from_ref(&target), || {
            std::fs::remove_file(&target).map_err(|error| error.to_string())?;
            std::fs::create_dir(&target).map_err(|error| error.to_string())
        })
    })
    .await
    .unwrap();
    assert!(failed_read.is_err(), "a rendered read error is not deletion intent");
    assert!(failure.lock().unwrap().take().is_some());
    assert_eq!(db.read(&guarded).unwrap().unwrap(), CLAUDE_SEED);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
}

async fn repeated_writes(owner: &Owner<'_>) {
    let &Owner { db, client, root, .. } = owner;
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
    let repeat = db.auth_dir().join("repeat-opaque.json");
    for value in [1, 2, 3] {
        if value == 3 {
            db.save(&repeat, br#"{"type":"opaque-type","opaque":"external replacement"}"#)
                .unwrap();
        }
        let path = scratch.path().join("repeat-opaque.json");
        let callback = save.clone();
        let bytes = serde_json::to_vec(&serde_json::json!({"type":"opaque-type","opaque":value})).unwrap();
        let rendered = bytes.clone();
        let result = tokio::task::spawn_blocking(move || {
            ck_provider::login_store::save_login(Some(&callback), std::slice::from_ref(&path), || {
                std::fs::write(&path, rendered).map_err(|error| error.to_string())
            })
        })
        .await
        .unwrap();
        if value < 3 {
            result.unwrap();
            assert_eq!(
                db.read(&repeat).unwrap().unwrap(),
                bytes,
                "a later host save may build only on its own acknowledged result"
            );
        } else {
            assert!(result.is_err());
            assert!(failure.lock().unwrap().take().unwrap().contains("HTTP 412"));
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&db.read(&repeat).unwrap().unwrap()).unwrap()["opaque"],
                "external replacement"
            );
        }
    }
    drop(save);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
}

async fn overlapping_writes(owner: &Owner<'_>) {
    let &Owner { db, client, root, .. } = owner;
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
    let a_entered = Arc::new(tokio::sync::Notify::new());
    let b_entered = Arc::new(tokio::sync::Notify::new());
    let (release_a, wait_a) = std::sync::mpsc::channel::<()>();
    let (release_b, wait_b) = std::sync::mpsc::channel::<()>();
    let path = scratch.path().join("parallel-opaque.json");
    let a_bytes = br#"{"type":"opaque-type","invocation":"A"}"#.to_vec();
    let b_bytes = br#"{"type":"opaque-type","invocation":"B"}"#.to_vec();
    let (callback, target, started, rendered) = (save.clone(), path.clone(), a_entered.clone(), a_bytes.clone());
    let a = tokio::task::spawn_blocking(move || {
        ck_provider::login_store::save_login(Some(&callback), std::slice::from_ref(&target), || {
            std::fs::write(&target, rendered).map_err(|error| error.to_string())?;
            started.notify_one();
            wait_a.recv().map_err(|error| error.to_string())
        })
    });
    a_entered.notified().await;
    let (callback, target, started, rendered) = (save.clone(), path, b_entered.clone(), b_bytes);
    let mut b = tokio::task::spawn_blocking(move || {
        ck_provider::login_store::save_login(Some(&callback), std::slice::from_ref(&target), || {
            std::fs::write(&target, rendered).map_err(|error| error.to_string())?;
            started.notify_one();
            wait_b.recv().map_err(|error| error.to_string())
        })
    });
    let early_b = tokio::select! {
        _ = b_entered.notified() => None,
        result = &mut b => Some(result.unwrap()),
    };
    release_a.send(()).unwrap();
    let a_result = a.await.unwrap();
    let b_result = match early_b {
        Some(result) => result,
        None => {
            release_b.send(()).unwrap();
            b.await.unwrap()
        }
    };
    a_result.unwrap();
    assert_eq!(
        db.read(&db.auth_dir().join("parallel-opaque.json")).unwrap().unwrap(),
        a_bytes,
        "a successful callback must acknowledge its own rendered output, never an overlapping writer's bytes"
    );
    assert!(
        b_result.is_err(),
        "overlap must conflict or serialize, not replace an in-flight renderer"
    );
    assert!(failure.lock().unwrap().take().is_some());
    drop(save);
    Arc::try_unwrap(scratch).unwrap().close().unwrap();
}
