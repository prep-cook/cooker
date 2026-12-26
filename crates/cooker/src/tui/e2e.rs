//! The TUI against the real management router (in process, loopback only): the
//! password gate, lazy tab loading, and writes through the admin API.
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Arc;

use ck_server::Runtime;
use ck_server::management::api::{self as management, Management, Options};
use ck_server::store::config_store::ConfigStore;
use ck_server::store::credential_store::CredentialDb;

use super::app::{self, App};
use super::{Cmd, Msg, i18n};

const LOCAL_PASSWORD: &str = "fake-local-password";
/// bcrypt of `fake-secret-key`. Go and this port both refuse every management request,
/// the local password included, while no secret key is configured.
const SECRET_HASH: &str = "$2a$04$ZwmGqAwK/vcnBgQOZtSBE.RoTJoA.tmp0hCnv0bzqXssaSXsf63E6";

/// Starts the management router on 127.0.0.1 with the TUI's local password.
async fn serve(
    dir: &std::path::Path,
) -> (
    String,
    Arc<Management>,
    Arc<Runtime>,
    cooker::Assembly,
    tempfile::TempDir,
    tokio::task::JoinHandle<()>,
) {
    let store = Arc::new(ConfigStore::open(&dir.join("cooker.db")).unwrap());
    store.import_yaml(&format!(
        "config-version: 8\nmanagement:\n  secret-key: '{SECRET_HASH}'\naccess:\n  api-keys: [fake-key-a]\nobservability:\n  logs:\n    logging-to-file: false\n",
    ), "test", "TUI e2e").unwrap();
    let mut config = store.load().unwrap().config;
    let db = CredentialDb::initialize(store.clone()).unwrap();
    config.auth_dir = db.auth_dir();
    db.save(
        &config.auth_dir.join("claude-fake.json"),
        br#"{"type":"claude","email":"user@example.invalid","access_token":"fake-token"}"#,
    )
    .unwrap();
    let credentials = db.scan(&config).unwrap().credentials;
    let (rt, assembly, streams) = crate::operator_test::runtime_with_db(config, credentials, db).await;
    let state = Management::with_options(
        rt.clone(),
        store,
        Options {
            local_password: LOCAL_PASSWORD.into(),
            management_password: Some(String::new()),
            log_dir: Some(dir.join("logs")),
            update_check_disabled: Some(true),
            ..Options::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = management::router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, state, rt, assembly, streams, server)
}

/// Runs commands and feeds their messages back, as the TUI loop does. The logs tab's
/// next poll tick is not fed back, or the chain would never end. There is no deadline
/// here: a slow disk must not drop a write, and the client bounds its own requests.
async fn settle(app: &mut App, cmds: Vec<Cmd>) {
    let mut queue: VecDeque<Cmd> = cmds.into();
    let mut steps = 0;
    while let Some(c) = queue.pop_front() {
        steps += 1;
        assert!(steps < 100, "runaway command chain");
        match c.await {
            Msg::LogsTick => {}
            msg => queue.extend(app.message(msg).cmds),
        }
    }
}

async fn keys(app: &mut App, keys: &[&str]) {
    for key in keys {
        let step = app.key(key);
        assert!(!step.quit, "{key} quit");
        settle(app, step.cmds).await;
    }
}

async fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        keys(app, &[&c.to_string()]).await;
    }
}

fn joined(lines: &[String]) -> String {
    lines.join("\n")
}

#[test]
fn tui_drives_the_management_api() {
    // The locale is process-wide: hold the lock for the whole run.
    let _locale = i18n::LOCALE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    i18n::set_chinese(false);
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(drive());
}

async fn drive() {
    let dir = tempfile::tempdir().unwrap();
    let (base, management, rt, assembly, _streams, server) = serve(dir.path()).await;
    let mut app = App::new(&base, "", None);
    app.resize(100, 40);
    assert!(app.init().is_empty(), "the gate fetches nothing");

    drive_password_gate(&mut app, &base).await;
    drive_config_tab(&mut app, &management).await;
    drive_api_keys_tab(&mut app, &management).await;
    drive_auth_and_oauth_tabs(&mut app).await;
    server.abort();
    let _ = server.await;
    management.shutdown().await;
    drop(management);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

async fn drive_password_gate(app: &mut App, base: &str) {
    // Go's gate: an empty password, then a wrong one, then the right one.
    keys(app, &["enter"]).await;
    assert_eq!(app.auth_error, "password is required");
    type_text(app, "wrong").await;
    keys(app, &["enter"]).await;
    assert!(
        app.auth_error.starts_with("Connection failed: HTTP 401: "),
        "{}",
        app.auth_error
    );
    assert!(!app.authenticated);
    keys(app, &["ctrl+u"]).await;
    type_text(app, LOCAL_PASSWORD).await;
    keys(app, &["enter"]).await;
    assert!(app.authenticated, "{}", app.auth_error);
    // logging-to-file is off: no logs tab, and only the dashboard has loaded.
    assert_eq!(app.tabs.len(), 5);
    assert_eq!(app.initialized, [true, false, false, false, false, false]);
    let dashboard = joined(&app.dashboard.vp.text());
    assert!(dashboard.contains(&format!("● Connected  {base}")), "{dashboard}");
    assert!(
        dashboard.contains("🔑 1") && dashboard.contains("Auth Files (1 active)"),
        "{dashboard}"
    );
}

async fn drive_config_tab(app: &mut App, management: &Management) {
    // Config loads on first visit; Enter on Debug applies the setting.
    keys(app, &["tab"]).await;
    assert_eq!(app.active, app::CONFIG);
    let debug = app
        .config
        .fields
        .iter()
        .position(|f| f.path == "observability/logs/debug")
        .unwrap();
    assert_eq!(app.config.fields[debug].value, "false");
    for _ in 0..debug {
        keys(app, &["down"]).await;
    }
    keys(app, &["enter"]).await;
    assert_eq!(app.config.fields[debug].value, "true");
    assert!(joined(&app.config.vp.text()).contains("✓ Updated successfully"));
    // Turning logging-to-file on brings the logs tab back.
    let logging = app
        .config
        .fields
        .iter()
        .position(|f| f.path == "observability/logs/logging-to-file")
        .unwrap();
    for _ in debug..logging {
        keys(app, &["down"]).await;
    }
    keys(app, &["enter"]).await;
    assert!(app.logs_enabled);
    assert_eq!(app.tabs.len(), 6);
    let saved = management.config_store().load().unwrap().config;
    assert_eq!(saved.document["observability"]["logs"]["debug"].as_bool(), Some(true));
    assert_eq!(
        saved.document["observability"]["logs"]["logging-to-file"].as_bool(),
        Some(true)
    );
}

async fn drive_api_keys_tab(app: &mut App, management: &Management) {
    // API keys: add, then delete the first.
    keys(app, &["tab", "tab"]).await;
    assert_eq!(app.active, app::API_KEYS);
    assert_eq!(app.keys.keys.len(), 1);
    let original = app.keys.keys[0].clone();
    assert!(!joined(&app.keys.vp.text()).contains("fake-key"));
    // `q`, `L` and Tab are text while the field has focus.
    keys(app, &["a"]).await;
    type_text(app, "fake-key-qL").await;
    keys(app, &["tab", "enter"]).await;
    assert_eq!(app.keys.keys.len(), 2);
    let added = app.keys.keys[1].clone();
    assert_eq!(app.active, app::API_KEYS);
    // Editing starts empty, targets the resource identity, and advances its revision.
    keys(app, &["e"]).await;
    assert_eq!(app.keys.input.value(), "");
    type_text(app, "fake-key-edited").await;
    keys(app, &["enter"]).await;
    assert_eq!(app.keys.keys[0].id, original.id);
    assert!(app.keys.keys[0].rev > original.rev);
    let stored = || -> Vec<String> {
        let config = management.config_store().load().unwrap().config;
        config.client_keys.into_iter().map(|key| key.key).collect()
    };
    assert_eq!(stored(), ["fake-key-edited", "fake-key-qL"]);
    keys(app, &["d", "y"]).await;
    assert_eq!(app.keys.keys, [added]);
    assert_eq!(stored(), ["fake-key-qL"]);
    assert!(!joined(&app.keys.vp.text()).contains("fake-key"));
}

async fn drive_auth_and_oauth_tabs(app: &mut App) {
    // Auth files: disable the file through PATCH /credentials/{id}.
    keys(app, &["shift+tab"]).await;
    assert_eq!(app.active, app::AUTH_FILES);
    assert_eq!(app.auth.files.len(), 1);
    keys(app, &["e"]).await;
    assert_eq!(app.auth.files[0].get("disabled"), Some(&serde_json::Value::Bool(true)));
    // As in Go, the refreshed list clears the "✓ Disabled ..." line at once.
    let auth = joined(&app.auth.vp.text());
    assert!(
        auth.contains("▸ ○ claude-fake.json") && auth.contains(" disabled"),
        "{auth}"
    );

    // OAuth: every provider, Antigravity included, is offered as in Go.
    keys(app, &["tab", "tab"]).await;
    assert_eq!(app.active, app::OAUTH);
    let oauth = joined(&app.oauth.vp.text());
    assert!(oauth.contains(" 🟪 Antigravity \n"), "{oauth}");
    assert!(oauth.contains(" Codex (OpenAI) \n"), "{oauth}");
    keys(app, &["shift+tab", "shift+tab"]).await;

    // `L` switches every tab to Chinese; `q` quits outside the logs tab.
    keys(app, &["L"]).await;
    assert_eq!(app.tabs[0], "仪表盘");
    assert!(joined(&app.auth.vp.text()).contains("认证文件"));
    i18n::set_chinese(false);
    assert!(app.key("q").quit);
}

#[tokio::test]
async fn stale_config_editor_cannot_overwrite_a_newer_edit() {
    let dir = tempfile::tempdir().unwrap();
    let (base, management, rt, assembly, _streams, server) = serve(dir.path()).await;
    let mut a = App::new(&base, LOCAL_PASSWORD, None);
    let mut b = App::new(&base, LOCAL_PASSWORD, None);
    for app in [&mut a, &mut b] {
        keys(app, &["enter", "tab"]).await;
        app.config.cursor = app
            .config
            .fields
            .iter()
            .position(|f| f.path == "routing/retry/request-retry")
            .unwrap();
        keys(app, &["enter", "ctrl+u"]).await;
    }
    type_text(&mut a, "7").await;
    keys(&mut a, &["enter"]).await;
    type_text(&mut b, "9").await;
    keys(&mut b, &["enter"]).await;
    let value = management
        .config_store()
        .load()
        .unwrap()
        .config
        .routing
        .retry
        .request_retry;
    assert_eq!(value, 7, "stale setting overwrote the first editor");
    assert_eq!(
        b.config.fields[b.config.cursor].value, "7",
        "the stale editor must reload"
    );
    assert!(!b.config.editing);
    keys(&mut b, &["enter", "ctrl+u"]).await;
    type_text(&mut b, "11").await;
    keys(&mut b, &["enter"]).await;
    assert_eq!(
        management
            .config_store()
            .load()
            .unwrap()
            .config
            .routing
            .retry
            .request_retry,
        11
    );

    server.abort();
    let _ = server.await;
    management.shutdown().await;
    drop(management);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

#[tokio::test]
async fn auth_confirmation_cannot_delete_a_replacement_after_preparation() {
    assert_stale_auth_row_does_not_delete_replacement(true).await;
}

#[tokio::test]
async fn auth_confirmation_cannot_delete_a_replacement_before_preparation() {
    assert_stale_auth_row_does_not_delete_replacement(false).await;
}

async fn assert_stale_auth_row_does_not_delete_replacement(prepare_before_replacement: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (base, management, rt, assembly, _streams, server) = serve(dir.path()).await;
    let mut app = App::new(&base, LOCAL_PASSWORD, None);
    keys(&mut app, &["enter", "tab", "tab"]).await;
    assert_eq!(app.auth.files[0]["email"], "user@example.invalid");
    if prepare_before_replacement {
        keys(&mut app, &["d"]).await;
    }
    let backend = rt.store().credential_backend();
    let file = backend.auth_dir().join("claude-fake.json");
    let replacement = br#"{"type":"claude","email":"replacement@example.invalid","access_token":"fake-replacement"}"#;
    let other = super::Client::new(&base, LOCAL_PASSWORD);
    let sources = other.credential_sources().await.unwrap().documents;
    other
        .save_credentials(&[("claude-fake.json".into(), replacement.to_vec())], &sources)
        .await
        .unwrap();
    assert_eq!(
        app.auth.files[0]["email"], "user@example.invalid",
        "the operator still sees the original row"
    );
    if !prepare_before_replacement {
        keys(&mut app, &["d"]).await;
    }
    keys(&mut app, &["y"]).await;
    assert!(
        backend
            .read(&file)
            .unwrap()
            .as_deref()
            .is_some_and(|bytes| bytes == replacement),
        "confirmation of the displayed row deleted or changed its replacement"
    );
    // A fresh listing and confirmation authorize deletion of the replacement.
    keys(&mut app, &["r"]).await;
    assert_eq!(app.auth.files[0]["email"], "replacement@example.invalid");
    keys(&mut app, &["d", "y"]).await;
    assert!(backend.read(&file).unwrap().is_none());
    server.abort();
    let _ = server.await;
    management.shutdown().await;
    drop(management);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_managed_files_are_offered_for_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let (base, management, rt, assembly, _streams, server) = serve(dir.path()).await;
    let backend = rt.store().credential_backend();
    let external = dir.path().join("claude-fake.json");
    let external_document = br#"{"type":"claude","email":"external@example.invalid","access_token":"fake-external"}"#;
    backend.save(&external, external_document).unwrap();
    let scan = backend.scan(&rt.config()).unwrap();
    assert!(rt.store().reconcile_scanned(scan.credentials, &scan.read).is_empty());
    let mut app = App::new(&base, LOCAL_PASSWORD, None);
    keys(&mut app, &["enter", "tab", "tab"]).await;
    let rows = &app.auth.files;
    let external_index = rows
        .iter()
        .position(|row| row["email"] == "external@example.invalid")
        .unwrap();
    assert_eq!(rows[external_index]["id"].as_str(), external.to_str());
    let managed = rows.iter().find(|row| row["email"] == "user@example.invalid").unwrap();
    let digest = managed["document_hash"].as_str().expect("managed row has a hash");
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert!(!serde_json::to_string(rows).unwrap().contains("fake-external"));
    app.auth.cursor = external_index;
    keys(&mut app, &["d", "y"]).await;
    assert_eq!(
        backend.read(&external).unwrap().as_deref(),
        Some(external_document.as_slice())
    );
    assert!(
        backend
            .read(&backend.auth_dir().join("claude-fake.json"))
            .unwrap()
            .is_some()
    );
    server.abort();
    let _ = server.await;
    management.shutdown().await;
    drop(management);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}

#[tokio::test]
async fn edited_external_auth_row_stays_external() {
    let dir = tempfile::tempdir().unwrap();
    let (base, management, rt, assembly, _streams, server) = serve(dir.path()).await;
    let backend = rt.store().credential_backend();
    let external = dir.path().join("claude-external.json");
    backend
        .save(&external, br#"{"type":"claude","email":"external@example.invalid"}"#)
        .unwrap();
    let scan = backend.scan(&rt.config()).unwrap();
    assert!(rt.store().reconcile_scanned(scan.credentials, &scan.read).is_empty());

    let client = super::Client::new(&base, LOCAL_PASSWORD);
    let external_id = external.to_str().unwrap();
    let rows = client.get_auth_files().await.unwrap();
    let row = rows.iter().find(|row| row["id"].as_str() == Some(external_id)).unwrap();
    client
        .patch_auth_file_fields(
            &super::client::AuthFile::of(row),
            vec![("note", "edited outside the managed directory".into())],
        )
        .await
        .unwrap();
    let rows = client.get_auth_files().await.unwrap();
    let row = rows
        .iter()
        .find(|row| row["email"] == "external@example.invalid")
        .unwrap();
    assert_eq!(
        row["id"].as_str(),
        Some(external_id),
        "external source became a managed file"
    );
    assert_eq!(row["path"].as_str(), Some(external_id));
    assert_eq!(row["note"], "edited outside the managed directory");

    server.abort();
    let _ = server.await;
    management.shutdown().await;
    drop(management);
    rt.finish_shutdown().await.unwrap();
    assembly.shutdown().await.unwrap();
}
