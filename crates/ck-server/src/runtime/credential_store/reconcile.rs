//! Replacement of the credential set, and the provenance of its documents.

use std::collections::HashMap;
use std::sync::{Arc, PoisonError};

use ck_config::Config;
use ck_provider::candidate::Rules;
use ck_provider::credential::{Credential, Source};
use ck_provider::json::GoValue;
use ck_utils::cooldown;

use super::{CredentialStore, Inner, Provenance, registration::unchanged};

/// The ids in `before` that `after` no longer has.
pub(super) fn removed_ids(before: &[Arc<Credential>], after: &[Arc<Credential>]) -> Vec<String> {
    let kept: std::collections::HashSet<&str> = after.iter().map(|c| c.id.as_str()).collect();
    before
        .iter()
        .filter(|c| !kept.contains(c.id.as_str()))
        .map(|c| c.id.clone())
        .collect()
}

impl CredentialStore {
    /// The [`Provenance`] of credential `id`, if one is known.
    pub fn provenance(&self, id: &str) -> Option<Provenance> {
        self.provenance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub(super) fn note_provenance(&self, id: &str, revision: u64, sha256: [u8; 32], doc: Option<Arc<GoValue>>) {
        self.provenance.lock().unwrap_or_else(PoisonError::into_inner).insert(
            id.to_owned(),
            Provenance {
                revision,
                sha256,
                doc,
                loaded: false,
            },
        );
    }

    /// Records that the current file credentials were loaded from the bytes `read`
    /// hashed (an auth-folder scan's [`AuthScan::read`]). A credential whose recorded
    /// save already holds those bytes at its revision keeps that save's document.
    ///
    /// [`AuthScan::read`]: ck_provider::credentials::AuthScan
    pub fn note_loaded(&self, read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>) {
        let creds = self.snapshot();
        let mut provenance = self.provenance.lock().unwrap_or_else(PoisonError::into_inner);
        provenance.retain(|id, _| creds.iter().any(|c| c.id == *id));
        for c in creds.iter() {
            let Source::File(path) = &c.source else { continue };
            let Some(&hash) = read.get(path) else { continue };
            let same = provenance
                .get(&c.id)
                .is_some_and(|p| p.revision == c.revision && p.sha256 == hash);
            if !same {
                provenance.insert(
                    c.id.clone(),
                    Provenance {
                        revision: c.revision,
                        sha256: hash,
                        doc: None,
                        loaded: false,
                    },
                );
            }
        }
    }

    /// Replaces the credential set (watcher reload, management import/delete). Unchanged
    /// credentials keep their revision; new and changed ones get fresh revisions.
    pub fn reconcile(&self, credentials: Vec<Credential>) {
        self.reconcile_scanned(credentials, &std::collections::BTreeMap::new());
    }

    /// Reconciles a scan of canonical documents. A scanned credential replaces the
    /// current one only while SQLite still holds the scanned bytes, so a concurrent
    /// refresh or management save cannot be undone. Returns rejected source paths.
    pub fn reconcile_scanned(
        &self,
        credentials: Vec<Credential>,
        read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>,
    ) -> Vec<std::path::PathBuf> {
        self.reconcile_publication(credentials, read, None)
    }

    pub(crate) fn reconcile_publication(
        &self,
        mut credentials: Vec<Credential>,
        read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>,
        config: Option<(Arc<Config>, Arc<Rules>)>,
    ) -> Vec<std::path::PathBuf> {
        let reload = self.reload.write().unwrap_or_else(PoisonError::into_inner);
        // A credential this scan synthesized has no revision yet; one kept for an
        // incomplete file is the store's own record, not built from `read`.
        let built: std::collections::HashSet<std::path::PathBuf> = credentials
            .iter()
            .filter(|c| c.revision == 0)
            .filter_map(|c| match &c.source {
                Source::File(path) => Some(path.clone()),
                _ => None,
            })
            .collect();
        let rejected = self.keep_superseded(&mut credentials, read);
        let cooldown = config
            .as_ref()
            .and_then(|(config, rules)| self.moved_cooldown_dir(config, rules));
        let mut guard = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let inner = &mut *guard;
        // Install under the epoch fence. Restore against the old registrations, so
        // credential replacement can still clear an old token's restored 401 below.
        if let Some((config, rules)) = config {
            self.install_config(config, rules.clone());
            if let Some((dir, records)) = cooldown {
                *self.cooldown_dir.write().unwrap_or_else(PoisonError::into_inner) = dir;
                if let Some(records) = records {
                    self.restore_cooldown_records(&records, &inner.creds, &rules);
                }
            }
        }
        let next = reconciled_set(inner, credentials);
        let removed = removed_ids(&inner.creds, &next);
        self.register(&inner.creds, &next);
        self.clear_replaced_unauthorized(&inner.creds, &next);
        inner.creds = Arc::new(next);
        inner.epoch += 1;
        self.reconcile_selection(&inner.creds);
        self.changed.send_replace(());
        drop(guard);
        // Under the gate still: no save lands between the scan's publication and this.
        let mut loaded = read.clone();
        loaded.retain(|path, _| built.contains(path) && !rejected.contains(path));
        self.note_loaded(&loaded);
        drop(reload);
        self.close_sessions(removed);
        self.clear_disabled_cooldowns();
        self.persist_cooldowns();
        rejected
    }

    /// Puts the current credential back where a scanned one comes from bytes SQLite no
    /// longer holds. Returns those source paths.
    fn keep_superseded(
        &self,
        credentials: &mut [Credential],
        read: &std::collections::BTreeMap<std::path::PathBuf, [u8; 32]>,
    ) -> Vec<std::path::PathBuf> {
        use sha2::{Digest, Sha256};
        let mut rejected = Vec::new();
        if !read.is_empty() {
            let current = self.snapshot();
            let by_id: HashMap<&str, &Arc<Credential>> = current.iter().map(|c| (c.id.as_str(), c)).collect();
            for cred in credentials {
                let Source::File(path) = cred.source.clone() else {
                    continue;
                };
                let Some(seen) = read.get(&path) else { continue };
                let Some(&existing) = by_id.get(cred.id.as_str()) else {
                    continue;
                };
                self.keep_suspended(existing, cred, seen);
                if unchanged(existing, cred) {
                    continue;
                }
                let on_disk = self
                    .credential_backend()
                    .read(&path)
                    .ok()
                    .flatten()
                    .filter(|data| !data.is_empty())
                    .map(|data| Sha256::digest(&data).into());
                if on_disk.as_ref() != Some(seen) {
                    rejected.push(path);
                    *cred = Credential::clone(existing);
                }
            }
        }
        rejected
    }

    /// When `config` moves the cooldown directory: the new one with its records, once the
    /// state under the old one is persisted.
    fn moved_cooldown_dir(
        &self,
        config: &Config,
        rules: &Rules,
    ) -> Option<(Option<std::path::PathBuf>, Option<Vec<cooldown::Record>>)> {
        let dir = super::config_publication::cooldown_dir(config);
        let previous = self.cooldown_dir.read().unwrap_or_else(PoisonError::into_inner).clone();
        (previous != dir).then(|| {
            if previous.is_some() {
                self.persist_cooldowns_using(rules);
            }
            let records = dir.as_ref().and_then(|_| self.load_cooldowns());
            (dir, records)
        })
    }

    /// Adds a runtime-only credential (Go's auth add for a `/v1/ws` relay session)
    /// unless one with its ID is already active. Additive API for the relay route.
    pub fn add_runtime(&self, mut credential: Credential) -> bool {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        if inner.creds.iter().any(|c| c.id == credential.id && !c.disabled) {
            return false;
        }
        let before = inner.creds.clone();
        Arc::make_mut(&mut inner.creds).retain(|c| c.id != credential.id);
        inner.generation += 1;
        credential.revision = inner.generation;
        Arc::make_mut(&mut inner.creds).push(Arc::new(credential));
        self.register(&before, &inner.creds);
        inner.epoch += 1;
        self.changed.send_replace(());
        self.reconcile_selection(&inner.creds);
        true
    }

    /// Removes a credential when its relay session ends (Go's auth delete). Additive
    /// API for the relay route.
    pub fn remove_runtime(&self, id: &str) {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let before = inner.creds.clone();
        Arc::make_mut(&mut inner.creds).retain(|c| !(c.id == id && c.source == Source::Runtime));
        if inner.creds.len() == before.len() {
            return;
        }
        self.register(&before, &inner.creds);
        inner.epoch += 1;
        self.changed.send_replace(());
        self.reconcile_selection(&inner.creds);
    }
}

/// The set `credentials` make of `inner`'s: an unchanged one keeps its revision, any other
/// gets a fresh one.
fn reconciled_set(inner: &mut Inner, credentials: Vec<Credential>) -> Vec<Arc<Credential>> {
    let mut next = Vec::with_capacity(credentials.len());
    let mut by_id = HashMap::with_capacity(inner.creds.len());
    for c in inner.creds.iter() {
        by_id.entry(c.id.as_str()).or_insert(c);
    }
    for mut cred in credentials {
        match by_id.get(cred.id.as_str()).filter(|c| unchanged(c, &cred)) {
            Some(&existing) => next.push(existing.clone()),
            None => {
                inner.generation += 1;
                cred.revision = inner.generation;
                next.push(Arc::new(cred));
            }
        }
    }
    // Runtime-only credentials (relay sessions) have no file or config entry; they
    // stay until their session ends.
    let runtime: Vec<_> = inner
        .creds
        .iter()
        .filter(|c| c.source == Source::Runtime && !next.iter().any(|n| n.id == c.id))
        .cloned()
        .collect();
    next.extend(runtime);
    next
}
