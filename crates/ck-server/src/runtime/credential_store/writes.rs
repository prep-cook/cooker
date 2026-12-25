//! Writes of credential documents under their locks.

use std::path::Path;
use std::sync::{Arc, PoisonError};

use ck_provider::credential::{Credential, Source};
use ck_provider::json::GoValue;
use serde_json::{Map, Value};

#[cfg(test)]
use super::tests;
use super::{CredentialStore, Inner, PatchError, Registered, sha256};
use crate::store::credential_store::CredentialDb;

/// Whether `key` is set to `true` on `credential` (Go `isRuntimeOnlyAuth`).
fn marked(credential: &Credential, key: &str) -> bool {
    credential
        .attributes
        .get(key)
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
}

impl CredentialStore {
    /// A successful save precedes publication, including when the working file already
    /// holds these bytes. SQLite commits synchronously with its materialized view.
    pub(super) fn credential_command(
        &self,
    ) -> Result<crate::store::credential_store::CredentialCommand<'_>, PatchError> {
        self.backend.command().map_err(|e| PatchError::Io(e.to_string()))
    }

    pub(super) fn granted_command(&self) -> Result<crate::store::credential_store::CredentialCommand<'_>, PatchError> {
        self.backend
            .granted_command()
            .map_err(|e| PatchError::Io(e.to_string()))
    }

    pub(crate) fn grant_blocks(&self, credential: &Credential) -> bool {
        let Source::File(path) = &credential.source else {
            return false;
        };
        self.backend.required_source(path).is_some_and(|required| {
            self.provenance(&credential.id)
                .is_none_or(|source| source.revision != credential.revision || Some(source.sha256) != required)
        })
    }

    pub(super) fn save_document(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), PatchError> {
        #[cfg(test)]
        tests::stall_write(path);
        command
            .as_mut()
            .ok_or(PatchError::ConfigBacked)?
            .save(path, bytes)
            .map_err(|e| PatchError::Io(e.to_string()))
    }

    pub(super) fn queue_persist_credential(self: &Arc<Self>, credential: &Arc<Credential>) {
        if !matches!(&credential.source, Source::File(_))
            || credential.disabled
            || marked(credential, "runtime_only")
            || self
                .persisted
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&credential.id)
                == Some(&credential.revision)
        {
            return;
        }
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(_) => {
                if let Err(error) = self.persist_credential(credential) {
                    tracing::warn!(id = %credential.id, ?error, "failed to persist credential");
                }
                return;
            }
        };
        {
            let mut pending = self.persisting.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(latest) = pending.get_mut(&credential.id) {
                if latest.revision < credential.revision {
                    *latest = credential.clone();
                }
                return;
            }
            pending.insert(credential.id.clone(), credential.clone());
        }
        let store = self.clone();
        let mut credential = credential.clone();
        self.persistence_tasks.spawn_blocking_on(
            move || loop {
                if let Err(error) = store.persist_credential(&credential) {
                    tracing::warn!(id = %credential.id, ?error, "failed to persist credential");
                }
                let mut pending = store.persisting.lock().unwrap_or_else(PoisonError::into_inner);
                let latest = pending.get(&credential.id).unwrap();
                if latest.revision == credential.revision {
                    pending.remove(&credential.id);
                    break;
                }
                credential = latest.clone();
            },
            &handle,
        );
    }

    /// Normalizes a live local credential once per revision, after its result.
    pub(super) fn persist_credential(&self, credential: &Arc<Credential>) -> Result<(), PatchError> {
        let Source::File(path) = &credential.source else {
            return Ok(());
        };
        // Go also skips runtime-only credentials.
        if credential.disabled || marked(credential, "runtime_only") {
            return Ok(());
        }
        {
            let persisted = self.persisted.lock().unwrap_or_else(PoisonError::into_inner);
            if persisted.get(&credential.id) == Some(&credential.revision) {
                return Ok(());
            }
        }
        let backend = self.credential_backend();
        // Result recording must not wait behind an in-flight token grant. Leave the
        // revision unmarked and retry its normalization on a later result.
        let _document_lock = ck_provider::codex_siwc_bind::open_lock_file(path).map_err(PatchError::Io)?;
        if !ck_provider::codex_siwc_bind::try_lock(&_document_lock).map_err(PatchError::Io)? {
            return Ok(());
        }
        backend.restore(path).map_err(|e| PatchError::Io(e.to_string()))?;
        // Written only while the credential is still at this revision: a refresh committed
        // after this request started must not be overwritten with the older token.
        let written = self.write_unlocked(
            &credential.id,
            credential.revision,
            None,
            false,
            |current, _command| {
                let bytes = self.normalized_document(&backend, path, current)?;
                Ok(Some((Some(path.clone()), bytes, ())))
            },
            |inner, index, bytes, ()| self.publish_normalized(inner, index, bytes),
        );
        match written {
            Ok(_) => {}
            Err(error @ PatchError::Io(_)) => return Err(error),
            Err(_) => return Ok(()),
        }
        self.persisted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(credential.id.clone(), credential.revision);
        Ok(())
    }

    /// The document `current`'s file should hold: its metadata with `disabled`, as Go
    /// marshals it, or the stored bytes while they already say that.
    fn normalized_document(
        &self,
        backend: &CredentialDb,
        path: &Path,
        current: &Credential,
    ) -> Result<Vec<u8>, PatchError> {
        let mut metadata = current.metadata.clone();
        metadata.insert("disabled".into(), Value::Bool(current.disabled));
        let go = |bytes: &[u8]| GoValue::parse_f64(bytes);
        // An unreadable file or metadata is skipped (`NotFound`), not reported.
        let Some(target) = serde_json::to_vec(&metadata).ok().and_then(|b| go(&b)) else {
            return Err(PatchError::NotFound);
        };
        let existing = backend
            .read(path)
            .map_err(|e| PatchError::Io(e.to_string()))?
            .ok_or(PatchError::NotFound)?;
        if self
            .provenance(&current.id)
            .is_some_and(|p| p.revision == current.revision && p.sha256 != sha256(&existing))
        {
            return Err(PatchError::NotFound);
        }
        if go(&existing).as_ref() == Some(&target) {
            return Ok(existing);
        }
        Ok(target.marshal())
    }

    /// Takes the written `bytes` of a normalization into the credential at `index`.
    fn publish_normalized(&self, inner: &mut Inner, index: usize, bytes: &[u8]) {
        // Same revision: the file now says what memory already meant (absent
        // `disabled` is false, numbers are float64), so memory takes the written
        // form and the watcher's reload finds nothing changed.
        if let Ok(written) = serde_json::from_slice::<Map<String, Value>>(bytes) {
            let mut next = Credential::clone(&inner.creds[index]);
            next.metadata = written;
            Arc::make_mut(&mut inner.creds)[index] = Arc::new(next);
        }
        // The source digest still proves adoption after normalization, even
        // when no exact Go document is available for later metadata edits.
        let id = &inner.creds[index].id;
        if let Some(provenance) = self
            .provenance
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_mut(id)
        {
            provenance.sha256 = sha256(bytes);
        }
    }

    /// Go 8a01bc02 (`persistLocked`): writes a file-backed credential with `inner`
    /// unlocked, so a slow disk never stalls selection or reads of other credentials.
    /// `prepare` sees the credential at `expected_revision` (`Stale` otherwise) and
    /// returns the file to write (`None` to write nothing) and the bytes, or `None` for
    /// nothing to do; `publish` then
    /// puts the result in place under the write lock. The credential's write lock and
    /// the reload gate (shared) are held throughout, so neither another write of it nor
    /// a set replacement can land between the write and its publication. A publication
    /// that touches another credential (an identity change) passes `exclusive` and holds
    /// the gate exclusively instead, so no write of any credential is in flight. A token
    /// refresh passes what it started under: it is refused (`NotFound`) once the
    /// credential's ID was registered again, before anything is merged, and meets a
    /// credential version moved since as an edit (`Stale`).
    pub(super) fn write_unlocked<T, R>(
        &self,
        id: &str,
        expected_revision: u64,
        registered: Option<Registered>,
        exclusive: bool,
        prepare: impl FnOnce(
            &Arc<Credential>,
            &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        ) -> Result<Option<(Option<std::path::PathBuf>, Vec<u8>, T)>, PatchError>,
        publish: impl FnOnce(&mut Inner, usize, &[u8], T) -> R,
    ) -> Result<Option<R>, PatchError> {
        let mut command = Some(self.credential_command()?);
        self.write_admitted(
            &mut command,
            (id, expected_revision),
            registered,
            exclusive,
            prepare,
            publish,
        )
    }

    pub(super) fn write_admitted<T, R>(
        &self,
        command: &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        (id, expected_revision): (&str, u64),
        registered: Option<Registered>,
        exclusive: bool,
        prepare: impl FnOnce(
            &Arc<Credential>,
            &mut Option<crate::store::credential_store::CredentialCommand<'_>>,
        ) -> Result<Option<(Option<std::path::PathBuf>, Vec<u8>, T)>, PatchError>,
        publish: impl FnOnce(&mut Inner, usize, &[u8], T) -> R,
    ) -> Result<Option<R>, PatchError> {
        // Acquired once, before the check and the write: re-taking the gate while holding
        // it can deadlock behind a waiting reload.
        let lock = (!exclusive).then(|| {
            let mut locks = self.write_locks.lock().unwrap_or_else(PoisonError::into_inner);
            locks.entry(id.to_owned()).or_default().clone()
        });
        let _gate = if exclusive {
            (None, Some(self.reload.write().unwrap_or_else(PoisonError::into_inner)))
        } else {
            (Some(self.reload.read().unwrap_or_else(PoisonError::into_inner)), None)
        };
        let _own = lock.as_ref().map(|l| l.lock().unwrap_or_else(PoisonError::into_inner));
        let current = self
            .read()
            .creds
            .iter()
            .find(|c| c.id == id)
            .cloned()
            .ok_or(PatchError::NotFound)?;
        // Go `updateInternal`: "stale registration epoch" for a refresh, ahead of the
        // revision check. The gate holds off every set replacement.
        if let Some(registered) = registered {
            let now = self.registered(id);
            if now.registration != registered.registration {
                return Err(PatchError::NotFound);
            }
            if now.credential_version != registered.credential_version {
                return Err(PatchError::Stale {
                    current: current.revision,
                });
            }
        }
        if current.revision != expected_revision {
            return Err(PatchError::Stale {
                current: current.revision,
            });
        }
        let Some((path, bytes, value)) = prepare(&current, command)? else {
            return Ok(None);
        };
        if let Some(path) = path {
            if self.grant_blocks(&current) && !command.as_ref().is_some_and(|command| command.preserves_source(&path)) {
                return Err(PatchError::Io(
                    "credential source requires recovery adoption before editing".into(),
                ));
            }
            if let Some(command) = command.as_mut() {
                command.defer_grant_publication();
            }
            self.save_document(command, &path, &bytes)?;
            // Required projections can take reload.write and re-admit held results.
            // Retention precedes releasing these guards; publication never runs under them.
            if command.as_ref().is_some_and(|command| command.is_grant()) {
                drop(_own);
                drop(_gate);
                let command = command.as_mut().unwrap();
                command
                    .resolve_grant_publication()
                    .map_err(|e| PatchError::Io(e.to_string()))?;
                command.restore(&path).map_err(|e| PatchError::Io(e.to_string()))?;
                let _gate = if exclusive {
                    (None, Some(self.reload.write().unwrap_or_else(PoisonError::into_inner)))
                } else {
                    (Some(self.reload.read().unwrap_or_else(PoisonError::into_inner)), None)
                };
                let _own = lock.as_ref().map(|l| l.lock().unwrap_or_else(PoisonError::into_inner));
                let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
                let index = self
                    .granted_index(&inner, (id, expected_revision), registered, &bytes)
                    .ok_or(PatchError::NotFound)?;
                return Ok(Some(publish(&mut inner, index, &bytes, value)));
            }
        }
        let mut inner = self.inner.write().unwrap_or_else(PoisonError::into_inner);
        // Every other change to this credential waits on the locks held here.
        let index = inner
            .creds
            .iter()
            .position(|c| c.id == id && c.revision == expected_revision)
            .ok_or(PatchError::NotFound)?;
        Ok(Some(publish(&mut inner, index, &bytes, value)))
    }

    /// The credential a stored grant is published over: the one it started from, or the one
    /// a projection already loaded from the grant's document, `bytes`.
    fn granted_index(
        &self,
        inner: &Inner,
        (id, expected_revision): (&str, u64),
        registered: Option<Registered>,
        bytes: &[u8],
    ) -> Option<usize> {
        let index = inner.creds.iter().position(|c| c.id == id)?;
        let revision = inner.creds[index].revision;
        let now = self.registered(id);
        let holds = if revision == expected_revision {
            registered.is_none_or(|registered| registered == now)
        } else {
            registered.is_some_and(|registered| registered.registration == now.registration)
                && self
                    .provenance(id)
                    .is_some_and(|p| p.revision == revision && p.sha256 == sha256(bytes))
        };
        holds.then_some(index)
    }
}
