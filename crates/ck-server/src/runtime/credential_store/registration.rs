//! Registrations per credential ID, and what counts as a credential change.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};

use ck_provider::candidate::credentials_changed;
use ck_provider::credential::Credential;

use super::{CredentialStore, PatchError, Registered};

/// The source of [`Registered::registration`] numbers.
static REGISTRATIONS: AtomicU64 = AtomicU64::new(1);

/// [`CredentialStore::register`] on the map itself.
pub(super) fn register_change(
    registrations: &mut HashMap<String, Registered>,
    before: &[Arc<Credential>],
    after: &[Arc<Credential>],
    forget_quota: impl Fn(&str),
) {
    let previous: HashMap<&str, &Credential> = before.iter().map(|c| (c.id.as_str(), &**c)).collect();
    let mut registered = Vec::new();
    for c in after {
        let previous = previous.get(c.id.as_str());
        if previous.is_some_and(|p| p.revision == c.revision) {
            continue;
        }
        let kept = previous.and_then(|_| registrations.get(&c.id).copied());
        let next = match (kept, previous) {
            (Some(kept), Some(previous)) => {
                let new_login = login(previous) != login(c);
                if new_login {
                    forget_quota(&c.id);
                }
                Registered {
                    registration: kept.registration,
                    credential_version: kept.credential_version + u64::from(credentials_changed(previous, c)),
                    since: if (previous.disabled && !c.disabled) || new_login {
                        c.revision
                    } else {
                        kept.since
                    },
                }
            }
            _ => Registered {
                registration: REGISTRATIONS.fetch_add(1, Ordering::Relaxed),
                credential_version: 1,
                since: c.revision,
            },
        };
        registered.push((c.id.clone(), next));
    }
    let live: std::collections::HashSet<&str> = after.iter().map(|c| c.id.as_str()).collect();
    for id in previous.keys().filter(|id| !live.contains(*id)) {
        registrations.remove(*id);
        forget_quota(id);
    }
    registrations.extend(registered);
}

/// What tells one login from the next: its provider, and its refresh token, which a refresh
/// keeps, or the access token of a login without one.
fn login(c: &Credential) -> (&str, &str) {
    let token = |key| c.str(key).map(str::trim).filter(|token| !token.is_empty());
    let token = token("refresh_token")
        .or_else(|| token("access_token"))
        .unwrap_or_default();
    (&c.provider, token)
}

/// Whether `next` would change nothing about the stored `current` (reconcile keeps
/// such a credential and its revision).
pub(super) fn unchanged(current: &Credential, next: &Credential) -> bool {
    current.id == next.id
        && current.source == next.source
        && current.metadata == next.metadata
        && current.attributes == next.attributes
        && current.provider == next.provider
        && current.disabled == next.disabled
        && current.label == next.label
}

/// The access token requests send (Go `authAccessToken`): a Sign in with ChatGPT
/// credential's own, else `access_token`, trimmed.
pub(super) fn effective_access_token(c: &Credential) -> &str {
    if ck_provider::codex_siwc::enabled(c) {
        return ck_provider::codex_siwc::access_token(c);
    }
    c.str("access_token").map_or("", str::trim)
}

impl CredentialStore {
    /// Credential `id` and what a refresh of it starts under: its registration and
    /// credential version ([`Registered`]), read together.
    pub(crate) fn get_registered(&self, id: &str) -> Option<(Arc<Credential>, Registered)> {
        let inner = self.read();
        let credential = inner.creds.iter().find(|c| c.id == id)?.clone();
        Some((credential, self.registered(id)))
    }

    /// Do not let a report from an earlier sign-in cross a credential set change.
    pub(crate) fn with_quota_login<T>(&self, credential: &Credential, f: impl FnOnce() -> T) -> Option<T> {
        let _inner = self.read();
        let registered = self.registered(&credential.id);
        (registered.registration != 0 && registered.since <= credential.revision).then(f)
    }

    /// What a refresh of `id` starts under; zeros for none.
    pub(super) fn registered(&self, id: &str) -> Registered {
        self.registrations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .copied()
            .unwrap_or_default()
    }

    /// [`Self::register`] for a patch of one credential, which never starts a new login,
    /// even when a refresh rotates the refresh token.
    pub(super) fn register_patched(&self, before: &Arc<Credential>, after: &Arc<Credential>) {
        let mut registrations = self.registrations.lock().unwrap_or_else(PoisonError::into_inner);
        let kept = registrations
            .get_mut(&before.id)
            .expect("patched credential is registered");
        kept.credential_version += u64::from(credentials_changed(before, after));
    }

    /// The current credential `id` while it is under `registration` (`NotFound` otherwise)
    /// and still at `at`, a revision and credential version (`Stale` otherwise).
    pub(super) fn check_refresh_fence(
        &self,
        id: &str,
        registration: u64,
        at: (u64, u64),
    ) -> Result<Arc<Credential>, PatchError> {
        let inner = self.read();
        let current = inner.creds.iter().find(|c| c.id == id).ok_or(PatchError::NotFound)?;
        let registered = self.registered(id);
        if registered.registration != registration {
            return Err(PatchError::NotFound);
        }
        if at != (current.revision, registered.credential_version) {
            return Err(PatchError::Stale {
                current: current.revision,
            });
        }
        Ok(current.clone())
    }

    /// Registers a change to the set from `before` to `after` (the credentials it
    /// replaced, and the set or the credentials replacing them); called with the change,
    /// under the write lock. Go `Register` gives an auth new to the manager the next
    /// epoch for its ID; `Update` keeps it, and bumps its credential version when its
    /// credentials changed (`updateInternal`, `CredentialsChanged`). A credential that
    /// leaves the set loses its registration (Go `Manager.Remove`).
    pub(super) fn register(&self, before: &[Arc<Credential>], after: &[Arc<Credential>]) {
        let mut registrations = self.registrations.lock().unwrap_or_else(PoisonError::into_inner);
        register_change(&mut registrations, before, after, |id| self.quota_reports.remove(id));
    }
}
