//! Cooldown persistence and the results that change it.

use super::*;

/// An empty configuration over `dir` that saves cooldown state.
fn cooling_config(dir: &Path) -> Config {
    let mut config = Config::parse("routing:\n  cooldown:\n    save-cooldown-status: true\n").unwrap();
    config.auth_dir = dir.to_path_buf();
    config
}

/// The file credentials `a.json` and `b.json` of claude in `dir`.
fn claude_pair(dir: &Path) -> Vec<Credential> {
    let metadata = |p: &str| {
        let mut m = Map::new();
        m.insert("type".into(), p.into());
        m
    };
    vec![
        Credential::from_file(dir, &dir.join("a.json"), metadata("claude")).unwrap(),
        Credential::from_file(dir, &dir.join("b.json"), metadata("claude")).unwrap(),
    ]
}

/// A file CLIProxyAPI wrote (local time with an offset) restores model and
/// credential-wide quota records; an expired record is dropped on rewrite.
fn go_cooldown_records() -> Vec<ck_utils::cooldown::Record> {
    let at = |secs: i64| {
        (chrono::Utc::now() + chrono::Duration::seconds(secs))
            .with_timezone(&chrono::FixedOffset::east_opt(7200).unwrap())
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, false)
    };
    let go = format!(
        r#"{{"version":1,"auth_id":"b.json","provider":"claude","updated_at":"{now}","records":[
{{"provider":"claude","auth_id":"b.json","status":"cooling","next_retry_after":"{late}","reason":"credential_quota","quota":{{"exceeded":true,"reason":"credential_quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"last_error":{{"message":"credential quota","retryable":false,"http_status":429}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m2","status":"cooling","next_retry_after":"{soon}","reason":"unauthorized","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"last_error":{{"message":"unauthorized","retryable":false,"http_status":401}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m4","status":"cooling","next_retry_after":"{soon}","reason":"quota","quota":{{"exceeded":true,"reason":"quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m5","status":"cooling","next_retry_after":"{past}","reason":"quota","quota":{{"exceeded":true,"reason":"quota","next_recover_at":"{late}","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"b.json","model":"m3","status":"cooling","next_retry_after":"{past}","reason":"boom","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}},
{{"provider":"claude","auth_id":"gone.json","model":"m1","status":"cooling","next_retry_after":"{late}","quota":{{"exceeded":false,"next_recover_at":"0001-01-01T00:00:00Z","observed_at":"0001-01-01T00:00:00Z"}},"updated_at":"{now}"}}]}}"#,
        now = at(0),
        late = at(600),
        soon = at(60),
        past = at(-5),
    );
    let mut go: serde_json::Value = serde_json::from_str(&go).unwrap();
    serde_json::from_value(go["records"].take()).unwrap()
}

/// What a runtime started over [`go_cooldown_records`] restores and rewrites.
fn assert_go_records_restored(rt: &crate::Runtime, backend: &crate::store::credential_store::CredentialDb) {
    let now = Instant::now();
    let upstream = rt.store.control.selector().upstream();
    let wait = |m: &str| upstream.wait("b.json", m, now).unwrap_or_default().as_secs();
    assert!((590..=600).contains(&wait("m9")), "credential quota blocks every model");
    assert!(upstream.quota_cooling("b.json", "m9", now));
    let records = upstream.records("b.json", "claude", now, std::time::SystemTime::now());
    let models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
    assert_eq!(
        models,
        ["", "m2", "m4"],
        "expired (by retry deadline) and unknown-credential records are dropped"
    );
    let m4 = records.iter().find(|r| r.model == "m4").unwrap();
    let left = m4
        .next_retry_after
        .unwrap()
        .duration_since(std::time::SystemTime::now())
        .unwrap();
    assert!(
        left > Duration::from_secs(590),
        "the later quota recovery wins: {left:?}"
    );
    rt.store.flush_cooldowns();
    let rewritten = ck_utils::cooldown::Backend::load(backend).unwrap();
    assert!(rewritten.iter().all(|r| r.auth_id != "gone.json" && r.model != "m3"));
}

/// SQLite cooldown snapshots survive restart and reset, and restore Go-format records.
#[test]
fn cooldowns_persist_restore_and_reset_through_sqlite() {
    let dir = std::env::temp_dir().join(format!(
        "cds-rt-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let config = || cooling_config(&dir);
    let creds = || claude_pair(&dir);
    let backend = private_backend(&creds());
    let rt = runtime_over(config(), creds(), backend.clone());
    let lease = select_model(&rt.store, "claude", "m1", &["b.json"]).unwrap();
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    lease.fail(quota);
    rt.store.flush_cooldowns();
    let saved = ck_utils::cooldown::Backend::load(&*backend).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!((&*saved[0].model, &*saved[0].reason), ("m1", "quota"));
    assert!(!dir.join("a.cds").exists(), "runtime writes only SQLite cooldowns");
    // A successful attempt on another credential changes no cooldown.
    select_model(&rt.store, "claude", "m1", &["a.json"])
        .unwrap()
        .complete(Outcome::Success);
    rt.store.flush_cooldowns();
    assert_eq!(ck_utils::cooldown::Backend::load(&*backend).unwrap().len(), 1);

    // A new process restores the cooldown.
    drop(rt);
    let rt = runtime_over(config(), creds(), backend.clone());
    let wait = rt
        .store
        .control
        .selector()
        .upstream()
        .wait("a.json", "m1", Instant::now())
        .unwrap();
    assert!(
        wait > Duration::from_secs(100) && wait <= Duration::from_secs(120),
        "{wait:?}"
    );
    assert_eq!(rt.store.reset_cooldowns("a.json"), ["m1"]);
    rt.store.flush_cooldowns();
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());

    let records = go_cooldown_records();
    drop(rt);
    ck_utils::cooldown::Backend::save(&*backend, records, std::time::SystemTime::now()).unwrap();
    let rt = runtime_over(config(), creds(), backend.clone());
    assert_go_records_restored(&rt, &backend);

    // Turning the option off persists the final state and stops writing.
    let mut disabled = Config::parse("").unwrap();
    disabled.auth_dir = dir.clone();
    rt.publish_config(disabled);
    rt.store.reset_cooldowns("b.json");
    rt.store.flush_cooldowns();
    assert!(
        !ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty(),
        "no writes once disabled"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cooldown_sqlite_constructor_flushes_on_shutdown() {
    let dir = std::env::temp_dir().join(format!("cooker-cooldown-sqlite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let auth = backend.auth_dir().join("a.json");
    backend
        .save(&auth, br#"{"type":"claude","access_token":"private-test"}"#)
        .unwrap();
    let mut config = Config::parse("routing: {cooldown: {save-cooldown-status: true}}\n").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    assert!(
        rt.store
            .control
            .selector()
            .upstream()
            .cooldowns_of("a.json", Instant::now())
            .is_empty()
    );
    rt.store.flush_cooldowns();
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    select_model(&rt.store, "claude", "m2", &[]).unwrap().fail(quota);
    rt.clone().finish_shutdown().await.unwrap();
    let saved = ck_utils::cooldown::Backend::load(&*backend).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].model, "m2");
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_failed_final_cooldown_checkpoint_makes_shutdown_incomplete() {
    let dir = std::env::temp_dir().join(format!("cooker-cooldown-failure-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let (database, backend) = sqlite_backend(&dir);
    backend
        .save(
            &backend.auth_dir().join("a.json"),
            br#"{"type":"claude","access_token":"private-test"}"#,
        )
        .unwrap();
    let mut config = Config::parse("routing: {cooldown: {save-cooldown-status: true}}\n").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    rt.store.flush_cooldowns();
    let blocked = crate::testing::block_checkpoint_install(&database);
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(120));
    select_model(&rt.store, "claude", "m2", &[]).unwrap().fail(quota);
    // Volatile scheduling feedback is immediate even though its checkpoint will fail.
    assert!(
        !rt.store
            .control
            .selector()
            .upstream()
            .cooldowns_of("a.json", Instant::now())
            .is_empty()
    );
    assert!(
        rt.clone().finish_shutdown().await.is_err(),
        "a lost final cooldown checkpoint must not report a complete shutdown"
    );
    drop(blocked);
    assert!(ck_utils::cooldown::Backend::load(&*backend).unwrap().is_empty());
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

async fn drain_persistence(rt: &crate::Runtime) {
    rt.store.persistence_tasks.close();
    rt.store.persistence_tasks.wait().await;
    rt.store.persistence_tasks.reopen();
}

async fn two_drained_outcomes(rt: &crate::Runtime) {
    for _ in 0..2 {
        select_model(&rt.store, "claude", "m1", &[])
            .unwrap()
            .complete(Outcome::Success);
    }
    drain_persistence(rt).await;
}

async fn record_outcomes_while_storage_is_held(
    rt: &crate::Runtime,
    database: &Arc<crate::store::config_store::ConfigStore>,
) {
    let (entered, ready) = tokio::sync::oneshot::channel();
    let (release, gate) = std::sync::mpsc::channel();
    let held = {
        let database = database.clone();
        std::thread::spawn(move || {
            let _conn = database.conn().unwrap();
            entered.send(()).unwrap();
            let _ = gate.recv_timeout(Duration::from_secs(5));
        })
    };
    ready.await.unwrap();
    let started = Instant::now();
    // Both outcome recording and another async job must finish while the real
    // storage coordination lock is held, not only after normalization drains.
    let completed = tokio::time::timeout(Duration::from_secs(1), async {
        tokio::join!(
            async {
                for _ in 0..2 {
                    select_model(&rt.store, "claude", "m1", &[])
                        .unwrap()
                        .complete(Outcome::Success);
                }
            },
            tokio::task::yield_now(),
        );
    })
    .await;
    let elapsed = started.elapsed();
    let _ = release.send(());
    held.join().unwrap();
    assert!(
        completed.is_ok() && elapsed < Duration::from_secs(1),
        "result recording stalled the async worker on storage: {elapsed:?}"
    );
}

async fn an_unrelated_revision_skips_normalization(
    rt: &crate::Runtime,
    database: &Arc<crate::store::config_store::ConfigStore>,
    backend: &crate::store::credential_store::CredentialDb,
    normalized: &[u8],
    revision: u64,
) {
    // An unrelated configuration revision is a real save, outside the counted
    // window. It must not cause normalization of this credential again.
    database
        .commit_if(
            &[crate::store::config_store::Op::Put {
                kind: "setting".into(),
                id: "routing".into(),
                spec: serde_json::json!({"strategy":"fill-first"}),
                ord: None,
                description: None,
                if_rev: None,
                if_absent: false,
            }],
            "test",
            "unrelated",
            false,
            None,
        )
        .unwrap();
    let effects = crate::testing::publication_effects::Counter::new(database);
    two_drained_outcomes(rt).await;
    assert_eq!(rt.store.get("a.json").unwrap().revision, revision);
    assert_eq!(effects.get(), 0, "unrelated revisions must not repeat normalization");
    assert_eq!(
        backend.read(&backend.auth_dir().join("a.json")).unwrap().unwrap(),
        normalized
    );
    drop(effects);
}

async fn a_new_revision_normalizes_once(
    rt: &crate::Runtime,
    database: &Arc<crate::store::config_store::ConfigStore>,
    revision: u64,
) {
    let mut patch = MetadataPatch::default();
    patch.set.insert("note".into(), "new relevant source revision".into());
    rt.store.apply_patch("a.json", revision, &patch).unwrap();
    assert!(rt.store.get("a.json").unwrap().revision > revision);
    let effects = crate::testing::publication_effects::Counter::new(database);
    two_drained_outcomes(rt).await;
    assert_eq!(
        effects.get(),
        1,
        "new relevant revision needs one normalization even for equal bytes"
    );
    two_drained_outcomes(rt).await;
    assert_eq!(
        effects.get(),
        1,
        "no redundant normalization after the new revision is saved"
    );
}

#[tokio::test]
async fn cooldown_credential_normalization_leaves_async_worker_and_runs_once_per_revision() {
    let dir = std::env::temp_dir().join(format!("cooker-result-sqlite-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("a.json"),
        br#"{"type":"claude","access_token":"private-test"}"#,
    )
    .unwrap();
    let (database, backend) = sqlite_backend(&dir);
    let mut config = Config::parse("").unwrap();
    config.auth_dir = backend.auth_dir();
    let scan = scan_private(&backend, &config);
    let rt = runtime_over(config, scan.credentials, backend.clone());
    rt.store.note_loaded(&scan.read);
    let effects = crate::testing::publication_effects::Counter::new(&database);
    record_outcomes_while_storage_is_held(&rt, &database).await;
    drain_persistence(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "one durable normalization, including the initial burst"
    );
    let normalized = backend.read(&backend.auth_dir().join("a.json")).unwrap().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&normalized).unwrap()["disabled"], false);
    assert_eq!(std::fs::read(backend.auth_dir().join("a.json")).unwrap(), normalized);
    two_drained_outcomes(&rt).await;
    assert_eq!(
        effects.get(),
        1,
        "same relevant revision must not repeat equal-byte I/O"
    );
    let revision = rt.store.get("a.json").unwrap().revision;
    drop(effects);

    an_unrelated_revision_skips_normalization(&rt, &database, &backend, &normalized, revision).await;

    a_new_revision_normalizes_once(&rt, &database, revision).await;
    rt.clone().finish_shutdown().await.unwrap();
    drop(rt);
    drop(backend);
    drop(database);
    std::fs::remove_dir_all(dir).unwrap();
}

fn rate_limited(scope: FailureScope) -> ExecError {
    let mut error = ExecError::local(429, scope, "rate limited");
    error.retry_after = Some(Duration::from_secs(120));
    error
}

/// Old `record_model`: a Codex 401 that cools the credential schedules a background refresh
/// of the rejected revision; another provider's 401 does not (it refreshes inline).
#[test]
fn a_codex_401_marks_its_revision_for_a_background_refresh() {
    let store = test_store(vec![
        cred("codex.json", "codex", false),
        cred("claude.json", "claude", false),
    ]);
    let revision = store.get("codex.json").unwrap().revision;
    select(&store, "codex")
        .unwrap()
        .fail(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    assert_eq!(
        store.unauthorized().pending.get("codex.json").map(|(r, _)| *r),
        Some(revision)
    );
    select(&store, "claude")
        .unwrap()
        .fail(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    assert!(!store.unauthorized().pending.contains_key("claude.json"));
}

#[derive(Default)]
pub(super) struct CountingBackend {
    saves: std::sync::atomic::AtomicUsize,
}

impl cooldown::Backend for CountingBackend {
    fn load(&self) -> Result<Vec<cooldown::Record>, String> {
        Ok(Vec::new())
    }

    fn save(&self, _: Vec<cooldown::Record>, _: std::time::SystemTime) -> Result<(), String> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Restore before replacing tokens so a saved refusal does not block the new token.
#[test]
fn enabling_saving_during_publication_restores_quota_but_not_the_replaced_tokens_refusal() {
    let credential = cred("b.json", "claude", false);
    let backend = private_backend(std::slice::from_ref(&credential));
    let mut records = go_cooldown_records();
    records.retain(|r| matches!(r.model.as_str(), "m2" | "m4"));
    cooldown::Backend::save(&*backend, records, std::time::SystemTime::now()).unwrap();
    let store = store_over(vec![credential.clone()], backend.clone());
    store.set_cooldown_backend(backend.clone());
    assert!(select_model(&store, "claude", "m4", &[]).is_some());

    let mut replaced = credential;
    replaced.metadata.insert("access_token".into(), "new-test-token".into());
    let config = Config::parse("routing: {cooldown: {save-cooldown-status: true}}").unwrap();
    let rules = Arc::new(Rules::new(config.routing(), &config));
    store.reconcile_publication(vec![replaced], &Default::default(), Some((Arc::new(config), rules)));
    assert!(
        select_model(&store, "claude", "m2", &[]).is_some(),
        "the old refusal is gone"
    );
    assert!(
        select_model(&store, "claude", "m4", &[]).is_none(),
        "the quota still applies"
    );
    store.flush_cooldowns();
    let saved = cooldown::Backend::load(&*backend).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].model, "m4");
}

/// A publication that turns the saving of cooldowns off saves them a last time.
#[test]
fn a_publication_that_stops_saving_cooldowns_saves_them_a_last_time() {
    let store = test_store(vec![cred("a.json", "claude", false)]);
    let backend = Arc::new(CountingBackend::default());
    store.set_cooldown_backend(backend.clone());
    store.set_save_cooldowns(true);
    store.flush_cooldowns();
    let saved = backend.saves.load(Ordering::SeqCst);
    let config = Config::parse("").unwrap();
    let rules = Arc::new(Rules::new(config.routing(), &config));
    let credentials = vec![cred("a.json", "claude", false)];
    store.reconcile_publication(credentials, &Default::default(), Some((Arc::new(config), rules)));
    store.flush_cooldowns();
    assert_eq!(backend.saves.load(Ordering::SeqCst), saved + 1);
}

/// Go `MarkResult` persists cooldowns only when this credential's records changed.
#[test]
fn only_a_result_that_changes_cooldowns_persists_them() {
    let store = test_store(vec![cred("a.json", "claude", false), cred("b.json", "claude", false)]);
    let backend = Arc::new(CountingBackend::default());
    store.set_cooldown_backend(backend.clone());
    store.set_save_cooldowns(true);
    store.flush_cooldowns();
    let before = backend.saves.load(Ordering::SeqCst);
    select_model(&store, "claude", "m1", &["b.json"])
        .unwrap()
        .complete(Outcome::Success);
    store.flush_cooldowns();
    assert_eq!(
        backend.saves.load(Ordering::SeqCst),
        before,
        "nothing changed, nothing written"
    );
    select_model(&store, "claude", "m1", &["b.json"])
        .unwrap()
        .fail(rate_limited(FailureScope::Model));
    store.flush_cooldowns();
    assert_eq!(
        backend.saves.load(Ordering::SeqCst),
        before + 1,
        "the new cooldown is written"
    );
}

/// Old `scheduler.reconcile`: a credential removed from the set takes its upstream state
/// with it, so the same ID added again starts without the removed one's cooldown.
#[test]
fn a_removed_credential_forgets_its_cooldown() {
    let credential = cred("forget.json", "claude", false);
    let store = test_store(vec![credential.clone()]);
    select(&store, "claude")
        .unwrap()
        .fail(rate_limited(FailureScope::Credential));
    assert!(select(&store, "claude").is_none(), "the credential cools");
    store.reconcile(Vec::new());
    store.reconcile(vec![credential]);
    assert!(select(&store, "claude").is_some());
}

/// Go `clearDisabledCooldownStates`: a publication that turns cooling off for a credential
/// (here the global `routing.cooldown.disable-cooling`) clears the cooldowns it holds.
#[test]
fn publishing_disable_cooling_clears_existing_cooldowns() {
    let credentials = vec![cred("cool.json", "claude", false)];
    let rt = runtime_over(
        Config::parse("").unwrap(),
        credentials.clone(),
        private_backend(&credentials),
    );
    select(&rt.store, "claude")
        .unwrap()
        .fail(rate_limited(FailureScope::Credential));
    assert!(select(&rt.store, "claude").is_none(), "the credential cools");
    assert!(rt.publish_config(Config::parse("routing:\n  cooldown:\n    disable-cooling: true\n").unwrap()));
    assert!(select(&rt.store, "claude").is_some());
}

/// Listings resolve an OAuth alias to its model and read live cooldowns: a cooldown
/// hides only that model's alias, and a reset shows it again without a reload.
#[test]
fn a_listing_hides_an_alias_whose_model_cools() {
    let text = "oauth:\n  model-alias:\n    claude:\n      - {name: claude-sonnet-5, alias: mid}\n";
    let credentials = vec![cred("alias.json", "claude", false)];
    let backend = private_backend(&credentials);
    let rt = runtime_over(Config::parse(text).unwrap(), credentials, backend);
    let listed = |id: &str| rt.available_by_provider("claude").iter().any(|spec| spec.id == id);
    assert!(listed("mid") && listed("claude-opus-5"));
    select_model(&rt.store, "claude", "claude-sonnet-5", &[])
        .unwrap()
        .fail(ExecError::local(403, FailureScope::Model, "forbidden"));
    assert!(!listed("mid") && listed("claude-opus-5"));
    rt.store.reset_cooldowns("alias.json");
    assert!(listed("mid"));
}
