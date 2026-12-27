//! Codex file transactions keep grants and the document lock owned through admission.

use std::time::Duration;

use super::super::codex_patched;
use super::*;

/// Go `CodexExecutor.Refresh` for credential `current`, whose file is `path`, as one
/// transaction: the file's credential lock (`<file>.lock`, shared with Go and
/// `--siwc-bind`) is taken, the file read under it, the grants sent from the tokens it
/// holds ([`ck_provider::codex_refresh::Refresher::refresh_locked`]), their result written
/// onto the file as read again under the same lock when a grant was attempted
/// ([`codex_patched`]), and then admitted to the store, which writes the file again,
/// or discarded ([`CredentialStore::admit_codex_refresh`]), before the lock is released. A spawned
/// task owns it all, the preparation lock (`guard`) included: a cancelled caller cannot
/// release the lock while a grant is in flight and leave its new tokens unwritten.
#[allow(clippy::too_many_arguments)]
pub(super) async fn refresh_codex_file(
    refreshes: &CodexRefreshes,
    store: Arc<CredentialStore>,
    refresher: ck_provider::codex_refresh::Refresher,
    guard: tokio::sync::OwnedMutexGuard<()>,
    current: Arc<Credential>,
    registered: Registered,
    view: Arc<Credential>,
    path: std::path::PathBuf,
    mode: ck_provider::codex_refresh::RefreshMode,
    refused: Option<Arc<Credential>>,
    queued: Option<(QueuedRefresh, Arc<Config>)>,
) -> Result<RefreshAdmission, ExecError> {
    let local = |e: String| ExecError::local(500, FailureScope::Request, format!("codex executor: {e}"));
    let shutdown = refreshes.shutdown.clone();
    let admission = refreshes.admission_closed.clone();
    let work = refreshes.tasks.clone();
    let transaction = refreshes.tasks.spawn(async move {
        let _guard = guard;
        let (lock, disk) = if let Some((queued, cfg)) = queued {
            let lock = wait_codex_lock(&path, &shutdown).await.map_err(local)?;
            let (lock, disk, (memory, found)) = work
                .spawn_blocking({
                    let (store, path, current) = (store.clone(), path.clone(), current.clone());
                    move || {
                        let bytes = read_codex_document(&path, &store.credential_backend()).map_err(local)?;
                        let disk = decode_codex_document(&path, &bytes).map_err(local)?;
                        let adopted = store
                            .adopt_refresh_document(&current, registered, &cfg, &path, bytes)
                            .map_err(|e| local(format!("reading canonical credential: {e:?}")))?;
                        Ok::<_, ExecError>((lock, disk, adopted))
                    }
                })
                .await
                .map_err(|e| local(e.to_string()))??;
            if admission.is_cancelled() {
                return Err(stale_refresh_reservation());
            }
            validate_queued_identity(&store, &current.id, queued, &memory, found)?;
            (lock, disk)
        } else {
            read_locked_codex_file(&path, &shutdown, store.credential_backend())
                .await
                .map_err(local)?
        };
        // Recorded while the preparation lock is held ([`Runtime::prepare_credential_with`]).
        let patch = refresher.refresh_locked(&view, &disk, mode).await.inspect_err(|e| {
            // A due refresh fails only when the access token has expired too.
            let expired = (mode == ck_provider::codex_refresh::RefreshMode::Due).then_some(&view);
            if let Some(refused) = refused.as_ref().or(expired) {
                store.reject_refused(refused, registered.registration, e);
            }
        })?;
        if patch.is_empty() {
            return Ok(RefreshAdmission::Committed(current, None));
        }
        work.spawn_blocking(move || {
            let _lock = lock;
            save_and_admit(&store, &current, registered, &path, &patch)
        })
        .await
        .map_err(|e| PatchError::Io(e.to_string()))
        .and_then(|r| r)
        .map_err(|e| {
            ExecError::local(
                500,
                FailureScope::Request,
                format!("committing prepared credential: {e:?}"),
            )
        })
    });
    transaction.await.map_err(|e| local(e.to_string()))?
}

fn save_and_admit(
    store: &CredentialStore,
    current: &Credential,
    registered: Registered,
    path: &Path,
    patch: &ck_provider::codex_refresh::RefreshPatch,
) -> Result<RefreshAdmission, PatchError> {
    // Go `refreshLocked` saves after a grant, whatever its manager then admits;
    // an adopt-only refresh reaches the document only when admitted.
    if patch.granted() {
        let command = store.granted_command()?;
        let bytes = command
            .read(path)
            .map_err(|e| PatchError::Io(e.to_string()))?
            .ok_or(PatchError::NotFound)?;
        let out = codex_patched(&bytes, patch, true)
            .ok_or_else(|| PatchError::Io(format!("invalid credential JSON in {} before write", path.display())))?;
        store.save_document(&mut Some(command), path, &out)?;
    }
    store.admit_codex_refresh(current, registered, patch)
}

const LOCK_WAIT_STOPPED: &str = "shutting down while waiting for the credential lock";

/// The longest pause between two attempts at a Codex credential lock.
const LOCK_POLL_CEILING: Duration = Duration::from_millis(100);

/// The credential lock of the Codex file at `path` (Go's blocking `flock`), waited for
/// without holding a thread; the wait gives up at `shutdown`.
pub(super) async fn wait_codex_lock(
    path: &Path,
    shutdown: &tokio_util::sync::CancellationToken,
) -> Result<std::fs::File, String> {
    let stopped = || LOCK_WAIT_STOPPED.to_owned();
    if shutdown.is_cancelled() {
        return Err(stopped());
    }
    let lock = ck_provider::codex_siwc_bind::open_lock_file(path)?;
    // ponytail: polled, not a blocking wait, so shutdown can stop it; up to 100 ms later
    // than Go's blocking flock once the holder releases. Upgrade: a lock wait on a
    // blocking thread that a signal interrupts.
    let mut delay = Duration::from_millis(5);
    loop {
        // Before every attempt: a shutdown during the sleep wins over a lock freed then.
        if shutdown.is_cancelled() {
            return Err(stopped());
        }
        if ck_provider::codex_siwc_bind::try_lock(&lock)? {
            return Ok(lock);
        }
        #[cfg(test)]
        if delay == Duration::from_millis(5) {
            LOCK_ATTEMPTS.send_modify(|paths| {
                paths.insert(path.to_owned());
            });
        }
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Err(stopped()),
            _ = tokio::time::sleep(delay) => {}
        }
        delay = (delay * 2).min(LOCK_POLL_CEILING);
    }
}

/// A held credential lock and the file read under it.
type LockedFile = (std::fs::File, Map<String, Value>);

/// Go `refreshLocked`'s read: the Codex credential file under its lock, which the
/// returned file holds. A file that is gone, or that is not a non-empty JSON object,
/// fails before anything refreshes. The wait for the lock gives up at `shutdown`.
pub(crate) async fn read_locked_codex_file(
    path: &Path,
    shutdown: &tokio_util::sync::CancellationToken,
    backend: Arc<crate::store::credential_store::CredentialDb>,
) -> Result<LockedFile, String> {
    let lock = wait_codex_lock(path, shutdown).await?;
    #[cfg(test)]
    crate::testing::installation_effects::run(path, crate::testing::installation_effects::Stage::CredentialReadLocked)
        .map_err(|e| e.to_string())?;
    let data = read_codex_document(path, &backend)?;
    decode_codex_document(path, &data).map(|disk| (lock, disk))
}

fn read_codex_document(path: &Path, backend: &crate::store::credential_store::CredentialDb) -> Result<Vec<u8>, String> {
    backend
        .restore(path)
        .map_err(|e| format!("restore credential file {}: {e}", path.display()))?;
    backend
        .read(path)
        .map_err(|e| format!("read credential document {}: {e}", path.display()))?
        .ok_or_else(|| format!("credential document {} not found", path.display()))
}

fn decode_codex_document(path: &Path, bytes: &[u8]) -> Result<Map<String, Value>, String> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(disk)) if !disk.is_empty() => Ok(disk),
        _ => Err(format!("invalid credential JSON in {}", path.display())),
    }
}

/// Paths where a refresh or management write found the credential lock held.
#[cfg(test)]
static LOCK_ATTEMPTS: std::sync::LazyLock<tokio::sync::watch::Sender<std::collections::HashSet<std::path::PathBuf>>> =
    std::sync::LazyLock::new(Default::default);

/// Waits until a refresh or management write finds the credential lock held.
#[cfg(test)]
pub(crate) async fn lock_waited(path: &Path) {
    let mut attempts = LOCK_ATTEMPTS.subscribe();
    tokio::time::timeout(Duration::from_secs(60), attempts.wait_for(|paths| paths.contains(path)))
        .await
        .expect("something waits for the credential lock")
        .unwrap();
}
