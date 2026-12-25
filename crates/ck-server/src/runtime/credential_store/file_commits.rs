//! Commits of imported, edited and deleted credentials.

use std::sync::{Arc, PoisonError};

use ck_provider::credential::{Credential, Source};
use ck_provider::json::GoValue;

use super::{Commit, CredentialStore, Inner, PatchError, Saved, reconcile::removed_ids, sha256};
use crate::store::credential_store::CredentialCommand;

impl CredentialStore {
    /// Replaces a config-backed or runtime-only credential in memory if it is still at
    /// `expected_revision`: Go's `Manager.Update` never persists config API keys (the
    /// next config publish re-synthesizes them) or `runtime_only` auths. `NotFound`
    /// unless `next.id` names such a credential.
    pub fn replace_config_backed(
        &self,
        next: Credential,
        expected_revision: u64,
    ) -> Result<Arc<Credential>, PatchError> {
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        let generation = inner.generation + 1;
        let index = inner
            .creds
            .iter()
            .position(|c| c.id == next.id && matches!(c.source, Source::Config { .. } | Source::Runtime))
            .ok_or(PatchError::NotFound)?;
        let slot = &inner.creds[index];
        if slot.revision != expected_revision {
            return Err(PatchError::Stale { current: slot.revision });
        }
        let mut next = next;
        next.source = slot.source.clone();
        next.revision = generation;
        let committed = Arc::new(next);
        self.register(std::slice::from_ref(slot), std::slice::from_ref(&committed));
        let cleared = self.clear_replaced_unauthorized(std::slice::from_ref(slot), std::slice::from_ref(&committed));
        Arc::make_mut(&mut inner.creds)[index] = committed.clone();
        inner.generation = generation;
        // Registrations depend on the credential (prefix, models): invalidate the
        // registry cache like `apply_patch` does.
        inner.epoch += 1;
        self.changed.send_replace(());
        drop(inner);
        if cleared {
            self.persist_cooldowns();
        }
        // Go `Manager.Update` clears the cooldowns of an auth it stores disabled (or
        // with cooling off), so a later re-enable routes to it at once.
        self.clear_disabled_cooldowns();
        Ok(committed)
    }

    /// Go `Manager.Modify` for an auth file: while `id` is still at `expected_revision`,
    /// writes `bytes` to its file and puts `next` (the credential re-synthesized from
    /// those bytes, possibly under a new provider or ID; `None` drops it) in its place.
    /// One write lock covers the check, the file and the swap, so a concurrent token
    /// refresh ([`Self::apply_patch`]) lands either before (`Stale`) or after, never
    /// under it, and nothing else in the set is re-read or replaced.
    pub fn replace_file_backed(
        &self,
        id: &str,
        expected_revision: u64,
        bytes: &[u8],
        next: Option<Credential>,
    ) -> Result<(), PatchError> {
        let commit = Commit {
            bytes: bytes.to_vec(),
            write: true,
            disk: None,
            doc: None,
        };
        self.commit_file_backed(id, expected_revision, commit, next).map(drop)
    }

    /// [`Self::replace_file_backed`] for a management save ([`Commit`]): the file check
    /// and the optional write run under the same lock and revision check, and the new
    /// revision records the save's [`Provenance`]. `None` when the document holds no
    /// credential any more.
    pub fn commit_file_backed(
        &self,
        id: &str,
        expected_revision: u64,
        commit: Commit,
        next: Option<Credential>,
    ) -> Result<Option<Saved>, PatchError> {
        let mut command = Some(self.credential_command()?);
        self.commit_file_backed_admitted(&mut command, id, expected_revision, commit, next)
    }

    pub(crate) fn commit_file_backed_admitted(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        id: &str,
        expected_revision: u64,
        commit: Commit,
        next: Option<Credential>,
    ) -> Result<Option<Saved>, PatchError> {
        let Commit {
            bytes,
            write,
            disk,
            doc,
        } = commit;
        // A new ID can replace another credential, whose own write lock is not held here.
        let exclusive = next.as_ref().is_some_and(|n| n.id != id);
        let written = self.write_admitted(
            command,
            (id, expected_revision),
            None,
            exclusive,
            |current, command| {
                let bytes = self.save_file_commit(current, command, bytes, write, disk)?;
                let held = sha256(&bytes);
                // The SQL acknowledgement already happened, even for write=false.
                Ok(Some((None, bytes, (next, held))))
            },
            |inner, index, _, (next, held)| self.publish_file_commit(inner, index, next, held, doc),
        )?;
        let (removed, saved) = written.unwrap_or_default();
        self.close_sessions(removed);
        self.clear_disabled_cooldowns();
        self.persist_cooldowns();
        Ok(saved)
    }

    /// Saves a management commit's `bytes` to `current`'s file, or without `write` the
    /// bytes SQLite already holds, while SQLite holds what `disk` expects. Returns the
    /// bytes saved.
    fn save_file_commit(
        &self,
        current: &Credential,
        command: &mut Option<CredentialCommand<'_>>,
        bytes: Vec<u8>,
        write: bool,
        disk: Option<Option<[u8; 32]>>,
    ) -> Result<Vec<u8>, PatchError> {
        let Source::File(path) = &current.source else {
            return Err(PatchError::ConfigBacked);
        };
        let command = command.as_mut().ok_or(PatchError::ConfigBacked)?;
        if !command.is_grant() && self.grant_blocks(current) {
            return Err(PatchError::Io(
                "credential source requires recovery adoption before editing".into(),
            ));
        }
        let (bytes, expected) = if write {
            (bytes, disk)
        } else {
            let original = command
                .read(path)
                .map_err(|e| PatchError::Io(e.to_string()))?
                .ok_or(PatchError::NotFound)?;
            let expected = disk.or_else(|| Some(Some(sha256(&original))));
            (original, expected)
        };
        let saved = match expected {
            Some(expected) => command.save_checked(path, &bytes, Some(expected)),
            None => command.save(path, &bytes).map(|()| true),
        }
        .map_err(|e| PatchError::Io(e.to_string()))?;
        if !saved {
            return Err(PatchError::Stale {
                current: current.revision,
            });
        }
        Ok(bytes)
    }

    /// Puts `next` (`None` drops it) in the place of the credential at `index`, its file
    /// holding the bytes `held` hashes. Returns the ids the set no longer has, and `next`
    /// as published.
    fn publish_file_commit(
        &self,
        inner: &mut Inner,
        index: usize,
        next: Option<Credential>,
        held: [u8; 32],
        doc: Option<Arc<GoValue>>,
    ) -> (Vec<String>, Option<Saved>) {
        let before = inner.creds.clone();
        let previous = Arc::make_mut(&mut inner.creds).remove(index);
        self.provenance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&previous.id);
        let mut saved = None;
        if let Some(mut next) = next {
            inner.generation += 1;
            next.revision = inner.generation;
            self.note_provenance(&next.id, next.revision, held, doc);
            Arc::make_mut(&mut inner.creds).retain(|c| c.id != next.id);
            let at = index.min(inner.creds.len());
            let next = Arc::new(next);
            saved = Some((next.clone(), held));
            Arc::make_mut(&mut inner.creds).insert(at, next);
        }
        self.register(&before, &inner.creds);
        self.clear_replaced_unauthorized(&before, &inner.creds);
        inner.epoch += 1;
        self.changed.send_replace(());
        self.reconcile_selection(&inner.creds);
        (removed_ids(&[previous], &inner.creds), saved)
    }
}
