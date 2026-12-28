//! Reconciles canonical credentials after explicit owner notifications.
//!
//! Configuration views arrive directly from accepted service commands. This task
//! has no timer, filesystem watcher or published-snapshot discovery path.
//!
//! Credential working files are caches for provider APIs that require paths. They are
//! restored and written under the database's write lock; hand edits are not supported
//! or observed. Scans read SQLite source documents; publication under
//! `Management::disk` keeps incomplete documents and rejects scans made stale by a
//! concurrent credential save.
use ck_provider::credential::{Credential, Source};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

use crate::management::api::Management;

/// Owns notification admission and its current blocking reconciliation.
pub struct Notifications {
    stop: tokio_util::sync::CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}
impl Notifications {
    pub fn cancellation_token(&self) -> tokio_util::sync::CancellationToken {
        self.stop.clone()
    }
    pub fn stop(&self) {
        self.stop.cancel();
    }
    pub async fn shutdown(mut self) -> Result<(), tokio::task::JoinError> {
        self.stop.cancel();
        self.task.take().expect("notification task already joined").await
    }
}
impl Drop for Notifications {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub fn start(state: &Arc<Management>) -> Notifications {
    let credential_changes = state.credential_changes.clone();
    let state = Arc::downgrade(state);
    let stop = tokio_util::sync::CancellationToken::new();
    let cancelled = stop.clone();
    let task = tokio::spawn(async move {
        // Load once at startup, then after every credential change notification.
        let mut first = true;
        loop {
            if !std::mem::take(&mut first) {
                tokio::select! {
                    biased;
                    () = cancelled.cancelled() => return,
                    () = credential_changes.notified() => {},
                };
            }
            if cancelled.is_cancelled() {
                return;
            }
            let Some(state) = state.upgrade() else { return };
            let reloaded = tokio::task::spawn_blocking(move || {
                if let Err(error) = reload(&state) {
                    tracing::error!("credential reconciliation: the stored config was not accepted: {error}");
                }
            })
            .await;
            if let Err(error) = reloaded {
                tracing::error!("credential reconciliation failed unexpectedly: {error}");
            }
        }
    });
    Notifications { stop, task: Some(task) }
}

/// Why [`reload`] did not accept the stored config.
#[derive(Debug)]
pub struct ReloadError(pub crate::store::config_store::Fault);

impl std::fmt::Display for ReloadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for ReloadError {}

/// Blocking reconciliation of the credential documents under the running config, shared
/// with deterministic tests. A stored config that is not accepted is reported after the
/// credentials have reconciled.
pub fn reload(state: &Management) -> Result<(), ReloadError> {
    let _guard = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
    let (mut config, error) = match state.checked_runtime_config() {
        Ok(config) => (config, None),
        Err(fault) => ((*state.rt.config()).clone(), Some(ReloadError(fault))),
    };
    state.lock_auth_dir(&mut config);
    let mut scan = state.scan_credentials(&config);
    keep_incomplete(state, &mut scan.credentials, &scan.incomplete);
    state.reconcile_credentials(Some(scan));
    match error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Keep the last good credentials for source documents this scan found incomplete.
/// Use the scan's own result: another save may have completed the document since.
fn keep_incomplete(state: &Management, files: &mut Vec<Credential>, incomplete: &HashSet<PathBuf>) {
    for existing in state.rt.store().snapshot() {
        if let Source::File(path) = &existing.source
            && incomplete.contains(path)
            && !files.iter().any(|c| c.id == existing.id)
        {
            files.push(Credential::clone(&existing));
        }
    }
}

#[cfg(test)]
mod tests;
