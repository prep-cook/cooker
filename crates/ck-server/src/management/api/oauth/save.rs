//! Saving a finished sign-in's credential and settling its session.

use ck_config::gostr::GoStr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use ck_provider::login_store::LoginSave;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::Management;
use crate::store::config_store;

/// How a login ended, for the session (Go's `SetOAuthSessionError` texts).
pub(super) enum Outcome {
    /// With the save's token, so shutdown also waits for [`settle`] to publish it.
    Saved(TaskTrackerToken),
    /// The session stopped being pending: nothing is saved or reported.
    Cancelled,
    Failed(String),
}

/// Saves through `write` only while the session is still pending (Go
/// `guardOAuthSessionPendingForSave`), then resyncs credentials.
struct PrivateLoginRender(PathBuf);
impl PrivateLoginRender {
    fn new() -> anyhow::Result<Self> {
        let path = std::env::temp_dir().join(format!("cooker-login-render-{}", uuid::Uuid::new_v4()));
        let create = std::fs::DirBuilder::new();
        #[cfg(unix)]
        let mut create = create;
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.create(&path)?;
        Ok(Self(path))
    }
}
impl Drop for PrivateLoginRender {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A deterministic refusal cannot be repaired by retrying local I/O.
#[derive(Debug)]
pub(crate) struct LoginRejected;
impl std::fmt::Display for LoginRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("login result is no longer admissible")
    }
}
impl std::error::Error for LoginRejected {}

// ponytail: legacy writers expose strings, not typed effects. Keep opaque
// failures retryable; migrate this boundary when adding another validation code.
pub(crate) fn login_render_error(error: String) -> anyhow::Error {
    if error.starts_with("auth filestore: invalid metadata weight:")
        || matches!(
            error.as_str(),
            "invalid credential email filename"
                | "claude token storage missing account information"
                | "codex token storage missing account information"
                | "meta token storage missing access token"
        )
    {
        anyhow::Error::new(LoginRejected)
    } else {
        anyhow::Error::msg(error)
    }
}

type LoginRenderer =
    dyn Fn(&crate::store::config_store::State) -> anyhow::Result<Vec<(PathBuf, Option<Vec<u8>>)>> + Send + Sync;

/// The returned provider value stays captured here until complete bytes reach the
/// pending candidate. Cache repair and legacy merge failures can then be retried
/// without exchanging another grant.
pub(crate) struct HeldLogin {
    backend: std::sync::Weak<crate::store::credential_store::CredentialDb>,
    // Issued while pending; UI expiry/cancellation cannot un-consume the result.
    _session: Arc<()>,
    pub(crate) provider: String,
    render: Box<LoginRenderer>,
    destinations: Arc<Mutex<std::collections::BTreeMap<String, [u8; 32]>>>,
    rejected: Box<dyn Fn() + Send + Sync>,
}
impl HeldLogin {
    pub(crate) fn finish(
        &self,
        current: &crate::store::config_store::State,
        pending: &mut Option<crate::store::config_store::Pending>,
    ) -> anyhow::Result<()> {
        let backend = self
            .backend
            .upgrade()
            .ok_or_else(|| anyhow::Error::new(LoginRejected))?;
        let documents = (self.render)(current)?;
        backend.retain_login(documents, pending)
    }

    pub(crate) fn reject(&self, current: &config_store::State, store: &config_store::ConfigStore) {
        store.reject_login_sources(
            current,
            &self.destinations.lock().unwrap_or_else(PoisonError::into_inner),
        );
        (self.rejected)();
    }
}

pub(super) async fn save_if_pending<T: Clone + Send + Sync + 'static>(
    state: &Arc<Management>,
    sid: &str,
    provider: &str,
    value: T,
    write: impl Fn(PathBuf, T, LoginSave) -> Result<PathBuf, String> + Send + Sync + 'static,
    save_error: &str,
) -> Outcome {
    // From here the held result may be stored even where this save fails.
    let claimed = state.oauth.claim_commit(sid, |s| s.provider.go_eq_fold(provider));
    let Some((session, saving)) = claimed else {
        return Outcome::Cancelled;
    };
    let backend = state.rt.store().credential_backend();
    let expected = Arc::new(Mutex::new(None));
    let db = Arc::downgrade(&backend);
    let owner = Arc::downgrade(state);
    let destinations = Arc::new(Mutex::new(std::collections::BTreeMap::new()));
    let resolved = destinations.clone();
    let rejected = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let rejection = rejected.clone();
    let sid = sid.to_owned();
    let save_error = save_error.to_owned();
    let failure = save_error.clone();
    let reporter = owner.clone();
    let held = HeldLogin {
        backend: db.clone(),
        _session: session,
        provider: provider.to_owned(),
        destinations,
        rejected: Box::new(move || {
            rejection.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(owner) = reporter.upgrade() {
                owner.oauth.set_error(&sid, &failure);
            }
        }),
        render: Box::new(move |current| {
            let output = Arc::new(Mutex::new(None));
            let result = output.clone();
            let render_error = Arc::new(Mutex::new(None));
            let captured_error = render_error.clone();
            let resolved = resolved.clone();
            let db = db.clone();
            let expected = expected.clone();
            let current = current.clone();
            {
                let mut captured = expected.lock().unwrap_or_else(PoisonError::into_inner);
                if captured.is_none() {
                    *captured = Some(
                        db.upgrade()
                            .ok_or_else(|| anyhow::Error::new(LoginRejected))?
                            .login_sources(&current)?,
                    );
                }
            }
            let render_dir = PrivateLoginRender::new()?;
            db.upgrade()
                .ok_or_else(|| anyhow::Error::new(LoginRejected))?
                .hydrate_login_render(&current, &render_dir.0)?;
            let save: LoginSave = Arc::new(move |paths, write| {
                let db = db.upgrade().ok_or("login owner stopped")?;
                let documents = db
                    .render_login(
                        &current,
                        paths,
                        &mut expected.lock().unwrap_or_else(PoisonError::into_inner),
                        &mut resolved.lock().unwrap_or_else(PoisonError::into_inner),
                        write,
                    )
                    .map_err(|error| {
                        let message = format!("{error:#}");
                        *captured_error.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                        message
                    })?;
                *result.lock().unwrap_or_else(PoisonError::into_inner) = Some(documents);
                Ok(())
            });
            assert!(!owner.upgrade().is_some_and(|s| s.login_panic), "injected login panic");
            if let Err(error) = write(render_dir.0.clone(), value.clone(), save) {
                return Err(render_error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take()
                    .unwrap_or_else(|| login_render_error(error)));
            }
            let documents = output
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
                .ok_or_else(|| anyhow::Error::new(LoginRejected))?;
            Ok(documents)
        }),
    };
    // Transfer ownership before locks, hydration or provider merge/write effects.
    state.config_store().hold_login(held);
    let saved = async {
        let (worker, admitted) = (state.clone(), backend.clone());
        let admission = save_blocking(state, move || {
            let admission = {
                let _disk = worker.disk.lock().unwrap_or_else(PoisonError::into_inner);
                admitted.admit_work()
            };
            anyhow::ensure!(!rejected.load(std::sync::atomic::Ordering::SeqCst), LoginRejected);
            Ok(admission)
        })
        .await?;
        // The result committed at admission, so the cache repair never gives up on a busy
        // document: it waits for that lock alone, off `disk` and the store, so the refresh
        // holding it can commit, then repairs again. Shutdown stops the wait; the stored
        // credential stays, and `CredentialDb::initialize` restores every cache file at
        // the next start.
        loop {
            let (worker, repairing) = (state.clone(), backend.clone());
            let busy = save_blocking(state, move || {
                let _disk = worker.disk.lock().unwrap_or_else(PoisonError::into_inner);
                repairing.repair_cache()
            })
            .await?;
            let Some(busy) = busy else { break };
            #[cfg(test)]
            crate::testing::installation_effects::run(
                &busy,
                crate::testing::installation_effects::Stage::LoginRepairBusy,
            )?;
            tokio::select! {
                biased;
                _ = state.stopping.cancelled() => break,
                lock = state.rt.lock_codex_file(&busy) => {
                    let lock = lock.map_err(anyhow::Error::msg)?;
                    ck_provider::codex_siwc_bind::unlock(&lock).map_err(anyhow::Error::msg)?;
                }
            }
        }
        admission?;
        state.credential_changes.notify_one();
        Ok::<_, anyhow::Error>(())
    };
    match saved.await {
        Ok(()) => Outcome::Saved(saving),
        Err(_) => Outcome::Failed(save_error.to_owned()),
    }
}

/// Runs one step of a login save on the blocking pool, where `disk` may be taken.
async fn save_blocking<T: Send + 'static>(
    state: &Management,
    step: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    match state.work.clone().spawn_blocking(step).await {
        Ok(result) => result,
        Err(e) => {
            resume_panic(e);
            Err(anyhow::anyhow!("login save task cancelled"))
        }
    }
}

/// A blocking save task that did not finish: its panic goes on to the worker's panic
/// catch ([`panicked`]); a cancelled task returns, for the caller's save failure.
fn resume_panic(e: tokio::task::JoinError) {
    if let Ok(panic) = e.try_into_panic() {
        std::panic::resume_unwind(panic);
    }
}

pub(super) async fn settle(state: &Arc<Management>, sid: &str, outcome: Outcome) {
    match outcome {
        Outcome::Saved(_saving) => {
            // `disk` can be held by a save that waits on the store's async I/O, so it is
            // never taken on a runtime worker.
            let worker = state.clone();
            let published = state
                .work
                .clone()
                .spawn_blocking(move || {
                    let _guard = worker.disk.lock().unwrap_or_else(PoisonError::into_inner);
                    worker.publish((*worker.rt.config()).clone(), None);
                })
                .await;
            if let Err(e) = published {
                resume_panic(e);
                return fail_session(state, sid, "Failed to save authentication tokens");
            }
            state.oauth.complete(sid);
        }
        Outcome::Cancelled => {}
        Outcome::Failed(message) => return fail_session(state, sid, &message),
    }
    if let Some(settled) = &state.login_settled {
        let _ = settled.send(sid.to_owned());
    }
}

/// [`settle`] for a failed login, which publishes nothing.
pub(super) fn fail_session(state: &Management, sid: &str, message: &str) {
    state.oauth.set_error(sid, message);
    if let Some(settled) = &state.login_settled {
        let _ = settled.send(sid.to_owned());
    }
}

pub(super) fn save_xai_login(
    dir: &std::path::Path,
    record: ck_provider::xai_auth::LoginRecord,
) -> Result<PathBuf, String> {
    let path = dir.join(&record.file_name);
    let existing = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let document = ck_provider::xai_auth::saved_document(record.metadata, existing.as_deref())?;
    let text = ck_provider::json::GoValue::Object(document).encode_indented();
    std::fs::create_dir_all(dir)
        .and_then(|()| super::auth_files::write_file(&path, &text))
        .map_err(|e| e.to_string())?;
    Ok(path)
}
