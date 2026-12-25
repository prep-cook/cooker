//! Enabling and disabling several credentials together.
use super::codex_lock::{CodexLock, with_codex_lock};
use super::document::{hash, memory_hash};
use super::reply::Refusal;
use super::save::{codex_record, edited, note_disabled, patch_error, synthesized};
use super::source::resync;
use super::status::switched;
use crate::management::api::Management;
use crate::runtime::credential_store::PatchError;
use crate::store::credential_store::CredentialCommand;
use ck_provider::credential::{Credential, Source};
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};

/// One credential to switch while its document hash is `expected`.
pub(in crate::management::api) struct Switch {
    pub(in crate::management::api) id: String,
    pub(in crate::management::api) expected: String,
    pub(in crate::management::api) disabled: bool,
}

/// A checked switch, ready to write.
enum Write {
    Document {
        path: PathBuf,
        bytes: Vec<u8>,
        /// Whether the document is loaded as Go's fallback.
        fallback: bool,
    },
    /// A credential without a document, as it is and as it becomes.
    Memory(Arc<Credential>, Credential),
}

/// Checks `switch` against the store that `command` holds, and makes its document.
fn check(
    state: &Management,
    command: &CredentialCommand<'_>,
    switch: &Switch,
    lock: &mut CodexLock,
) -> Result<Write, PatchError> {
    let store = state.rt.store();
    let target = store.get(&switch.id).ok_or(PatchError::NotFound)?;
    let path = match &target.source {
        Source::File(path) => path.clone(),
        Source::Runtime if memory_hash(&target) == switch.expected => {
            let next = switched(&target, switch.disabled);
            return Ok(Write::Memory(target, next));
        }
        Source::Runtime => return Err(PatchError::Changed),
        Source::Config { .. } => return Err(PatchError::NotFound),
    };
    let metadata = switched(&target, switch.disabled).metadata;
    if codex_record(&target.provider, &metadata) {
        // A refresh takes this lock and only then reads the document through the store, which
        // `command` holds: with the lock free here, none runs before this batch is stored.
        lock.hold(&path)?;
    }
    let io = |e: anyhow::Error| PatchError::Io(e.to_string());
    let existing = command.read(&path).map_err(io)?.ok_or(PatchError::NotFound)?;
    if hash(&existing) != switch.expected {
        return Err(PatchError::Changed);
    }
    if store.grant_blocks(&target) {
        let reason = "credential source requires recovery adoption before editing";
        return Err(PatchError::Io(reason.into()));
    }
    let commit = edited(state, &target, &metadata, &[], &existing)?;
    let bytes = if commit.write { commit.bytes } else { existing };
    let (loaded, fallback) = synthesized(state, &path, &bytes)?;
    let fallback = fallback && loaded.is_some();
    Ok(Write::Document { path, bytes, fallback })
}

/// Puts the switched credentials that have no document in place, all or none. Returns each as
/// it was, with the revision it has now.
fn replace_in_memory(state: &Management, writes: &[Write]) -> Result<Vec<(Arc<Credential>, u64)>, PatchError> {
    let mut replaced = Vec::new();
    for write in writes {
        let Write::Memory(current, next) = write else { continue };
        match state.rt.store().replace_config_backed(next.clone(), current.revision) {
            Ok(done) => replaced.push((current.clone(), done.revision)),
            // Its session changed it since the check.
            Err(_) => {
                put_back(state, replaced);
                return Err(PatchError::Changed);
            }
        }
    }
    Ok(replaced)
}

fn put_back(state: &Management, replaced: Vec<(Arc<Credential>, u64)>) {
    for (before, revision) in replaced {
        // One whose session ended meanwhile is gone.
        let _ = state
            .rt
            .store()
            .replace_config_backed(Credential::clone(&before), revision);
    }
}

/// One attempt of [`switch_all`] under `disk` and the store command.
fn attempt(state: &Management, switches: &[Switch], lock: &mut CodexLock) -> Result<(), PatchError> {
    let _disk = state.disk.lock().unwrap_or_else(PoisonError::into_inner);
    let db = state.rt.store().credential_backend();
    let io = |e: anyhow::Error| PatchError::Io(e.to_string());
    let mut command = db.command().map_err(io)?;
    let checked = switches.iter().map(|switch| check(state, &command, switch, lock));
    let writes = checked.collect::<Result<Vec<_>, _>>()?;
    let replaced = replace_in_memory(state, &writes)?;
    let documents = writes.iter().filter_map(|write| match write {
        Write::Document { path, bytes, .. } => Some((path.clone(), Some(bytes.as_slice()))),
        Write::Memory(..) => None,
    });
    if let Err(e) = command.apply_documents(&documents.collect::<Vec<_>>()) {
        put_back(state, replaced);
        return Err(io(e));
    }
    drop(command);
    {
        let mut fallbacks = state.fallbacks.lock().unwrap_or_else(PoisonError::into_inner);
        for write in writes {
            if let Write::Document { path, fallback, .. } = write {
                fallbacks.remove(&path);
                if fallback {
                    fallbacks.insert(path);
                }
            }
        }
    }
    resync(state);
    for switch in switches {
        note_disabled(state, &switch.id, Some(switch.disabled));
    }
    state.credential_changes.notify_one();
    Ok(())
}

/// Switches the credentials together, or none of them when one is missing or its document is
/// not the one that its switch names.
pub(in crate::management::api) async fn switch_all(
    state: &Arc<Management>,
    switches: Vec<Switch>,
) -> Result<(), Refusal> {
    let done = with_codex_lock(state, move |state, lock| match attempt(state, &switches, lock) {
        Err(PatchError::LockBusy(path)) => Err(path),
        done => Ok(done.map_err(patch_error)),
    });
    done.await.unwrap_or_else(|e| Err(patch_error(PatchError::Io(e))))
}
