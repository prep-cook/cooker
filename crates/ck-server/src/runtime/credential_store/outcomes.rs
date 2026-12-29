//! Dispatch fences, rejected tokens and the results of attempts.

use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use ck_data_control::select::Outcome;
use ck_provider::candidate::{credentials_changed, token_fingerprint};
use ck_provider::credential::Credential;
use ck_provider::exec::ExecError;

use super::{
    AttemptStats, CredentialActivity, CredentialStore, RECENT_BUCKET_SECONDS, RECENT_BUCKETS,
    registration::effective_access_token,
};

/// The status message of a credential that needs a new sign-in.
const SIGN_IN_NEEDED: &str = "unauthorized (refresh token invalid)";
/// The status message of a credential whose account the upstream holds.
const ON_HOLD: &str = "unauthorized (account on hold)";

impl CredentialStore {
    pub(crate) fn verification_url(&self, id: &str) -> Option<String> {
        self.verification
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    pub(super) fn clear_verification(&self, id: &str) {
        self.verification
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(id);
    }

    pub(crate) fn note_verification(&self, c: &Credential, url: String) {
        let inner = self.read();
        if inner
            .creds
            .iter()
            .any(|live| live.id == c.id && live.revision == c.revision)
        {
            self.verification
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(c.id.clone(), url);
        }
    }

    /// The dispatch fence: the selected revision still exists and is not disabled or
    /// rejected (including an unreconciled OAuth grant). Mark the dispatch before any
    /// network I/O, without holding the store lock over an await.
    pub(crate) fn can_dispatch(&self, credential: &Credential) -> bool {
        let inner = self.read();
        inner
            .creds
            .iter()
            .any(|c| c.id == credential.id && c.revision == credential.revision && !c.disabled)
            && !self.tokens_rejected(credential)
            && !self.suspending(credential)
    }

    /// Notes the failure of the refresh sent for `sent`. `refused` is the credential as an
    /// upstream refused it with a 401, if one did; a refusal that only a person can end
    /// counts without that.
    pub(crate) fn note_refresh_failure(
        &self,
        refused: Option<&Credential>,
        sent: &Credential,
        registration: u64,
        error: &ExecError,
    ) {
        let needs_person = ck_provider::oauth::needs_person(error).is_some();
        if let Some(refused) = refused.or(needs_person.then_some(sent)) {
            self.reject_refused(refused, registration, error);
        }
    }

    /// Records that `refused`, the credential a refresh was sent for, can no longer
    /// recover, when `error` (that refresh's) is invalid_grant or needs a person and the
    /// store still holds it with the same tokens (Go `accessTokenRejected`; an
    /// invalid_grant of unknown cause also needs a non-empty access token, a cause that
    /// needs a person does not), under the registration the refresh started under
    /// (`registration`, Go `RegistrationEpoch`), so a credential removed and imported
    /// again while the exchange ran is not rejected. Checked and recorded under the
    /// store's read lock, so a replacement or removal lands entirely before or after.
    pub(crate) fn reject_refused(&self, refused: &Credential, registration: u64, error: &ExecError) -> bool {
        let cause = ck_provider::oauth::needs_person(error);
        let text = String::from_utf8_lossy(&error.body);
        if cause.is_none() && !ck_provider::classify::is_refused_grant(error.status, &text) {
            return false;
        }
        let why = match cause {
            Some(ck_provider::oauth::ACCOUNT_ON_HOLD) => ON_HOLD,
            _ => SIGN_IN_NEEDED,
        };
        let inner = self.read();
        let Some(current) = inner.creds.iter().find(|c| c.id == refused.id) else {
            return false;
        };
        let token = effective_access_token(refused);
        if current.disabled
            || self.registered(&current.id).registration != registration
            || (token.is_empty() && cause.is_none())
            || effective_access_token(current) != token
            || credentials_changed(refused, current)
        {
            return false;
        }
        self.control
            .selector()
            .upstream()
            .reject_tokens(&current.id, &token_fingerprint(current), why);
        true
    }

    /// Whether `c`'s tokens were refused for good (ck-quota `Upstream::tokens_rejected`).
    pub fn tokens_rejected(&self, c: &Credential) -> bool {
        self.rejection(c).is_some()
    }

    /// The status message of a credential whose tokens were refused for good.
    pub fn rejection(&self, c: &Credential) -> Option<&'static str> {
        self.refusal(c)
            .or_else(|| self.grant_blocks(c).then_some(SIGN_IN_NEEDED))
    }

    pub(super) fn tokens_refused(&self, c: &Credential) -> bool {
        self.refusal(c).is_some()
    }

    fn refusal(&self, c: &Credential) -> Option<&'static str> {
        self.control
            .selector()
            .upstream()
            .rejection(&c.id, &token_fingerprint(c))
    }

    /// Attempts finished so far, by outcome.
    pub fn stats(&self) -> AttemptStats {
        let get = |i: usize| self.stats[i].load(Ordering::Relaxed);
        AttemptStats {
            success: get(0),
            failure: get(1),
            cancelled: get(2),
        }
    }

    /// The store's half of one attempt's result: the outcome counters and activity, then,
    /// while the credential is still at the revision the attempt used, `select` (the flow's
    /// [`ck_data_control::select::Selector::record`], old `record_dispatched` and
    /// `session_result`), the 401 that schedules a background Codex refresh, the cooldown
    /// persistence when this credential's records changed, and the credential's
    /// normalization. For an applied failure that `errors` subscribers wait for, returns the
    /// credential's cooldown records after it; the lease publishes Go's error event
    /// (`publishErrorEvent`) from them once the locks are released.
    pub fn record_result(
        self: &Arc<Self>,
        credential: &Arc<Credential>,
        outcome: &Outcome,
        select: impl FnOnce(),
    ) -> Option<Vec<ck_quota::upstream::Record>> {
        let slot = match outcome {
            Outcome::Success => 0,
            Outcome::Failure(_) | Outcome::Neutral(_) => 1,
            Outcome::Cancelled => 2,
        };
        self.stats[slot].fetch_add(1, Ordering::Relaxed);
        if !matches!(outcome, Outcome::Cancelled) {
            self.note_activity(&credential.id, matches!(outcome, Outcome::Success));
        }
        let inner = self.read();
        let suspended = matches!(outcome, Outcome::Failure(failure) if failure.terms_violation)
            && self.hold_suspended(&inner.creds, credential);
        // Outcomes from credentials deleted/re-created during an attempt must not
        // poison the replacement. Metadata edits likewise invalidate stale results.
        if !inner
            .creds
            .iter()
            .any(|c| c.id == credential.id && c.revision == credential.revision)
        {
            drop(inner);
            if suspended {
                self.queue_suspension(credential);
            }
            return None;
        }
        let (now, wall) = (self.now(), self.wall());
        let persist = self.saves_cooldowns();
        let upstream = self.control.selector().upstream();
        let before = persist.then(|| upstream.records(&credential.id, &credential.provider, now, wall));
        select();
        if matches!(outcome, Outcome::Success) && ck_provider::antigravity::handles(&credential.provider) {
            self.clear_verification(&credential.id);
        }
        let failed = matches!(outcome, Outcome::Failure(_) | Outcome::Neutral(_))
            && self.error_events.get().is_some_and(|queue| queue.wants_errors());
        let failed = failed.then(|| upstream.records(&credential.id, &credential.provider, now, wall));
        // Go MarkResult: a 401 that cools the credential schedules a background
        // refresh of the rejected token (feb63984; the runtime checks for a refresh
        // credential). A forced cooldown counts even on a request-scoped 401.
        // ponytail: Codex only for now; other providers (Claude's included) still
        // refresh after a 401 inline only, until the post-replay port.
        let rejected = matches!(outcome, Outcome::Failure(failure)
            if credential.provider == "codex" && failure.go_status == 401 && failure.action.cooldown);
        // Go MarkResult persists only when this credential's cooldown records changed.
        let changed =
            before.is_some_and(|before| before != upstream.records(&credential.id, &credential.provider, now, wall));
        // Keep the revision read locked through publication of its pending marker so
        // a late outcome cannot overwrite a replacement's 401.
        if rejected {
            let mut state = self.unauthorized.lock().unwrap_or_else(PoisonError::into_inner);
            let revision = credential.revision;
            // Go sets `NextRefreshAfter` only when none is pending.
            if state.pending.get(&credential.id).is_none_or(|(r, _)| *r != revision) {
                state.pending.insert(credential.id.clone(), (revision, now));
                self.unauthorized_noted.send_replace(());
            }
        }
        drop(inner);
        if changed {
            self.persist_cooldowns();
        }
        if suspended {
            self.queue_suspension(credential);
        } else {
            self.queue_persist_credential(credential);
        }
        failed
    }

    fn note_activity(&self, id: &str, success: bool) {
        let bucket = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64 / RECENT_BUCKET_SECONDS);
        let mut all = self.activity.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = all.entry(id.to_owned()).or_default();
        if success {
            entry.success += 1;
        } else {
            entry.failed += 1;
        }
        match entry.recent.last_mut() {
            Some(last) if last.0 == bucket => {
                if success {
                    last.1 += 1;
                } else {
                    last.2 += 1;
                }
            }
            _ => entry.recent.push((bucket, u64::from(success), u64::from(!success))),
        }
        entry.recent.retain(|(b, _, _)| bucket - b < RECENT_BUCKETS as i64);
    }

    /// Counters for one credential; zero when it has served nothing yet.
    pub fn activity(&self, id: &str) -> CredentialActivity {
        self.activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id)
            .cloned()
            .unwrap_or_default()
    }
}
