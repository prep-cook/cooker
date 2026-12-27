//! Reconciles the credential documents and the config's own entries into the credential store.
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Mutex;
use std::sync::{Arc, PoisonError};

use ck_config::Config;
use ck_provider::credential::{Credential, Source};
use ck_provider::credentials;

use super::{Management, auth_files};
use crate::Runtime;

impl Management {
    /// Reconciles documents against the installed config without publishing a new policy.
    pub(crate) fn publish(&self, cfg: Config, files: Option<credentials::AuthScan>) {
        if !Runtime::accepts_config(&cfg) {
            return;
        }
        // A credential-only reload cannot republish entries synthesized from a config
        // that a concurrent management install has just replaced.
        let _commit = self.rt.config_commit.lock().unwrap_or_else(PoisonError::into_inner);
        let mut accepted = (*self.rt.config()).clone();
        self.lock_auth_dir(&mut accepted);
        // File scans depend only on the auth directory locked to this owner. Keep the
        // supplied scan's freshness hashes, but synthesize API keys from the accepted policy.
        self.reconcile(&accepted, files, None);
        self.rt.usage_queue().notify_usage_refresh();
    }

    /// Preparation under the writer gate, not the request's publication fence.
    pub(super) fn reconcile(
        &self,
        cfg: &Config,
        files: Option<credentials::AuthScan>,
        config: Option<(Arc<Config>, Arc<ck_provider::candidate::Rules>)>,
    ) {
        let mut scan = files.unwrap_or_else(|| self.scan_credentials(cfg));
        let claimed = self.revive_fallbacks(cfg, &mut scan);
        #[cfg(test)]
        {
            let mut hooks = BEFORE_RECONCILE.lock().unwrap();
            let hook = hooks
                .iter()
                .position(|(dir, _)| *dir == cfg.auth_dir)
                .map(|i| hooks.remove(i).1);
            drop(hooks);
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut all = scan.credentials;
        all.extend(credentials::from_config(cfg));
        let before: std::collections::HashMap<String, u64> = (self.rt.store().snapshot().iter())
            .map(|c| (c.id.clone(), c.revision))
            .collect();
        let rejected = self.rt.store().reconcile_publication(all, &scan.read, config);
        // A document of a type no executor serves stays stored and is listed as an
        // error; warn once when it appears or changes.
        for c in self.rt.store().snapshot().iter() {
            if matches!(c.source, Source::File(_))
                && !self.rt.executors.supports(&c.provider)
                // Signed in here, and listed as serving no model yet.
                && c.provider != ck_provider::copilot::PROVIDER
                && before.get(&c.id) != Some(&c.revision)
            {
                tracing::warn!(
                    credential = %c.id,
                    provider = %c.provider,
                    "{}: no executor serves it, so it is never selected",
                    auth_files::UNSUPPORTED_TYPE
                );
            }
        }
        // A synthesizer claimed the file but its credential was rejected as stale, so the
        // fallback stays live: keep tracking it, or the next reload would drop it.
        let rejected: std::collections::HashSet<_> = rejected.iter().map(|path| absolute(path)).collect();
        let kept: Vec<PathBuf> = claimed
            .into_iter()
            .filter(|path| rejected.contains(&absolute(path)))
            .collect();
        if !kept.is_empty() {
            self.fallbacks
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend(kept);
        }
    }

    /// Adds the fallback credential of each upload no synthesizer claims to `scan`, and returns
    /// the tracked files one now claims.
    fn revive_fallbacks(&self, cfg: &Config, scan: &mut credentials::AuthScan) -> Vec<PathBuf> {
        use sha2::{Digest, Sha256};
        // Fallbacks follow their file: gone with it, replaced once a synthesizer
        // claims it, otherwise rebuilt from its current content.
        let mut claimed = Vec::new();
        let mut claimed_paths: std::collections::HashSet<_> = scan
            .credentials
            .iter()
            .filter_map(|c| match &c.source {
                Source::File(path) => Some(absolute(path)),
                _ => None,
            })
            .collect();
        let mut fallbacks = self.fallbacks.lock().unwrap_or_else(PoisonError::into_inner);
        fallbacks.retain(|path| {
            let Ok(data) = auth_files::read_file(self, path) else {
                return false;
            };
            if claimed_paths.contains(&absolute(path)) {
                claimed.push(path.clone());
                return false;
            }
            match credentials::upload_fallback(&cfg.auth_dir, path, &data) {
                Some(c) => {
                    // Bound to the bytes it was built from, under its own path, so the
                    // freshness check compares this read, not the scan's.
                    if let Source::File(p) = &c.source {
                        scan.read.insert(p.clone(), Sha256::digest(&data).into());
                        claimed_paths.insert(absolute(p));
                    }
                    scan.credentials.push(c);
                    true
                }
                None => false,
            }
        });
        drop(fallbacks);
        claimed
    }

    /// Reads canonical documents; a failed scan keeps loaded file credentials while
    /// allowing the config itself to take effect.
    pub(crate) fn scan_credentials(&self, cfg: &Config) -> credentials::AuthScan {
        self.rt.store().credential_backend().scan(cfg).unwrap_or_else(|error| {
            tracing::error!("credential database: reading credentials failed, keeping the loaded ones: {error:#}");
            let credentials = self
                .rt
                .store()
                .snapshot()
                .iter()
                .filter(|c| matches!(c.source, Source::File(_)))
                .map(|c| Credential::clone(c))
                .collect();
            credentials::AuthScan {
                credentials,
                ..Default::default()
            }
        })
    }
}

/// Test hook run once by the next [`Management::publish`] for the auth folder it names,
/// after it has built its fallback credentials and before it reconciles them.
#[cfg(test)]
pub(crate) static BEFORE_RECONCILE: Mutex<Vec<(PathBuf, LayoutHook)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) type LayoutHook = Box<dyn FnOnce() + Send>;

/// Uploads record absolute paths; a relative auth-dir scans relative ones.
fn absolute(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}
