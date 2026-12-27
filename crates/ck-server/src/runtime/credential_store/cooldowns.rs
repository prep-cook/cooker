//! Cooldown persistence, restore and reset.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use ck_provider::candidate::{Rules, credentials_changed};
use ck_provider::credential::Credential;
use ck_utils::cooldown;

use super::CredentialStore;

/// A ck-quota upstream record as the ck-utils cooldown store saves it (both are the
/// baseline `cooldown_store::Record`, field for field).
fn stored(record: ck_quota::upstream::Record) -> cooldown::Record {
    let ck_quota::upstream::Record {
        provider,
        auth_id,
        model,
        status,
        next_retry_after,
        reason,
        quota,
        last_error,
        updated_at,
    } = record;
    cooldown::Record {
        provider,
        auth_id,
        model,
        status,
        next_retry_after,
        reason,
        quota: cooldown::Quota {
            exceeded: quota.exceeded,
            reason: quota.reason,
            next_recover_at: quota.next_recover_at,
            backoff_level: quota.backoff_level,
            observed_at: quota.observed_at,
            trust_windows: quota.trust_windows,
        },
        last_error: last_error.map(|e| cooldown::LastError {
            code: e.code,
            message: e.message,
            retryable: e.retryable,
            http_status: e.http_status,
        }),
        updated_at,
    }
}

/// A saved cooldown record as ck-quota restores it.
fn restored(record: &cooldown::Record) -> ck_quota::upstream::Record {
    use ck_quota::upstream as records;
    records::Record {
        provider: record.provider.clone(),
        auth_id: record.auth_id.clone(),
        model: record.model.clone(),
        status: record.status.clone(),
        next_retry_after: record.next_retry_after,
        reason: record.reason.clone(),
        quota: records::Quota {
            exceeded: record.quota.exceeded,
            reason: record.quota.reason.clone(),
            next_recover_at: record.quota.next_recover_at,
            backoff_level: record.quota.backoff_level,
            observed_at: record.quota.observed_at,
            trust_windows: record.quota.trust_windows,
        },
        last_error: record.last_error.as_ref().map(|e| records::LastError {
            code: e.code.clone(),
            message: e.message.clone(),
            retryable: e.retryable,
            http_status: e.http_status,
        }),
        updated_at: record.updated_at,
    }
}

pub(super) struct CooldownSaving {
    save: bool,
    records: Option<Vec<cooldown::Record>>,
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
    pub fn set_cooldown_backend(&self, backend: Arc<dyn cooldown::Backend>) {
        *self.cooldown_write.lock().unwrap_or_else(PoisonError::into_inner) =
            Some(cooldown::Writer::new(backend.clone()));
        *self.cooldown_backend.write().unwrap_or_else(PoisonError::into_inner) = Some(backend);
        self.restore_cooldowns();
    }

    fn cooldown_backend(&self) -> Option<Arc<dyn cooldown::Backend>> {
        self.cooldown_backend
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Go `RestoreCooldownStates`, while saving is on: live records of live credentials whose
    /// cooling is enabled, then a rewrite that drops everything else.
    fn restore_cooldowns(&self) {
        if !self.saves_cooldowns() {
            return;
        }
        let Some(records) = self.load_cooldowns() else { return };
        let rules = self.rules();
        self.restore_cooldown_records(&records, &self.read().creds, &rules);
        self.persist_cooldowns();
    }

    fn load_cooldowns(&self) -> Option<Vec<cooldown::Record>> {
        let backend = self.cooldown_backend()?;
        match backend.load() {
            Ok(records) => Some(records),
            Err(error) => {
                tracing::warn!(%error, "failed to restore cooldown state");
                None
            }
        }
    }

    fn restore_cooldown_records(&self, records: &[cooldown::Record], creds: &[Arc<Credential>], rules: &Rules) {
        if records.is_empty() {
            return;
        }
        let upstream = self.control.selector().upstream();
        let (now, wall) = (self.now(), self.wall());
        for record in records {
            let Some(c) = creds.iter().find(|c| c.id == record.auth_id.trim()) else {
                continue;
            };
            if c.disabled || rules.cooling_disabled(c) {
                continue;
            }
            let has_models = records
                .iter()
                .any(|r| r.auth_id.trim() == c.id && !r.model.trim().is_empty());
            upstream.restore(&c.id, &restored(record), has_models, now, wall);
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
                .filter(|c| !c.disabled && !rules.cooling_disabled(c))
                .flat_map(|c| upstream.records(&c.id, &c.provider, now, wall))
                .map(stored)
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
            let flags: Vec<(&str, bool)> = inner
                .creds
                .iter()
                .map(|c| (c.id.as_str(), c.disabled || rules.cooling_disabled(c)))
                .collect();
            self.control.selector().upstream().clear_disabled(&flags)
        };
        if cleared {
            self.persist_cooldowns();
        }
    }

    /// Clears the cooldowns of one credential (Go `Manager.ResetQuota`); returns the
    /// model keys that were cooling.
    pub fn reset_cooldowns(&self, id: &str) -> Vec<String> {
        let upstream = self.control.selector().upstream();
        let had = !upstream.cooldowns_of(id, self.now()).is_empty();
        let models = upstream.reset_cooldowns(id);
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
