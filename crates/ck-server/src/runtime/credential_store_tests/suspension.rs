//! Suspended logins: late results, failed saves and what ends a suspension.

use super::*;

const SUSPENDED: &str = r#"{"error":{"code":403,"status":"PERMISSION_DENIED","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"TOS_VIOLATION"}]}}"#;

fn refused() -> ExecError {
    ExecError::local(403, FailureScope::Credential, SUSPENDED).from_upstream()
}

struct Fixture {
    dir: std::path::PathBuf,
    database: Arc<crate::store::config_store::ConfigStore>,
    backend: Arc<crate::store::credential_store::CredentialDb>,
    cfg: Config,
    store: Arc<CredentialStore>,
}

fn document(token: &str, disabled: bool) -> Vec<u8> {
    format!(
        r#"{{"type":"antigravity","access_token":"at-{token}","refresh_token":"rt-{token}","disabled":{disabled}}}"#
    )
    .into_bytes()
}

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("cooker-suspension-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), document("1", false)).unwrap();
        let (database, backend) = sqlite_backend(&dir);
        let mut cfg = Config::parse("").unwrap();
        cfg.auth_dir = backend.auth_dir();
        let scan = backend.scan(&cfg).unwrap();
        let store = store_over(scan.credentials, backend.clone());
        store.note_loaded(&scan.read);
        Self {
            dir,
            database,
            backend,
            cfg,
            store,
        }
    }

    /// Reads every document again, as a reload does.
    fn reload(&self) {
        let scan = self.backend.scan(&self.cfg).unwrap();
        self.store.reconcile_scanned(scan.credentials, &scan.read);
    }

    fn save(&self, document: &[u8]) {
        self.backend.save(&self.cfg.auth_dir.join("a.json"), document).unwrap();
        self.reload();
    }

    fn saved(&self) -> Value {
        let bytes = self.backend.read(&self.cfg.auth_dir.join("a.json")).unwrap().unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn current(&self) -> Arc<Credential> {
        self.store.get("a.json").unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[test]
fn a_suspension_is_saved_and_a_new_login_ends_it() {
    let f = Fixture::new();
    select(&f.store, "antigravity").unwrap().fail(refused());
    assert!(f.current().suspended());
    assert_eq!(f.saved()["disabled"], true);
    assert_eq!(f.saved()["disabled_reason"], "terms_violation");
    assert!(select(&f.store, "antigravity").is_none());
    f.reload();
    assert!(f.current().suspended());

    f.save(&document("2", false));
    assert!(!f.current().disabled);
    assert!(select(&f.store, "antigravity").is_some());
}

#[test]
fn a_refresh_during_the_attempt_does_not_hide_a_suspension() {
    let f = Fixture::new();
    let lease = select(&f.store, "antigravity").unwrap();
    let mut patch = MetadataPatch::default();
    patch.set.insert("access_token".into(), "at-refreshed".into());
    patch.set.insert("refresh_token".into(), "rt-rotated".into());
    f.store
        .apply_patch("a.json", lease.credential().revision, &patch)
        .unwrap();
    lease.fail(refused());
    assert!(f.current().suspended());
    assert_eq!(f.saved()["access_token"], "at-refreshed");
}

#[test]
fn a_late_refusal_does_not_disable_a_new_login() {
    let f = Fixture::new();
    let lease = select(&f.store, "antigravity").unwrap();
    f.save(&document("2", false));
    lease.fail(refused());
    assert!(!f.current().disabled);
    assert!(select(&f.store, "antigravity").is_some());
}

#[test]
fn a_late_refusal_does_not_disable_a_login_enabled_by_hand() {
    let f = Fixture::new();
    let lease = select(&f.store, "antigravity").unwrap();
    f.save(&document("1", true));
    f.save(&document("1", false));
    lease.fail(refused());
    assert!(!f.current().disabled);
    assert!(select(&f.store, "antigravity").is_some());
}

/// An upload saves its document before the store reads it.
#[test]
fn a_late_suspension_does_not_overwrite_a_login_saved_meanwhile() {
    let f = Fixture::new();
    let path = f.cfg.auth_dir.join("a.json");
    let lease = select(&f.store, "antigravity").unwrap();
    f.backend.save(&path, &document("2", false)).unwrap();
    lease.fail(refused());
    assert_eq!(f.backend.read(&path).unwrap().unwrap(), document("2", false));
    f.reload();
    assert!(!f.current().disabled);
    assert!(select(&f.store, "antigravity").is_some());
}

#[test]
fn a_late_refusal_does_not_disable_a_credential_of_another_provider() {
    let f = Fixture::new();
    let lease = select(&f.store, "antigravity").unwrap();
    f.save(br#"{"type":"codex","access_token":"at-1","refresh_token":"rt-1","disabled":false}"#);
    lease.fail(refused());
    assert_eq!(f.current().provider, "codex");
    assert!(!f.current().disabled);
}

#[test]
fn a_late_suspension_keeps_the_hold_of_a_newer_login() {
    let f = Fixture::new();
    let first = f.current();
    f.save(&document("2", false));
    let second = f.current();
    assert!(f.store.hold_suspended(std::slice::from_ref(&second), &second));
    f.store.queue_suspension(&first);
    assert!(!f.store.can_dispatch(&second));
    f.store.queue_suspension(&second);
    assert!(f.current().suspended());
}

#[test]
fn a_suspended_login_stays_out_of_use_when_the_store_cannot_be_written() {
    let f = Fixture::new();
    let blocked = crate::testing::block_checkpoint_install(&f.database);
    select(&f.store, "antigravity").unwrap().fail(refused());
    assert_eq!(f.saved()["disabled"], false, "the save failed");
    assert!(f.current().suspended());
    assert!(select(&f.store, "antigravity").is_none());
    drop(blocked);
    f.reload();
    assert!(f.current().suspended(), "a reload of the unchanged document");
    f.save(&document("2", false));
    assert!(!f.current().disabled, "a new login");
}

/// The save of another change holds the credential's write lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_suspended_login_is_out_of_use_while_a_write_waits() {
    let f = Fixture::new();
    let lease = select(&f.store, "antigravity").unwrap();
    let used = lease.credential().clone();
    let (entered, release) = stall_next_write(&f.cfg.auth_dir.join("a.json"));
    let writer = std::thread::spawn({
        let (store, revision) = (f.store.clone(), used.revision);
        move || {
            let mut patch = MetadataPatch::default();
            patch.set.insert("note".into(), "n".into());
            store.apply_patch("a.json", revision, &patch).map(drop)
        }
    });
    entered.recv_timeout(BOUND).unwrap();
    lease.fail(refused());
    assert!(!f.current().disabled, "the write lock is held");
    assert!(select(&f.store, "antigravity").is_none());
    assert!(!f.store.can_dispatch(&used));
    release.send(()).unwrap();
    writer.join().unwrap().unwrap();
    let deadline = std::time::Instant::now() + BOUND;
    while f.saved()["disabled"] != true {
        assert!(std::time::Instant::now() < deadline, "{}", f.saved());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(f.current().suspended());
    assert_eq!(f.saved()["note"], "n");
}

#[derive(Default)]
struct Kept(Mutex<Vec<ck_utils::cooldown::Record>>);

impl ck_utils::cooldown::Backend for Kept {
    fn load(&self) -> Result<Vec<ck_utils::cooldown::Record>, String> {
        Ok(Vec::new())
    }

    fn save(&self, records: Vec<ck_utils::cooldown::Record>, _: std::time::SystemTime) -> Result<(), String> {
        *self.0.lock().unwrap() = records;
        Ok(())
    }
}

#[test]
fn every_other_403_keeps_its_thirty_minutes() {
    for (from, to) in [
        ("PERMISSION_DENIED", "FAILED_PRECONDITION"),
        ("TOS_VIOLATION", "SERVICE_DISABLED"),
        ("google.rpc.ErrorInfo", "google.rpc.Help"),
    ] {
        let f = Fixture::new();
        let kept = Arc::new(Kept::default());
        f.store.set_cooldown_backend(kept.clone());
        f.store.configure_cooldown_store(Some(f.dir.clone()));
        select_model(&f.store, "antigravity", "m1", &[])
            .unwrap()
            .fail(ExecError::local(403, FailureScope::Credential, SUSPENDED.replace(from, to)).from_upstream());
        f.store.flush_cooldowns();
        assert!(!f.current().disabled, "{to}");
        let records = kept.0.lock().unwrap();
        let until = records[0].next_retry_after.unwrap();
        let left = until.duration_since(std::time::SystemTime::now()).unwrap().as_secs();
        assert!((1700..=1800).contains(&left), "{to}: {left}");
    }
}

/// The same answer about another provider's credential, or one the server made up itself.
#[test]
fn only_an_antigravity_answer_suspends() {
    let store = test_store(vec![cred("c.json", "gemini", false)]);
    select(&store, "gemini").unwrap().fail(refused());
    assert!(!store.get("c.json").unwrap().disabled);
    let f = Fixture::new();
    select(&f.store, "antigravity")
        .unwrap()
        .fail(ExecError::local(403, FailureScope::Credential, SUSPENDED));
    assert!(!f.current().disabled);
}
