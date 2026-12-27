//! v8 Sign in with ChatGPT binding (Go v8.0.35 `d50a1995`, `ae3ee3be`:
//! internal/api/handlers/management/oauth_siwc.go, oauth_siwc_mutations.go and
//! sdk/cliproxy/auth/codex_siwc_bind.go). A binding adds the `siwc` token partition and
//! `use_siwc` to an existing file-backed Codex OAuth credential. The session owns the
//! target, PKCE verifier, device ID and redirect; a callback only supplies the code and
//! the issued client ID, through the API's callback alone.

use ck_config::gostr::GoStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ck_provider::codex_siwc::{self, REDIRECT_URI};
use ck_provider::credential::Credential;
use serde_json::{Map, Value};

use super::admin::{AdminError, blocking};
use super::auth_files::{auth_kind, file_name, path_of, runtime_only};
use super::oauth::{CallbackRequest, Refused};
use super::v0::sign_ins::StartedSignIn;
use super::{Management, auth_files, oauth};

mod callback;
mod commit;
mod paths;

pub(super) use callback::callback;
pub(super) use paths::same_path;

/// Go `siwcBindTTL`.
const TTL: Duration = Duration::from_secs(5 * 60);

/// Go `siwcBindSession`, minus what the session store already tracks.
pub(crate) struct Flow {
    pub(super) target_id: String,
    /// The credential file, symlinks resolved, as checked at start.
    pub(super) path: PathBuf,
    device_id: String,
    /// The file's `account_id` at start: a binding never lands on another account.
    account: Option<String>,
    verifier: String,
    deadline: Instant,
    exchange: Mutex<Option<tokio::task::AbortHandle>>,
}

#[cfg(test)]
impl Flow {
    /// A binding of `target_id` that never exchanges, for session-store tests.
    pub(super) fn idle(target_id: &str) -> Arc<Self> {
        Arc::new(Self {
            target_id: target_id.into(),
            path: PathBuf::new(),
            device_id: String::new(),
            account: None,
            verifier: String::new(),
            deadline: Instant::now() + TTL,
            exchange: Mutex::default(),
        })
    }
}

impl Flow {
    /// Stops an in-flight token exchange. A commit already running finishes; it
    /// re-checks the session before writing.
    pub(super) fn cancel(&self) {
        if let Some(task) = self.exchange.lock().unwrap_or_else(PoisonError::into_inner).take() {
            task.abort();
        }
    }
}

fn non_empty(meta: &Map<String, Value>, key: &str) -> bool {
    meta.get(key)
        .and_then(Value::as_str)
        .is_some_and(|v| !v.trim().is_empty())
}

fn has_outer(meta: &Map<String, Value>) -> bool {
    non_empty(meta, "access_token") && non_empty(meta, "refresh_token")
}

/// Go `siwcBindEligible`.
pub(super) fn eligible(c: &Credential) -> bool {
    c.provider.eq_ignore_ascii_case("codex")
        && path_of(c).is_some()
        && !runtime_only(c)
        && auth_kind(c) == Some("oauth")
        && has_outer(&c.metadata)
}

/// Go `resolveSIWCBindFile`: the credential's real path inside `auth-dir` and its
/// current content. The file itself must not be a symlink; the folder may be.
fn resolve(state: &Management, path: &Path) -> Option<(PathBuf, Map<String, Value>)> {
    state.rt.store().credential_backend().restore(path).ok()?;
    resolve_working_file(state, path)
}

/// Checks identity without ordinary recovery admission; a completed binding re-reads
/// the canonical pending document under its own grant command before deriving bytes.
fn resolve_working_file(state: &Management, path: &Path) -> Option<(PathBuf, Map<String, Value>)> {
    let dir = std::fs::canonicalize(&state.rt.config().auth_dir).ok()?;
    if !std::fs::symlink_metadata(path).ok()?.file_type().is_file() {
        return None;
    }
    let real = std::fs::canonicalize(path).ok()?;
    if real.strip_prefix(&dir).ok()?.as_os_str().is_empty() || !std::fs::metadata(&real).ok()?.is_file() {
        return None;
    }
    let meta: Map<String, Value> = serde_json::from_slice(&std::fs::read(&real).ok()?).ok()?;
    let codex = meta
        .get("type")
        .and_then(Value::as_str)
        .is_some_and(|t| t.trim().eq_ignore_ascii_case("codex"));
    (codex && has_outer(&meta)).then_some((real, meta))
}

/// Go `StartSIWCBind`: starts a binding of the credential `name`, its id or its file name.
pub(super) async fn bind(state: Arc<Management>, name: String) -> Result<StartedSignIn, AdminError> {
    // Go holds its commit gate from the lookup through registration: an upload or
    // delete lands before (and is the target) or after (and fails the binding).
    blocking(state, move |state| {
        let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
        start(state, name.trim())
    })
    .await
}

/// [`bind`] after the request is read; callers hold `disk`.
fn start(state: &Management, name: &str) -> Result<StartedSignIn, AdminError> {
    if state.rt.store().credential_backend().admit_work().is_err() {
        return Err(oauth::recovery_required(state));
    }
    let all = state.rt.store().snapshot();
    let target = all
        .iter()
        .find(|c| c.id == name)
        .or_else(|| all.iter().find(|c| file_name(c).as_deref() == Some(name)))
        .ok_or_else(|| AdminError::new(state, 404, "not_found", "no credential has this id or file name"))?;
    let unfit = |message| AdminError::new(state, 400, "invalid_credential", message);
    if !eligible(target) {
        return Err(unfit("SIWC binding requires a file-backed Codex OAuth credential"));
    }
    let (path, meta) = path_of(target)
        .and_then(|p| resolve(state, p))
        .ok_or_else(|| unfit("SIWC binding target is unavailable or invalid"))?;
    // Rebinding keeps a valid device ID.
    let device_id = meta
        .get("siwc")
        .and_then(|s| s.get("device_id"))
        .and_then(Value::as_str)
        .filter(|id| codex_siwc::is_valid_uuid(id))
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), |id| id.trim().go_lower());
    let (Ok((verifier, challenge)), Ok(sid), Ok(nonce)) = (
        ck_provider::oauth::pkce(),
        codex_siwc::random_base64url(),
        codex_siwc::random_base64url(),
    ) else {
        return Err(oauth::start_failed(state, "failed to initialize SIWC authorization"));
    };
    let identifier = codex_siwc::identifier(&state.rt.config());
    let url = codex_siwc::authorize_url(&sid, &nonce, &device_id, REDIRECT_URI, &challenge, &identifier)
        .map_err(|_| oauth::start_failed(state, "failed to generate SIWC authorization URL"))?;
    let flow = Arc::new(Flow {
        target_id: target.id.clone(),
        path,
        device_id,
        account: meta
            .get("account_id")
            .and_then(Value::as_str)
            .filter(|a| !a.is_empty())
            .map(str::to_owned),
        verifier,
        deadline: Instant::now() + TTL,
        exchange: Mutex::default(),
    });
    let id = state.oauth.register_siwc(&sid, flow, TTL).ok_or_else(|| {
        let detail = "a SIWC binding is already pending for this credential";
        AdminError::new(state, 409, "sign_in_pending", detail)
    })?;
    let mut started = StartedSignIn::new(id, "codex", "siwc_bind", url);
    started.expires_in = Some(TTL.as_secs() as i64);
    Ok(started)
}

/// Go's v8 credential-list summary for Codex: support, the toggle, whether a SIWC
/// token set is stored (not whether it works) and its expiry. Never a token.
pub(super) fn summary(c: &Credential, entry: &mut std::collections::BTreeMap<&'static str, Value>) {
    if !c.provider.trim().eq_ignore_ascii_case("codex") {
        return;
    }
    entry.insert("siwc_bind_supported", eligible(c).into());
    // Go `IsCodexUseSIWC`: a true attribute wins, else the file's flag.
    let flag = |v: &Value| match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => super::auth_files::go_parse_bool(s.trim()),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0),
        _ => None,
    };
    let use_siwc = c
        .attributes
        .get("use_siwc")
        .and_then(|a| super::auth_files::go_parse_bool(a.trim()))
        .filter(|b| *b)
        .or_else(|| c.metadata.get("use_siwc").and_then(flag))
        .unwrap_or(false);
    entry.insert("use_siwc", use_siwc.into());
    let section = c.metadata.get("siwc").and_then(Value::as_object);
    let bound = section
        .is_some_and(|s| non_empty(s, "access_token") && non_empty(s, "refresh_token") && non_empty(s, "client_id"));
    entry.insert("siwc_bound", bound.into());
    if let Some(expiry) = section
        .filter(|s| !s.is_empty())
        .and_then(super::auth_files::siwc_expiry)
    {
        let utc: chrono::DateTime<chrono::Utc> = expiry.into();
        entry.insert(
            "siwc_expires_at",
            utc.to_rfc3339_opts(chrono::SecondsFormat::Secs, true).into(),
        );
    }
}

#[cfg(test)]
#[path = "siwc_shutdown_tests.rs"]
mod shutdown_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Go `StartSIWCBind` holds its commit gate from the lookup through registration: a
    /// bind waiting on `disk` has read nothing yet, so a replacement made under the lock
    /// (what a v8 upload does) is the target it registers, never the file it replaced.
    #[tokio::test]
    async fn a_bind_reads_its_target_only_under_the_disk_lock() {
        let (dir, file, state) = fixture(None);
        // A writer holds `disk` until told to replace the target and publish it.
        let (locked_tx, locked) = tokio::sync::oneshot::channel();
        let (go, go_rx) = std::sync::mpsc::channel::<()>();
        let writer = tokio::task::spawn_blocking({
            let (state, file, new) = (state.clone(), file.clone(), codex_file("new"));
            move || {
                let _held = state.disk.lock().unwrap();
                locked_tx.send(()).unwrap();
                go_rx.recv().unwrap();
                state
                    .rt
                    .store()
                    .credential_backend()
                    .save(&file, new.as_bytes())
                    .unwrap();
                state.publish((*state.rt.config()).clone(), None);
            }
        });
        locked.await.unwrap();
        let started = tokio::spawn(bind(state.clone(), "codex.json".into()));
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !started.is_finished(),
            "the bind waits for disk before reading its target"
        );
        go.send(()).unwrap();
        writer.await.unwrap();
        let sid = started_state(&state, started.await.unwrap());
        assert_eq!(state.oauth.siwc(&sid).unwrap().account.as_deref(), Some("new"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    pub(super) fn codex_file(account: &str) -> String {
        format!(r#"{{"type":"codex","account_id":"{account}","access_token":"a","refresh_token":"r"}}"#)
    }

    /// A token whose claims name `account`, as a sign-in's ID token does.
    pub(super) fn account_jwt(account: &str) -> String {
        use base64::Engine;
        let claims = format!(r#"{{"https://api.openai.com/auth":{{"chatgpt_account_id":"{account}"}}}}"#);
        format!(
            "e30.{}.sig",
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
        )
    }

    /// The state of a started binding, which its answer holds only inside the address.
    pub(super) fn started_state(state: &Management, started: Result<StartedSignIn, AdminError>) -> String {
        let Ok(started) = started else {
            panic!("the binding starts")
        };
        state.oauth.state_of(&started.id).unwrap()
    }

    /// A private auth dir holding `codex.json` for account "old".
    pub(super) fn fixture(login_base: Option<String>) -> (PathBuf, PathBuf, Arc<Management>) {
        let dir = std::env::temp_dir().join(format!("cooker-siwc-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("codex.json");
        std::fs::write(&file, codex_file("old")).unwrap();
        let store = Arc::new(crate::store::config_store::ConfigStore::memory_with(""));
        let mut cfg = store.load().unwrap().config;
        cfg.auth_dir = dir.clone();
        let rt = crate::testing::management_runtime(
            cfg.clone(),
            ck_provider::credentials::from_auth_dir(&cfg),
            ck_provider::executors::Executors {
                claude: ck_provider::claude::ClaudeExecutor::new("http://127.0.0.1:9").unwrap(),
                codex: Default::default(),
                devices: Default::default(),
                openai: Default::default(),
                google: Default::default(),
            },
        );
        std::fs::remove_dir_all(dir).unwrap();
        let dir = rt.config().auth_dir.clone();
        let file = dir.join("codex.json");
        let options = crate::management::api::Options {
            login_base,
            ..Default::default()
        };
        (dir, file, Management::with_options(rt, store, options))
    }
}
