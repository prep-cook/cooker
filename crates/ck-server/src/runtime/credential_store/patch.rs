//! Metadata patches of a credential and its document.

use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ck_provider::credential::{Credential, MetadataPatch, Source};
use ck_provider::json::GoValue;
use serde_json::Value;

use super::{CredentialStore, PatchError, Provenance, RefreshFence, Saved, sha256};
use crate::store::credential_store::CredentialCommand;

/// The document a patch leaves for its [`Provenance`] and whether it is loaded text
/// ([`CredentialStore::patched_doc`]).
type Basis = Option<(GoValue, bool)>;

/// A value a refresh set, as Go holds it (integers exact, other numbers float64), or
/// with `literal` its number text as written.
fn go_typed(v: &Value, literal: bool) -> GoValue {
    match v {
        Value::Null => GoValue::Null,
        Value::Bool(b) => GoValue::Bool(*b),
        Value::Number(n) if literal || n.is_i64() || n.is_u64() => GoValue::Number(n.to_string()),
        Value::Number(n) => {
            let text = n.to_string();
            GoValue::Number(
                ck_provider::json::json_float(ck_provider::json::parse_float(text.as_bytes())).unwrap_or(text),
            )
        }
        Value::String(s) => GoValue::String(s.clone()),
        Value::Array(items) => GoValue::Array(items.iter().map(|v| go_typed(v, literal)).collect()),
        Value::Object(map) => GoValue::Object(map.iter().map(|(k, v)| (k.clone(), go_typed(v, literal))).collect()),
    }
}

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
                let (path, bytes, next, basis) = self.patched_write(current, command, patch, edit)?;
                let rotated = rotated(&next);
                Ok(Some((Some(path), bytes, (next, basis, rotated))))
            },
            |inner, index, bytes, (mut next, basis, rotated)| {
                let stored = sha256(bytes);
                let loaded = &inner.creds[index];
                if loaded.revision != expected_revision {
                    // A projection loaded the grant's document first ([`Self::granted_index`]).
                    return ((loaded.clone(), stored), rotated);
                }
                inner.generation += 1;
                next.revision = inner.generation;
                self.note_patched(&next, bytes, basis);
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

    /// The write of `patch`, then `edit`, on `current`: its file, the bytes, the credential
    /// they hold, and the basis [`Self::note_patched`] records.
    fn patched_write(
        &self,
        current: &Credential,
        command: &Option<CredentialCommand<'_>>,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
    ) -> Result<(PathBuf, Vec<u8>, Credential, Basis), PatchError> {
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
        }
        patch.apply(&mut next.metadata);
        next.refresh_derived();
        edit(&mut next);
        // Go `FileTokenStore.Save` always records the disabled state.
        next.metadata.insert("disabled".into(), Value::Bool(next.disabled));
        // Go's `json.NewEncoder(f).Encode`: compact JSON and a newline.
        let mut bytes = serde_json::to_vec(&next.metadata).map_err(|e| PatchError::Io(e.to_string()))?;
        bytes.push(b'\n');
        let basis = if command.as_ref().is_some_and(|command| command.preserves_source(path)) {
            GoValue::parse(&bytes).map(|doc| (doc, true))
        } else {
            self.patched_doc(current, path, patch, next.disabled)
        };
        Ok((path.clone(), bytes, next, basis))
    }

    /// Records the [`Provenance`] of a patched credential's `bytes` from `basis`
    /// ([`Self::patched_doc`]), or none. The written bytes are serde's, not Go's: a later
    /// management save takes its numbers from `doc`, Go's metadata after the refresh, or
    /// refuses.
    fn note_patched(&self, next: &Credential, bytes: &[u8], basis: Basis) {
        match basis {
            Some((doc, loaded)) => {
                let provenance = Provenance {
                    revision: next.revision,
                    sha256: sha256(bytes),
                    doc: Some(Arc::new(doc)),
                    loaded,
                };
                self.provenance
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(next.id.clone(), provenance);
            }
            None => {
                self.provenance
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&next.id);
            }
        }
    }

    /// Go's metadata after `patch` (a token refresh) lands on `current`: Go's refresh
    /// changes only the patched keys of the auth it holds. From a save, that is the saved
    /// document with the patched values as Go holds them; from a load, the loaded text
    /// (while `path` still holds it) with the patched values as written, `true`. `None`
    /// when neither is known.
    fn patched_doc(&self, current: &Credential, path: &Path, patch: &MetadataPatch, disabled: bool) -> Basis {
        let prior = self
            .provenance(&current.id)
            .filter(|p| p.revision == current.revision)?;
        let (base, loaded) = match prior.doc {
            Some(doc) => (GoValue::clone(&doc), prior.loaded),
            None => {
                let bytes = self
                    .credential_backend()
                    .read(path)
                    .ok()
                    .flatten()
                    .filter(|b| sha256(b) == prior.sha256)?;
                (GoValue::parse(&bytes)?, true)
            }
        };
        let mut doc = base.into_object().ok()?;
        for key in &patch.remove {
            doc.remove(key);
        }
        for (key, value) in &patch.set {
            doc.insert(key.clone(), go_typed(value, loaded));
        }
        doc.insert("disabled".into(), GoValue::Bool(disabled));
        Some((GoValue::Object(doc), loaded))
    }
}
