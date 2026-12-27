//! Canonical document recovery and the scanner's registered view.

use ck_provider::candidate::credentials_changed;

use super::*;

impl CredentialStore {
    /// Called under the stable document lock, before a local refresh can spend a token.
    pub(super) fn restore_refresh_document(
        &self,
        backend: &crate::store::credential_store::CredentialDb,
        current: &Arc<Credential>,
        registered: Registered,
        cfg: &Config,
    ) -> Result<(Arc<Credential>, Registered), PatchError> {
        let Source::File(path) = &current.source else {
            return Err(PatchError::ConfigBacked);
        };
        backend.restore(path).map_err(|e| PatchError::Io(e.to_string()))?;
        let bytes = backend
            .read(path)
            .map_err(|e| PatchError::Io(e.to_string()))?
            .ok_or(PatchError::NotFound)?;
        self.adopt_refresh_document(current, registered, cfg, path, bytes)
    }

    /// Reconciles the exact canonical bytes read under the document lock before refresh.
    pub(super) fn adopt_refresh_document(
        &self,
        current: &Arc<Credential>,
        registered: Registered,
        cfg: &Config,
        path: &Path,
        bytes: Vec<u8>,
    ) -> Result<(Arc<Credential>, Registered), PatchError> {
        let hash = sha256(&bytes);
        if self
            .provenance(&current.id)
            .is_some_and(|p| p.revision == current.revision && p.sha256 == hash)
        {
            return Ok((current.clone(), registered));
        }
        let parsed = ck_provider::credentials::from_file(cfg, &cfg.auth_dir, path, &bytes)
            .map_err(PatchError::Io)?
            .filter(|c| c.provider == current.provider)
            .ok_or(PatchError::NotFound)?;
        let mut next = Credential::clone(current);
        next.metadata = parsed.metadata;
        next.disabled = parsed.disabled;
        next.refresh_derived();
        publish_metadata_proxy(&mut next);
        #[cfg(test)]
        tests::before_restore(path);
        let adopted = self
            .write_unlocked(
                &current.id,
                current.revision,
                Some(registered),
                false,
                |_, command| {
                    let held = command
                        .as_ref()
                        .ok_or(PatchError::ConfigBacked)?
                        .read(path)
                        .map_err(|e| PatchError::Io(e.to_string()))?;
                    if held.as_deref() != Some(bytes.as_slice()) {
                        return Err(PatchError::Stale {
                            current: current.revision,
                        });
                    }
                    Ok(Some((None, bytes, next)))
                },
                |inner, index, _, mut next| {
                    if !unchanged(&inner.creds[index], &next) {
                        inner.generation += 1;
                        next.revision = inner.generation;
                        let next = Arc::new(next);
                        self.register(std::slice::from_ref(&inner.creds[index]), std::slice::from_ref(&next));
                        Arc::make_mut(&mut inner.creds)[index] = next;
                        inner.epoch += 1;
                        self.changed.send_replace(());
                    }
                    let next = inner.creds[index].clone();
                    self.note_provenance(&next.id, next.revision, hash, None);
                    let registered = self.registered(&next.id);
                    (next, registered)
                },
            )?
            .expect("document adoption always publishes");
        if credentials_changed(current, &adopted.0) {
            self.recover_unauthorized(&current.id);
        }
        Ok(adopted)
    }

    /// Registered identities for an entire scanner round, from one store view.
    pub(in crate::runtime) fn registered_snapshot(&self) -> Vec<(Arc<Credential>, Registered)> {
        let inner = self.read();
        let registrations = self.registrations.lock().unwrap_or_else(PoisonError::into_inner);
        inner
            .creds
            .iter()
            .filter_map(|credential| Some((credential.clone(), *registrations.get(&credential.id)?)))
            .collect()
    }

    /// Pending 401 refreshes and the last rotations. Read it before the credential
    /// snapshot it is compared with.
    pub(crate) fn unauthorized(&self) -> Rejections {
        self.unauthorized.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    pub(super) fn pending_unauthorized(&self, id: &str, revision: u64) -> bool {
        self.unauthorized
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pending
            .get(id)
            .is_some_and(|(r, _)| *r == revision)
    }

    /// Forgets a pending unauthorized refresh only on the matching revision.
    pub(crate) fn forget_unauthorized(&self, id: &str, revision: u64) {
        let mut state = self.unauthorized.lock().unwrap_or_else(PoisonError::into_inner);
        if state.pending.get(id).is_some_and(|(r, _)| *r == revision) {
            state.pending.remove(id);
        }
    }

    /// Drops the rejections `seen` (read before `snapshot`) whose credential the snapshot
    /// replaced or removed. A 401 recorded after `seen` is never touched.
    pub(in crate::runtime) fn forget_stale_unauthorized(&self, seen: &Rejections, revisions: &HashMap<&str, u64>) {
        let mut state = self.unauthorized.lock().unwrap_or_else(PoisonError::into_inner);
        for (id, marker) in &seen.pending {
            if revisions.get(id.as_str()).is_none_or(|revision| *revision > marker.0)
                && state.pending.get(id) == Some(marker)
            {
                state.pending.remove(id);
            }
        }
        state
            .refreshed
            .retain(|id, marker| seen.refreshed.get(id) != Some(marker) || revisions.contains_key(id.as_str()));
    }

    /// Changes whenever a 401 schedules a background refresh.
    pub(crate) fn subscribe_unauthorized(&self) -> tokio::sync::watch::Receiver<()> {
        self.unauthorized_noted.subscribe()
    }
}
