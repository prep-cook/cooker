//! The lock a Codex credential is saved under.
use crate::management::api::Management;
use crate::runtime::credential_store::PatchError;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The Codex credential lock a management write holds ([`with_codex_lock`]).
#[derive(Default)]
pub(in crate::management::api) struct CodexLock(Option<(PathBuf, std::fs::File)>);

impl CodexLock {
    /// Holds the credential lock of the Codex file at `path` without waiting for it:
    /// [`PatchError::LockBusy`] when another holder has it.
    fn holds(&self, path: &Path) -> bool {
        self.0.as_ref().is_some_and(|(held, _)| held == path)
    }

    pub(in crate::management::api) fn hold(&mut self, path: &Path) -> Result<(), PatchError> {
        if self.holds(path) {
            return Ok(());
        }
        self.0 = None;
        let file = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(PatchError::Io)?;
        if !ck_provider::codex_siwc_bind::try_lock(&file).map_err(PatchError::Io)? {
            return Err(PatchError::LockBusy(path.to_owned()));
        }
        self.0 = Some((path.to_owned(), file));
        Ok(())
    }
}

/// Runs `job` on a blocking thread, and again each time it stops at a Codex file whose
/// credential lock another holder has (`Err` with its path): the wait for that lock
/// happens here, off `disk` and the blocking pool, and the next run holds it. A refresh
/// holds the lock through its grants and never takes `disk`, so a write waiting for the
/// lock under `disk` would stall every config write, upload and watcher reload behind
/// it. `Err` here is a wait that failed: shutdown, or a lock file that cannot be opened.
pub(in crate::management::api) async fn with_codex_lock<T: Send + 'static>(
    state: &Arc<Management>,
    mut job: impl FnMut(&Management, &mut CodexLock) -> Result<T, PathBuf> + Send + 'static,
) -> Result<T, String> {
    let mut lock = CodexLock::default();
    // Bounded like the stale-record retries: a lock that keeps changing hands fails.
    for _ in 0..16 {
        let worker = state.clone();
        let (returned, out) = state
            .work
            .clone()
            .spawn_blocking(move || {
                let out = job(&worker, &mut lock);
                ((job, lock), out)
            })
            .await
            .map_err(|_| "internal error".to_owned())?;
        let path = match out {
            Ok(done) => return Ok(done),
            Err(path) => path,
        };
        job = returned.0;
        drop(returned.1);
        let file = state.rt.lock_codex_file(&path).await?;
        lock = CodexLock(Some((path, file)));
    }
    Err("the credential lock kept changing hands".into())
}

#[cfg(test)]
mod tests {
    use super::super::document::hash;
    use super::super::fields::patch;
    use super::super::fixtures::{management, on_disk};
    use super::super::upload::{Condition, Sent, upload};
    use axum::body::Bytes;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(60);

    /// Go `PersistCodexAuthFile`: a fields patch of a Codex file whose credential lock
    /// another process holds (its refresh) waits for it, then reads the rotated file and
    /// keeps its tokens beside the edit. It waits holding neither `disk` nor a blocking
    /// thread, so config writes, uploads and reloads go on meanwhile.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_codex_save_waits_for_the_credential_lock() {
        let (state, dir) = management(
            "codex-lock",
            &[(
                "codex.json",
                r#"{"type":"codex","access_token":"A","refresh_token":"rA","disabled":false}"#,
            )],
        );
        let path = dir.join("codex.json");
        let lock = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let refreshed = br#"{"type":"codex","access_token":"C","refresh_token":"rC","disabled":false}"#;
        // Named by its hash, so the save applies only to what the refresh below stores.
        let save = tokio::spawn({
            let state = state.clone();
            async move {
                patch(&state, "codex.json".into(), hash(refreshed), br#"{"priority":7}"#)
                    .await
                    .map(drop)
            }
        });
        crate::runtime::credential_store::refresh::lock_waited(&path).await;
        assert!(state.disk.try_lock().is_ok(), "the waiting save does not hold disk");
        assert!(!save.is_finished(), "the save waits for the lock");
        // The other process's refresh, under its lock.
        let db = state.rt.store().credential_backend();
        db.save(&path, refreshed).unwrap();
        drop(lock);
        let saved = tokio::time::timeout(WAIT, save)
            .await
            .expect("the save goes on once the lock is free")
            .unwrap();
        saved.unwrap();
        let disk = on_disk(&dir, "codex.json");
        assert_eq!(
            (&disk["access_token"], &disk["refresh_token"], &disk["priority"]),
            (&"C".into(), &"rC".into(), &7.into())
        );
        let late = patch(&state, "codex.json".into(), hash(&before), br#"{"priority":8}"#)
            .await
            .map(drop);
        assert_eq!(late.unwrap_err().status, 412);
        assert_eq!(on_disk(&dir, "codex.json"), disk);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Codex save waiting for a credential lock another process holds gives up at
    /// shutdown, so the exit does not wait on that process, and leaves the file alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_codex_save_stops_waiting_for_the_lock_at_shutdown() {
        let original = r#"{"type":"codex","access_token":"A","disabled":false}"#;
        let (state, dir) = management("codex-lock-stop", &[("codex.json", original)]);
        let path = dir.join("codex.json");
        let held = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
        let save = tokio::spawn({
            let (state, stored) = (state.clone(), hash(original.as_bytes()));
            async move {
                patch(&state, "codex.json".into(), stored, br#"{"disabled":true}"#)
                    .await
                    .map(drop)
            }
        });
        crate::runtime::credential_store::refresh::lock_waited(&path).await;
        state.rt.begin_credential_shutdown();
        state.rt.codex_refreshes.tasks.close();
        tokio::time::timeout(WAIT, state.rt.codex_refreshes.tasks.wait())
            .await
            .expect("credential work stops");
        let saved = tokio::time::timeout(WAIT, save)
            .await
            .expect("the save stops waiting")
            .unwrap()
            .unwrap_err();
        assert_eq!(saved.status, 500);
        assert!(
            saved
                .detail
                .contains("shutting down while waiting for the credential lock"),
            "{}",
            saved.detail
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert!(!state.rt.store().get("codex.json").unwrap().disabled);
        drop(held);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A Codex upload waits for the credential lock and then replaces the previous
    /// login.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_codex_upload_waits_for_the_credential_lock() {
        let (state, dir) = management("codex-upload-lock", &[]);
        let path = dir.join("up-codex.json");
        let held = ck_provider::codex_siwc_bind::lock_file(&path).unwrap();
        let sent = br#"{"type":"codex","access_token":"a1","refresh_token":"r1","priority":7}"#;
        let sent = Sent::Document("up-codex.json".into(), Bytes::from_static(sent));
        let refreshed = br#"{"type":"codex","access_token":"a2","refresh_token":"r2","priority":7}"#;
        let waiting = tokio::spawn({
            let state = state.clone();
            async move { upload(&state, sent, Condition::Replace(hash(refreshed))).await }
        });
        crate::runtime::credential_store::refresh::lock_waited(&path).await;
        assert!(state.disk.try_lock().is_ok(), "the waiting upload does not hold disk");
        assert!(!path.exists(), "the upload waits before writing its document");
        let db = state.rt.store().credential_backend();
        db.save(&path, refreshed).unwrap();
        drop(held);
        let stored = tokio::time::timeout(WAIT, waiting)
            .await
            .expect("the upload goes on once the lock is free")
            .unwrap();
        assert!(stored.is_ok());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            r#"{"access_token":"a1","disabled":false,"priority":7,"refresh_token":"r1","type":"codex"}"#
        );
        let stored = state.rt.store().get("up-codex.json").unwrap();
        assert_eq!(stored.str("refresh_token"), Some("r1"));
        assert!(dir.join("up-codex.json.lock").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
