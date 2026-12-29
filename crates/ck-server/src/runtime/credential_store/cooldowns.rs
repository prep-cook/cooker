//! Cooldown persistence, restore and reset.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ck_provider::candidate::{Rules, credentials_changed};
use ck_provider::credential::Credential;
use ck_quota::upstream::Record;

use super::{Backend, CredentialStore, Writer};

pub(super) struct CooldownSaving {
    save: bool,
    records: Option<Vec<Record>>,
}

impl CredentialStore {
    /// Turns the saving of cooldowns on or off: the saved ones are restored when it goes on,
    /// and the live ones saved a last time when it goes off.
    pub fn set_save_cooldowns(&self, save: bool) {
        let rules = self.rules();
        let Some(change) = self.prepare_cooldown_saving(save, &rules) else {
            return;
        };
        let rewrite = self.apply_cooldown_saving(change, &self.read().creds, &rules);
        if rewrite {
            self.persist_cooldowns();
        }
    }

    /// Read or queue the saved state before taking the credential set's write lock.
    pub(super) fn prepare_cooldown_saving(&self, save: bool, rules: &Rules) -> Option<CooldownSaving> {
        if save == self.saves_cooldowns() {
            return None;
        }
        let records = if save {
            self.load_cooldowns()
        } else {
            self.persist_cooldowns_using(rules);
            None
        };
        Some(CooldownSaving { save, records })
    }

    /// Apply the change to the fenced credential set. A loaded snapshot needs a rewrite.
    pub(super) fn apply_cooldown_saving(
        &self,
        change: CooldownSaving,
        creds: &[Arc<Credential>],
        rules: &Rules,
    ) -> bool {
        self.save_cooldowns.store(change.save, Ordering::Relaxed);
        if let Some(records) = change.records {
            self.restore_cooldown_records(&records, creds, rules);
            return true;
        }
        false
    }

    pub(super) fn saves_cooldowns(&self) -> bool {
        self.save_cooldowns.load(Ordering::Relaxed)
    }

    /// Restores cooldowns from the backend when persistence is enabled.
    pub fn set_cooldown_backend(&self, backend: Arc<dyn Backend>) {
        *self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner) = Some(Writer::new(backend.clone()));
        *self.cooldown_backend.write().unwrap_or_else(PoisonError::into_inner) = Some(backend);
        self.restore_cooldowns();
    }

    fn cooldown_backend(&self) -> Option<Arc<dyn Backend>> {
        self.cooldown_backend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Rewrite the snapshot after restoring it to drop obsolete records.
    fn restore_cooldowns(&self) {
        if !self.saves_cooldowns() {
            return;
        }
        let Some(records) = self.load_cooldowns() else { return };
        let rules = self.rules();
        self.restore_cooldown_records(&records, &self.read().creds, &rules);
        self.persist_cooldowns();
    }

    fn load_cooldowns(&self) -> Option<Vec<Record>> {
        let backend = self.cooldown_backend()?;
        match backend.load() {
            Ok(records) => Some(records),
            Err(error) => {
                tracing::warn!(%error, "failed to restore cooldown state");
                None
            }
        }
    }

    fn restore_cooldown_records(&self, records: &[Record], creds: &[Arc<Credential>], rules: &Rules) {
        if records.is_empty() {
            return;
        }
        let upstream = self.control.selector().upstream();
        let (now, wall) = (self.now(), self.wall());
        for record in records {
            let Some(c) = creds.iter().find(|c| c.id == record.auth_id.trim()) else {
                continue;
            };
            if c.disabled || (rules.cooling_disabled(c) && !record.forced) {
                continue;
            }
            upstream.restore(&c.id, record, now, wall);
        }
    }

    /// Persists the live cooldowns through the configured backend.
    pub fn persist_cooldowns(&self) {
        self.persist_cooldowns_using(&self.rules());
    }

    fn persist_cooldowns_using(&self, rules: &Rules) {
        if !self.saves_cooldowns() {
            return;
        }
        let writer = self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner);
        let wall = self.wall();
        let mut records = {
            let inner = self.read();
            let upstream = self.control.selector().upstream();
            let now = self.now();
            inner
                .creds
                .iter()
                .filter(|c| !c.disabled)
                .flat_map(|c| {
                    let cooling_off = rules.cooling_disabled(c);
                    upstream
                        .records(&c.id, &c.provider, now, wall)
                        .into_iter()
                        .filter(move |record| !cooling_off || record.forced)
                })
                .collect::<Vec<_>>()
        };
        records.sort_by(|a, b| (&a.provider, &a.auth_id, &a.model).cmp(&(&b.provider, &b.auth_id, &b.model)));
        if let Some(writer) = &*writer {
            writer.save(records, wall);
        }
    }

    #[cfg(test)]
    pub(super) fn flush_cooldowns(&self) {
        if let Some(writer) = &*self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner) {
            writer.flush();
        }
    }

    /// Go `updateInternalLocked` for a credential a reload, save or import
    /// replaced with other tokens or another API key (`CredentialsChanged`), enabled
    /// before and after, and for a Claude login that is enabled again: its unauthorized
    /// cooldowns and its refused tokens are forgotten, so it is selectable and refreshed
    /// at once, and every other cooldown (a model's 429, a live credential quota) stays.
    /// Called with the change, under the write lock; returns whether anything was
    /// cleared, for the caller to persist.
    pub(super) fn clear_replaced_unauthorized(&self, before: &[Arc<Credential>], after: &[Arc<Credential>]) -> bool {
        let replaced: Vec<&str> = after
            .iter()
            .filter(|next| {
                before.iter().find(|c| c.id == next.id).is_some_and(|old| {
                    if ck_provider::antigravity::handles(&old.provider) && credentials_changed(old, next) {
                        self.clear_verification(&old.id);
                    }
                    // Enabling is how a person says a held account is free again.
                    !next.disabled
                        && if old.disabled {
                            next.provider == "claude"
                        } else {
                            credentials_changed(old, next)
                        }
                })
            })
            .map(|c| c.id.as_str())
            .collect();
        if replaced.is_empty() {
            return false;
        }
        let upstream = self.control.selector().upstream();
        let now = self.now();
        let mut cleared = false;
        for id in replaced {
            cleared |= upstream.clear_unauthorized(id, now);
        }
        cleared
    }

    /// Go `clearDisabledCooldownStates` after a policy change.
    pub(crate) fn clear_disabled_cooldowns(&self) {
        let rules = self.rules();
        let cleared = {
            let inner = self.read();
            let flags: Vec<_> = inner
                .creds
                .iter()
                .map(|c| (c.id.as_str(), c.disabled, rules.cooling_disabled(c)))
                .collect();
            self.control.selector().upstream().clear_disabled(&flags)
        };
        if cleared {
            self.persist_cooldowns();
        }
    }

    /// Clears the cooldowns of one credential, whose session bindings stay; returns the
    /// model keys that were cooling.
    pub fn reset_cooldowns(&self, id: &str) -> Vec<String> {
        let upstream = self.control.selector().upstream();
        let had = !upstream.cooldowns_of(id, self.now()).is_empty();
        let models = upstream.reset_cooldowns(id);
        self.clear_verification(id);
        if had {
            // Go `ResetQuota` persists the cleared state.
            self.persist_cooldowns();
        }
        models
    }

    /// The recovery Go runs after a token refresh and after `BindCodexSIWC` saves a
    /// binding: an enabled credential's unauthorized cooldowns are cleared and persisted,
    /// live quota blocks stay. Go also forgets the rejected access token; here a pending
    /// unauthorized refresh keys on the revision, which the new tokens replaced.
    pub fn recover_unauthorized(&self, id: &str) {
        if self.get(id).is_none_or(|c| c.disabled) {
            return;
        }
        let cleared = self
            .control
            .selector()
            .upstream()
            .clear_unauthorized(id, Instant::now());
        if cleared {
            self.persist_cooldowns();
        }
    }
}
