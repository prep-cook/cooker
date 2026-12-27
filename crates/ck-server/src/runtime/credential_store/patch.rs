//! Metadata patches of a credential and its document.

use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ck_provider::credential::{Credential, MetadataPatch, Source};
use serde_json::Value;

use super::{CredentialStore, PatchError, RefreshFence, Saved, sha256};
use crate::store::credential_store::CredentialCommand;

impl CredentialStore {
    /// Applies a metadata change if the credential is still at `expected_revision`.
    /// File-backed credentials are written atomically (0600) before memory changes.
    /// Blocking: call from `spawn_blocking` in async code.
    pub fn apply_patch(
        &self,
        id: &str,
        expected_revision: u64,
        patch: &MetadataPatch,
    ) -> Result<Arc<Credential>, PatchError> {
        self.apply_patch_with(id, expected_revision, None, patch, |_| {})
    }

    /// [`Self::apply_patch`], with `edit` applied to the credential before it is
    /// published (fields outside the document),
    /// and a token refresh's `fence` ([`Self::apply_refresh`]).
    fn apply_patch_with(
        &self,
        id: &str,
        expected_revision: u64,
        fence: Option<RefreshFence>,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
    ) -> Result<Arc<Credential>, PatchError> {
        let mut command = Some(self.credential_command()?);
        self.apply_patch_admitted(&mut command, (id, expected_revision), fence, patch, edit, |_| false)
            .map(|((credential, _), _)| credential)
    }

    pub(super) fn apply_patch_admitted(
        &self,
        command: &mut Option<CredentialCommand<'_>>,
        (id, expected_revision): (&str, u64),
        fence: Option<RefreshFence>,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
        rotated: impl FnOnce(&Credential) -> bool,
    ) -> Result<(Saved, bool), PatchError> {
        let committed = self.write_admitted(
            command,
            (id, expected_revision),
            fence.as_ref().map(|f| f.registered),
            false,
            |current, command| {
                let (path, bytes, next) = patched_write(current, command, patch, edit)?;
                let rotated = rotated(&next);
                Ok(Some((Some(path), bytes, (next, rotated))))
            },
            |inner, index, bytes, (mut next, rotated)| {
                let stored = sha256(bytes);
                let loaded = &inner.creds[index];
                if loaded.revision != expected_revision {
                    // A projection loaded the grant's document first ([`Self::granted_index`]).
                    return ((loaded.clone(), stored), rotated);
                }
                inner.generation += 1;
                next.revision = inner.generation;
                self.note_provenance(&next.id, next.revision, stored);
                let next = Arc::new(next);
                self.register_patched(&inner.creds[index], &next);
                if rotated {
                    self.unauthorized
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .refreshed
                        .insert(id.to_owned(), (next.revision, Instant::now()));
                }
                Arc::make_mut(&mut inner.creds)[index] = next;
                inner.epoch += 1;
                self.changed.send_replace(());
                ((inner.creds[index].clone(), stored), rotated)
            },
        )?;
        Ok(committed.expect("apply_patch always writes"))
    }
}

/// The write of `patch`, then `edit`, on `current`: its file, the bytes and the credential
/// they hold.
fn patched_write(
    current: &Credential,
    command: &Option<CredentialCommand<'_>>,
    patch: &MetadataPatch,
    edit: impl FnOnce(&mut Credential),
) -> Result<(PathBuf, Vec<u8>, Credential), PatchError> {
    if patch.remove.iter().any(|k| k == "type")
        || patch
            .set
            .get("type")
            .is_some_and(|t| t.as_str() != Some(current.provider.as_str()))
    {
        return Err(PatchError::TypeIsImmutable);
    }
    let Source::File(path) = &current.source else {
        return Err(PatchError::ConfigBacked);
    };
    let mut next = current.clone();
    if let Some(command) = command.as_ref().filter(|command| command.preserves_source(path)) {
        let bytes = command
            .read(path)
            .map_err(|e| PatchError::Io(e.to_string()))?
            .ok_or(PatchError::NotFound)?;
        next.metadata = serde_json::from_slice(&bytes).map_err(|e| PatchError::Io(e.to_string()))?;
        ck_provider::credentials::normalize_metadata(&mut next.metadata);
    }
    patch.apply(&mut next.metadata);
    next.refresh_derived();
    edit(&mut next);
    // Go `FileTokenStore.Save` always records the disabled state.
    next.metadata.insert("disabled".into(), Value::Bool(next.disabled));
    // Go's `json.NewEncoder(f).Encode`: compact JSON and a newline.
    let mut bytes = serde_json::to_vec(&next.metadata).map_err(|e| PatchError::Io(e.to_string()))?;
    bytes.push(b'\n');
    Ok((path.clone(), bytes, next))
}
