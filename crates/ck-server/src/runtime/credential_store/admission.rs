//! Admission and save of a refreshed credential.

use std::path::Path;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ck_provider::candidate::credentials_changed;
use ck_provider::credential::{Credential, MetadataPatch, Source};
use ck_provider::json::GoValue;
use serde_json::Value;

use super::{CredentialStore, PatchError, RefreshAdmission, RefreshFence, Registered, Saved, sha256};

/// `json.Marshal` of the decoded map; `None` when it is not a JSON object. For
/// `refresh_write`, Go `refreshLocked`'s write after a grant: the document must be a
/// non-empty object and keys stay as written. Otherwise Go `PersistCodexAuthFile`'s: any
/// object, hyphenated keys renamed (Go `NormalizeCredentialMetadata`).
pub(super) fn codex_patched(
    bytes: &[u8],
    patch: &ck_provider::codex_refresh::RefreshPatch,
    refresh_write: bool,
) -> Option<Vec<u8>> {
    // ponytail: the file is read through serde for the partition baselines, so one
    // holding invalid UTF-8 or a lone surrogate escape fails here.
    let target = match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(target)) if !(refresh_write && target.is_empty()) => target,
        _ => return None,
    };
    let mut doc = GoValue::parse_f64(bytes)?.into_object().ok()?;
    patch.apply(&target, &mut doc);
    if !refresh_write {
        let hyphenated: Vec<String> = doc
            .keys()
            .filter(|k| ck_provider::credential::canonical_metadata_key(k) != k.as_str())
            .cloned()
            .collect();
        for key in hyphenated {
            let value = doc.remove(&key).expect("listed above");
            doc.entry(ck_provider::credential::canonical_metadata_key(&key).to_owned())
                .or_insert(value);
        }
    }
    Some(GoValue::Object(doc).marshal())
}

/// Persists an admitted refresh under the document lock. SQLite failures abort admission.
fn save_codex_refresh(
    command: &mut crate::store::credential_store::CredentialCommand<'_>,
    path: &Path,
    patch: &ck_provider::codex_refresh::RefreshPatch,
) -> Result<Vec<u8>, PatchError> {
    let bytes = command
        .read(path)
        .map_err(|e| PatchError::Io(e.to_string()))?
        .ok_or(PatchError::NotFound)?;
    let out = codex_patched(&bytes, patch, false)
        .ok_or_else(|| PatchError::Io(format!("invalid credential JSON in {}", path.display())))?;
    command.save(path, &out).map_err(|e| PatchError::Io(e.to_string()))?;
    Ok(out)
}

/// A credential's own proxy, published from its metadata (`proxy_url`, trimmed), or
/// none when the metadata has none (Go's canonical proxy merge).
pub(super) fn publish_metadata_proxy(c: &mut Credential) {
    match c.str("proxy_url").map(str::trim).filter(|p| !p.is_empty()) {
        Some(proxy) => {
            let proxy = proxy.to_owned();
            c.attributes.insert("proxy_url".into(), proxy)
        }
        None => c.attributes.remove("proxy_url"),
    };
}

impl CredentialStore {
    /// [`Self::apply_patch`] for a token refresh that started under `fence`'s
    /// registration: refused (`NotFound`) once the credential's ID was registered again
    /// (Go's `RegistrationEpoch` check). When `rotated` says the
    /// candidate replaces the tokens, its time is recorded with memory publication,
    /// before any scan can see the new revision without it (Go `LastRefreshedAt`).
    /// `rotated` is a pure comparison of the prepared candidate, not an after-commit
    /// command hook; it runs without memory locks, before persistence.
    pub(crate) fn apply_refresh(
        &self,
        id: &str,
        expected_revision: u64,
        fence: RefreshFence,
        patch: &MetadataPatch,
        edit: impl FnOnce(&mut Credential),
        rotated: impl FnOnce(&Credential) -> bool,
    ) -> Result<(Saved, bool), PatchError> {
        let before = self.get(id).ok_or(PatchError::NotFound)?;
        let mut after = before.as_ref().clone();
        patch.apply(&mut after.metadata);
        after.refresh_derived();
        let changes_tokens = credentials_changed(&before, &after);
        // Only post-prepare token results may bypass failed publication admission.
        let mut command = Some(if changes_tokens {
            self.granted_command()?
        } else {
            self.credential_command()?
        });
        self.apply_patch_admitted(&mut command, (id, expected_revision), Some(fence), patch, edit, rotated)
    }

    /// Go `updateInternal` for a Codex refresh of `original`, run while the caller holds
    /// the file's credential lock. Refused (`NotFound`) once the ID was registered again since
    /// `registered`. When the credential version moved or the credentials changed since
    /// `original` and no refreshed partition still holds a version `patch` may be applied
    /// over (Go `CanApplyTo`), the refresh is discarded with no side effect. Otherwise
    /// `patch` is applied to the file as it is now, written with hyphenated keys renamed (Go
    /// `PersistCodexAuthFile`), and that document published as the credential's
    /// metadata, with its proxy, its time is recorded as [`Self::apply_refresh`] records it,
    /// and new tokens clear unauthorized cooldowns. Blocking.
    pub(super) fn admit_codex_refresh(
        &self,
        original: &Credential,
        registered: Registered,
        patch: &ck_provider::codex_refresh::RefreshPatch,
    ) -> Result<RefreshAdmission, PatchError> {
        let id = original.id.as_str();
        let mut command = Some(self.credential_command()?);
        let (committed, stored) = loop {
            let revision = self.get(id).ok_or(PatchError::NotFound)?.revision;
            let mut discarded = None;
            // The registration and version are checked here, not by the writer: a
            // moved version is a discard decision, not an edit to retry on. The
            // writer's gate holds off registrations, its lock this credential's writes.
            let admitted = self.write_admitted(
                &mut command,
                (id, revision),
                None,
                false,
                |current, command| {
                    let now = self.registered(id);
                    if now.registration != registered.registration {
                        return Err(PatchError::NotFound);
                    }
                    let moved = now.credential_version != registered.credential_version;
                    if (moved || credentials_changed(original, current)) && !patch.can_apply_to(&current.metadata) {
                        discarded = Some(current.clone());
                        return Ok(None);
                    }
                    let Source::File(path) = &current.source else {
                        return Err(PatchError::ConfigBacked);
                    };
                    let out = save_codex_refresh(command.as_mut().ok_or(PatchError::ConfigBacked)?, path, patch)?;
                    let Ok(Value::Object(metadata)) = serde_json::from_slice::<Value>(&out) else {
                        unreachable!("Go's encoding of a JSON object");
                    };
                    let mut next = Credential::clone(current);
                    next.metadata = metadata;
                    next.refresh_derived();
                    publish_metadata_proxy(&mut next);
                    Ok(Some((None, out, next)))
                },
                |inner, index, bytes, mut next| {
                    inner.generation += 1;
                    next.revision = inner.generation;
                    let stored = sha256(bytes);
                    self.note_provenance(&next.id, next.revision, stored, None);
                    let next = Arc::new(next);
                    self.register(std::slice::from_ref(&inner.creds[index]), std::slice::from_ref(&next));
                    if credentials_changed(original, &next) {
                        self.unauthorized
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .refreshed
                            .insert(id.to_owned(), (next.revision, Instant::now()));
                    }
                    Arc::make_mut(&mut inner.creds)[index] = next;
                    inner.epoch += 1;
                    self.changed.send_replace(());
                    (inner.creds[index].clone(), stored)
                },
            );
            match admitted {
                // Edited in memory meanwhile: decide again on the edit.
                Err(PatchError::Stale { .. }) => continue,
                Ok(None) => {
                    let current = discarded.expect("only a discard writes nothing");
                    return Ok(RefreshAdmission::Discarded(current));
                }
                other => break other?.expect("checked above"),
            }
        };
        if credentials_changed(original, &committed) {
            self.recover_unauthorized(id);
        }
        Ok(RefreshAdmission::Committed(committed, Some(stored)))
    }
}
