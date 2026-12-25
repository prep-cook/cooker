//! Disabling a login that the upstream suspended for breaking its terms of service.

use std::sync::{Arc, PoisonError};

use ck_provider::credential::{Credential, DISABLED_REASON, MetadataPatch, Source};

use super::{CredentialStore, Inner, PatchError, sha256};

impl CredentialStore {
    /// Whether `credential`'s login was suspended and the store does not hold it as disabled
    /// yet, so nothing may use it.
    pub(crate) fn suspending(&self, credential: &Credential) -> bool {
        let since = self
            .suspending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&credential.id)
            .copied();
        since.is_some_and(|since| since == self.registered(&credential.id).since)
    }

    /// Keeps the login of `refused` from use at once, when an attempt with it found it
    /// suspended. False when it is disabled already, or when the login was replaced or
    /// enabled again since the attempt started. Called under the store's read lock.
    pub(super) fn hold_suspended(&self, creds: &[Arc<Credential>], refused: &Credential) -> bool {
        let since = self.registered(&refused.id).since;
        let held = refused.revision >= since && creds.iter().any(|c| c.id == refused.id && !c.disabled);
        if held {
            self.suspending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(refused.id.clone(), since);
        }
        held
    }

    /// [`Self::suspend`] off the async workers.
    pub(super) fn queue_suspension(self: &Arc<Self>, refused: &Arc<Credential>) {
        let (store, refused) = (self.clone(), refused.clone());
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                self.persistence_tasks
                    .spawn_blocking_on(move || store.suspend(&refused), &handle);
            }
            Err(_) => store.suspend(&refused),
        }
    }

    /// Disables the login of `refused`, held by [`Self::hold_suspended`]: in memory first, so
    /// that a failed save leaves it disabled too, then in its document.
    fn suspend(&self, refused: &Credential) {
        let disabled = self.publish_suspended(refused);
        // A login newer than `refused` keeps its own hold.
        self.suspending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|id, since| *id != refused.id || *since > refused.revision);
        let Some(disabled) = disabled else { return };
        self.clear_disabled_cooldowns();
        // The ID can hold an e-mail address, and a storage error the file's path.
        let auth_index = ck_provider::credentials::auth_index(&disabled);
        tracing::warn!(%auth_index, "credential disabled: the upstream suspended its account for a terms of service violation");
        if !self.save_suspended(&refused.id) {
            tracing::error!(%auth_index, "failed to save a suspended credential as disabled; it stays disabled until a restart");
        }
    }

    /// Publishes the login of `refused` as disabled. `None` when it is gone, replaced or
    /// disabled by now.
    fn publish_suspended(&self, refused: &Credential) -> Option<Arc<Credential>> {
        loop {
            let (current, registered) = self.get_registered(&refused.id)?;
            if current.disabled || refused.revision < registered.since {
                return None;
            }
            let mut next = Credential::clone(&current);
            next.suspend();
            let published = self.write_admitted(
                &mut None,
                (&current.id, current.revision),
                None,
                false,
                |_, _| Ok(Some((None, Vec::new(), next))),
                |inner, index, _, next| self.replace_suspended(inner, index, next),
            );
            match published {
                Err(PatchError::Stale { .. }) => {}
                published => return published.ok().flatten(),
            }
        }
    }

    fn replace_suspended(&self, inner: &mut Inner, index: usize, mut next: Credential) -> Arc<Credential> {
        let before = inner.creds[index].clone();
        inner.generation += 1;
        next.revision = inner.generation;
        // The document is still the one `before` was built from.
        if let Some(provenance) = self
            .provenance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(&next.id)
            .filter(|provenance| provenance.revision == before.revision)
        {
            provenance.revision = next.revision;
        }
        let next = Arc::new(next);
        self.register_patched(&before, &next);
        Arc::make_mut(&mut inner.creds)[index] = next.clone();
        inner.epoch += 1;
        self.changed.send_replace(());
        next
    }

    /// Saves the suspension of credential `id` while the store still holds it; false when the
    /// document could not be written.
    fn save_suspended(&self, id: &str) -> bool {
        while let Some(current) = self.get(id).filter(|c| c.suspended()) {
            let patch = MetadataPatch {
                set: [(DISABLED_REASON.to_owned(), current.metadata[DISABLED_REASON].clone())]
                    .into_iter()
                    .collect(),
                remove: Vec::new(),
            };
            match self.patch_stored(&current, &patch) {
                Err(PatchError::Stale { .. }) => {}
                saved => return matches!(saved, Ok(_) | Err(PatchError::NotFound)),
            }
        }
        true
    }

    /// Applies `patch` to `current` while the store still has the document `current` was built
    /// from; `NotFound` when another one was saved and is not registered yet.
    fn patch_stored(&self, current: &Credential, patch: &MetadataPatch) -> Result<(), PatchError> {
        // Held over the check and the write, so no other save lands between them.
        let command = self.credential_command()?;
        if let Source::File(path) = &current.source {
            let stored = command.read(path).map_err(|e| PatchError::Io(e.to_string()))?;
            if self.provenance(&current.id).is_some_and(|source| {
                source.revision == current.revision && stored.is_none_or(|bytes| sha256(&bytes) != source.sha256)
            }) {
                return Err(PatchError::NotFound);
            }
        }
        let at = (current.id.as_str(), current.revision);
        self.apply_patch_admitted(&mut Some(command), at, None, patch, |_| {}, |_| false)
            .map(drop)
    }

    /// Keeps `scanned` disabled when it was read from the same bytes (`seen`) as `existing`,
    /// whose suspension could not be saved.
    pub(super) fn keep_suspended(&self, existing: &Credential, scanned: &mut Credential, seen: &[u8; 32]) {
        if existing.suspended()
            && !scanned.disabled
            && self
                .provenance(&existing.id)
                .is_some_and(|source| source.revision == existing.revision && source.sha256 == *seen)
        {
            scanned.suspend();
        }
    }
}
