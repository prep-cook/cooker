use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use super::cooldown::{Cooldown, MAX_TRUST_WINDOW, PROBE_HOLD, QuotaKind, Trust, bound, quota_backoff, transient};
use super::distribute::Rotation;
use super::records::{LastError, Quota, Record};
use super::windows::Probes;
use super::{CoolingRules, Member, Observed, Strategy, canonical_model, retry_status};

/// The state behind one [`super::Upstream`] lock: the cooldown, probe, dispatch, token and
/// rotation halves of the old `Scheduler`.
#[derive(Default)]
pub(crate) struct State {
    pub(crate) rotations: HashMap<(String, String), Rotation>,
    /// Mixed-provider round-robin cursors (Go `mixedCursors`).
    pub(crate) cursors: HashMap<(String, String), usize>,
    pub(crate) cooldowns: HashMap<(String, String), Cooldown>,
    /// `soonest-reset` probes by credential, reserved when the probe request is picked
    /// (under the upstream lock, so concurrent picks never probe twice).
    pub(crate) probes: HashMap<String, Probes>,
    /// Bounded windows opened plus probes reserved; each lease carries the value at its
    /// pick ([`Trust::generation`]).
    pub(crate) generation: u32,
    /// Upstream dispatches so far (Go `Manager.executionSeq`).
    pub(crate) dispatched: u64,
    /// Credentials whose refresh after an upstream 401 failed with `invalid_grant` while
    /// the refused tokens were still current, by id, with those tokens' fingerprint and
    /// the words that say why.
    pub(crate) rejected: HashMap<String, (String, &'static str)>,
}

mod results;

impl State {
    /// Old `ready`'s candidate filter: no wait on the member's model key and no rejected
    /// tokens.
    pub(crate) fn is_ready(&self, member: &dyn Member, now: Instant) -> bool {
        self.wait(member.id(), member.model(), now).is_none() && !self.tokens_rejected(member)
    }

    pub fn quota_cooling(&self, cid: &str, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        [model, ""].into_iter().any(|m| {
            self.cooldowns
                .get(&(cid.to_owned(), m.to_owned()))
                .is_some_and(|s| s.quota && s.until(now).is_some())
        })
    }

    pub fn wait(&self, cid: &str, model: &str, now: Instant) -> Option<Duration> {
        let model = canonical_model(model);
        [model, ""]
            .into_iter()
            .filter_map(|model| {
                self.cooldowns
                    .get(&(cid.to_owned(), model.to_owned()))
                    .and_then(|s| s.until(now)?.checked_duration_since(now))
                    .filter(|d| !d.is_zero())
            })
            .max()
    }

    /// Whether a cooldown deadline (not a probe reservation) is ahead for `model`.
    pub fn cooling(&self, cid: &str, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        [model, ""].into_iter().any(|m| {
            self.cooldowns
                .get(&(cid.to_owned(), m.to_owned()))
                .is_some_and(|s| s.deadline > now)
        })
    }

    /// The last failure recorded for this credential and model, if any.
    pub fn last_error(&self, cid: &str, model: &str) -> Option<&Cooldown> {
        let model = canonical_model(model);
        self.cooldowns
            .get(&(cid.to_owned(), model.to_owned()))
            .or_else(|| self.cooldowns.get(&(cid.to_owned(), String::new())))
    }

    pub fn retry_eligible(&self, cid: &str, model: &str, now: Instant) -> bool {
        let model = canonical_model(model);
        // A bounded window or an unanswered probe is not waited for: the probe answers
        // for everyone, and holding requests to the window's end would release them
        // together as a burst of probes.
        [model, ""].into_iter().all(|model| {
            self.cooldowns.get(&(cid.to_owned(), model.to_owned())).is_none_or(|s| {
                let probing = s.trust.probe.is_some_and(|p| p > now);
                !probing && (s.deadline <= now || (retry_status(s.status) && !s.trust.bounded))
            })
        })
    }

    /// [`Self::accept_probe_picked`] for a lease picked just now.
    #[cfg(test)]
    pub fn accept_probe(&mut self, cid: &str, model: &str, now: Instant) {
        self.accept_probe_picked(cid, model, self.generation, now);
    }

    /// The upstream accepted the attempt that probes `model` (a stream's first chunk),
    /// picked at generation `picked`: the ended bounded window has its answer, so other
    /// picks may go through while the stream runs. Only expired bounded entries that
    /// are not newer than the lease change; their count stays until the stream's own
    /// outcome is recorded. When the credential-wide window ended, the model keys that
    /// share its deadline (its copies) are disarmed too; a model's own window is not.
    /// Cost: two lookups, and a scan of the cooldown table only when the credential-wide
    /// window ended.
    pub fn accept_probe_picked(&mut self, cid: &str, model: &str, picked: u32, now: Instant) {
        let model = canonical_model(model);
        let mut credential_window = None;
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(cid.to_owned(), m.to_owned()))
                && s.trust.bounded
                && s.deadline <= now
                && !s.newer_than(picked)
            {
                s.trust.accept();
                if m.is_empty() {
                    credential_window = Some(s.deadline);
                }
            }
        }
        if let Some(ended) = credential_window {
            for ((id, m), s) in &mut self.cooldowns {
                if *id == cid && !m.is_empty() && s.trust.bounded && s.deadline == ended && !s.newer_than(picked) {
                    s.trust.accept();
                }
            }
        }
    }

    /// The generation of a lease picked outside selection (the Antigravity credits
    /// fallback, which runs on credentials selection refused): one that every bounded
    /// window and probe reservation within 2^30 generations of now, before or after, is
    /// newer than. Such a lease answers none of them: a cancelled or successful credits
    /// attempt neither frees another request's probe nor ends a window, which stays with
    /// its own probe.
    pub fn outside_selection_generation(&self) -> u32 {
        self.generation.wrapping_sub(1 << 30)
    }

    /// Reserves the probe of `c` for `model` when its pick ends a bounded window: until
    /// the probe's result is recorded (or [`PROBE_HOLD`] passes), the window's keys keep
    /// cooling, so concurrent requests do not each go upstream. Returns the generation
    /// the pick's lease carries; a reservation takes a new one, so only its own lease's
    /// result frees it. Cost per pick: two lookups.
    pub fn reserve_probe(&mut self, cid: &str, model: &str, now: Instant) -> u32 {
        let model = canonical_model(model);
        let next = self.generation.wrapping_add(1);
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(cid.to_owned(), m.to_owned()))
                && s.trust.bounded
                && s.deadline <= now
            {
                s.trust.probe = now.checked_add(PROBE_HOLD);
                s.trust.generation = next;
                self.generation = next;
            }
        }
        self.generation
    }

    /// Old `admits`, with the route's own strategy and the weight
    /// `Member::weight` supplies.
    pub(crate) fn admits(member: &dyn Member, strategy: Strategy) -> bool {
        strategy != Strategy::WeightedRoundRobin || member.weight() > 0
    }

    /// Records that neither of the credential's tokens can recover without a new sign-in.
    /// Old `reject_tokens` kept the whole credential; this keeps the token fingerprint
    /// ck-provider computes (`Member::tokens`).
    pub(crate) fn reject_tokens(&mut self, id: &str, tokens: &str, why: &'static str) {
        self.rejected.insert(id.to_owned(), (tokens.to_owned(), why));
    }

    /// Whether the credential still holds the tokens [`Self::reject_tokens`] recorded
    /// (old `!credentials_changed(recorded, c)`): the fingerprints are equal.
    pub(crate) fn tokens_rejected(&self, member: &dyn Member) -> bool {
        self.rejection(member.id(), member.tokens()).is_some()
    }

    pub(crate) fn rejection(&self, id: &str, tokens: &str) -> Option<&'static str> {
        let (rejected, why) = self.rejected.get(id)?;
        (rejected == tokens).then_some(*why)
    }

    /// Stamps one upstream dispatch (Go `nextExecutionSeq`).
    pub fn dispatch(&mut self) -> u64 {
        self.dispatched += 1;
        self.dispatched
    }

    /// Clears every cooldown of one credential (Go `ResetQuota`), returning the models
    /// that were cooling.
    pub fn reset(&mut self, id: &str) -> Vec<String> {
        let mut models: Vec<String> = self
            .cooldowns
            .keys()
            .filter(|(cid, _)| cid == id)
            .map(|(_, m)| m.clone())
            .collect();
        self.cooldowns.retain(|(cid, _), _| cid != id);
        self.probes.remove(id);
        models.sort();
        models
    }

    /// Go `cooldownStateRecordsForAuthLocked`: one record per live cooldown of `c`, by
    /// model (the credential-wide quota is the model-less record).
    pub fn records(&self, cid: &str, provider: &str, now: Instant, wall: SystemTime) -> Vec<Record> {
        let mut out: Vec<Record> = self
            .cooldowns
            .iter()
            .filter(|((id, _), state)| *id == cid && state.deadline > now)
            .map(|((_, model), state)| {
                let at = wall + (state.deadline - now);
                // Go's recovery time is the stated reset; the probe time is the retry. An
                // upstream can state one the wall clock cannot hold.
                let recover = state
                    .trust
                    .stated
                    .filter(|r| state.trust.bounded && *r > state.deadline)
                    .map_or(Some(at), |r| wall.checked_add(r - now));
                let reason = match (model.is_empty() || state.credential, state.quota, state.status) {
                    (true, true, _) => "credential_quota".to_owned(),
                    (false, true, 429) => "quota".to_owned(),
                    (false, true, _) => "cloudflare challenge".to_owned(),
                    (_, false, _) => state.error.clone(),
                };
                Record {
                    provider: provider.trim().to_owned(),
                    auth_id: cid.to_owned(),
                    model: model.clone(),
                    status: "cooling".into(),
                    next_retry_after: Some(at),
                    quota: if state.quota {
                        Quota {
                            exceeded: true,
                            reason: reason.clone(),
                            next_recover_at: recover,
                            backoff_level: state.level,
                            observed_at: None,
                            trust_windows: Some(state.trust.window.map_or(0, |w| w.saturating_add(1))),
                        }
                    } else {
                        Quota::default()
                    },
                    reason,
                    last_error: Some(LastError {
                        message: state.error.clone(),
                        http_status: u32::from(state.status),
                        ..LastError::default()
                    }),
                    updated_at: Some(state.since),
                }
            })
            .collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// Go `restoreCooldownRecordLocked` for one live record of `c`. A model-less record
    /// restores the credential-wide quota; other model-less records aggregate the model
    /// records (Go recomputes them) and apply only when `c` has no model records.
    pub fn restore(
        &mut self,
        cid: &str,
        record: &Record,
        has_model_records: bool,
        cap: Duration,
        now: Instant,
        wall: SystemTime,
    ) -> bool {
        // Go blocks until the later of the retry deadline and, for a quota state, the
        // quota recovery time (`availabilityBlock`); one deadline here.
        // Go restores only records whose retry deadline is still ahead.
        let Some(retry) = record.next_retry_after.filter(|at| *at > wall) else {
            return false;
        };
        let model = record.model.trim();
        if model.is_empty() && has_model_records && record.quota.reason != "credential_quota" {
            return false;
        }
        let (remaining, trust) = restored_window(record, retry, cap, now, wall);
        if remaining.is_zero() {
            return false;
        }
        let key = (cid.to_owned(), canonical_model(model).to_owned());
        let entry = restored_entry(record, now + remaining, trust, wall);
        self.insert_restored(key, entry, now);
        true
    }

    /// Installs a restored entry, merged with what the key already holds.
    fn insert_restored(&mut self, key: (String, String), mut entry: Cooldown, now: Instant) {
        // Go `mergeModelState` keeps the live state's watermark.
        entry.recorded = self.cooldowns.get(&key).map_or(0, |prev| prev.recorded);
        let prev = self.cooldowns.get(&key).filter(|prev| prev.deadline > now);
        let prev_wins = prev.is_some_and(|p| p.deadline > entry.deadline);
        entry.deadline = prev.map_or(entry.deadline, |prev| prev.deadline.max(entry.deadline));
        // A live quota block under the entry this merges with stays: a record saved while
        // a 401 answered a quota is the 401's alone.
        let quota_under = prev.and_then(|p| p.quota_block(now));
        // With bounded trust on either side, provenance and the quota classification come
        // from the entry that supplies the deadline, and the counts merge. Without it the
        // merge is Go's.
        if let Some(prev) = prev.filter(|p| p.trust != Trust::default() || entry.trust != Trust::default()) {
            let window = prev.trust.window.max(entry.trust.window);
            if prev_wins {
                entry.trust = Trust {
                    probe: None,
                    ..prev.trust
                };
                (entry.quota, entry.status, entry.credential) = (prev.quota, prev.status, prev.credential);
                entry.quota_kind = prev.quota_kind;
            }
            entry.trust.window = window;
        }
        // A bounded window this restore installs is newer than every lease in flight (a
        // restore also runs while serving, when `save-cooldown-status` turns on or its
        // directory moves); a live window it keeps keeps its generation.
        if entry.trust.bounded && !prev_wins {
            self.generation = self.generation.wrapping_add(1);
            entry.trust.generation = self.generation;
        }
        entry.quota_kind = entry.quota_kind.filter(|_| entry.quota);
        entry.quota_under = quota_under.filter(|_| !entry.quota);
        self.cooldowns.insert(key, entry);
    }

    /// Go `clearDisabledCooldownStates`: drops cooldowns of credentials that are disabled
    /// or whose cooling the policy disables. Returns whether anything was cleared.
    pub fn clear_disabled(&mut self, credentials: &[(&str, bool)]) -> bool {
        let before = self.cooldowns.len();
        self.cooldowns
            .retain(|(id, _), _| credentials.iter().find(|(c, _)| *c == id).is_none_or(|(_, off)| !off));
        self.cooldowns.len() != before
    }

    pub fn reconcile(&mut self, credentials: &[&str]) {
        self.cooldowns.retain(|(id, _), _| credentials.contains(&id.as_str()));
        self.probes.retain(|id, _| credentials.contains(&id.as_str()));
        self.rejected.retain(|id, _| credentials.contains(&id.as_str()));
    }
}

/// How long a record still cools, and the trust it restores with.
fn restored_window(
    record: &Record,
    retry: SystemTime,
    cap: Duration,
    now: Instant,
    wall: SystemTime,
) -> (Duration, Trust) {
    let recover = record.quota.next_recover_at.filter(|_| record.quota.exceeded);
    let saved = record.quota.trust_windows.map(|n| n.min(MAX_TRUST_WINDOW + 1));
    let since = |at: SystemTime| at.duration_since(wall).unwrap_or_default();
    match (record.quota.exceeded && !cap.is_zero(), saved) {
        // Written by cooker: the saved retry is the deadline, as it is, whatever
        // set it (a bounded window, a trusted reset, or a longer cooldown from another
        // cause that a credential-wide quota marked), so a restart never cuts or
        // escalates it. A stated reset after the retry marks a bounded window.
        (true, Some(spent)) => {
            let stated = recover.filter(|r| *r > retry).map(|r| now + since(r));
            let trust = Trust {
                window: spent.checked_sub(1),
                generation: 0,
                bounded: stated.is_some(),
                accepted: false,
                stated,
                probe: None,
            };
            (since(retry), trust)
        }
        // A Go record, or one from before the bound: Go's deadline gets the first
        // bound. Go's `backoff_level` keeps its meaning and does not raise it.
        (true, None) => {
            let at = recover.map_or(retry, |r| retry.max(r));
            match bound(since(at), cap, None) {
                Some((bound, window)) => (
                    bound,
                    Trust {
                        window: Some(window),
                        generation: 0,
                        bounded: true,
                        accepted: false,
                        stated: Some(now + since(at)),
                        probe: None,
                    },
                ),
                None => (since(at), Trust::default()),
            }
        }
        (false, _) => (since(recover.map_or(retry, |r| retry.max(r))), Trust::default()),
    }
}

/// The cooldown a record alone describes.
fn restored_entry(record: &Record, deadline: Instant, trust: Trust, wall: SystemTime) -> Cooldown {
    let error = record.last_error.clone().unwrap_or_default();
    let status = match error.http_status {
        0 if record.quota.exceeded => 429,
        s => u16::try_from(s).unwrap_or(0),
    };
    let reason = match record.quota.reason.as_str() {
        "credential_quota" => "credential_quota",
        "cloudflare challenge" => "cloudflare challenge",
        _ => "quota",
    };
    Cooldown {
        deadline,
        level: record.quota.backoff_level,
        status,
        quota: record.quota.exceeded,
        error: if error.message.is_empty() {
            record.reason.clone()
        } else {
            error.message
        },
        since: record.updated_at.unwrap_or(wall),
        credential: !record.model.trim().is_empty() && record.quota.reason == "credential_quota",
        trust,
        quota_kind: record.quota.exceeded.then_some(QuotaKind { status, reason }),
        quota_under: None,
        recorded: 0,
    }
}

/// Time left until a bounded cooldown's stated reset, while it is ahead.
fn recover_after(s: &Cooldown, now: Instant) -> Option<Duration> {
    let stated = s
        .trust
        .stated
        .filter(|r| s.trust.bounded && *r > now && *r > s.deadline)?;
    Some(stated - now)
}

/// One active cooldown for management views (additive read API). `model` is empty for
/// a credential-wide cooldown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownState {
    pub model: String,
    /// Until the next attempt (zero once a bounded window ended and the next request
    /// probes the account).
    pub remaining: Duration,
    /// Until the upstream's stated reset, when the bound cut it (cooker only).
    pub recover_in: Option<Duration>,
    pub level: u32,
    pub status: u16,
    pub quota: bool,
}

impl State {
    /// Unexpired cooldowns of one credential, model keys sorted, credential-wide first.
    pub(crate) fn cooldowns_of(&self, id: &str, now: Instant) -> Vec<CooldownState> {
        let mut out: Vec<CooldownState> = self
            .cooldowns
            .iter()
            .filter(|((cid, _), s)| cid == id && (s.deadline > now || recover_after(s, now).is_some()))
            .map(|((_, model), s)| CooldownState {
                model: model.clone(),
                remaining: s.deadline.saturating_duration_since(now),
                recover_in: recover_after(s, now),
                level: s.level,
                status: s.status,
                quota: s.quota,
            })
            .collect();
        out.sort_by(|a, b| a.model.cmp(&b.model));
        out
    }

    /// Clears every cooldown of one credential; returns the model keys that had one.
    pub(crate) fn reset_cooldowns(&mut self, id: &str) -> Vec<String> {
        let mut models: Vec<String> = self
            .cooldowns
            .keys()
            .filter(|(cid, model)| cid == id && !model.is_empty())
            .map(|(_, model)| model.clone())
            .collect();
        models.sort();
        self.cooldowns.retain(|(cid, _), _| cid != id);
        // A reset credential is probed again under `soonest-reset`; affinity is kept.
        self.probes.remove(id);
        models
    }

    /// The unauthorized part of Go `BindCodexSIWC`: the 401 cooldowns of one
    /// credential are dropped, except that a quota block still live under one stays, as
    /// a quota cooldown again with its quota reason (Go clears only `LastError` and keeps
    /// the retry time). Returns whether anything changed.
    ///
    /// Model keys match like `clearUnauthorizedModelStates` (a 401, or "unauthorized" in
    /// the status message, which is the error here); the credential-wide key like
    /// `isUnauthorizedError`. Go also matches the error code `unauthorized`, which
    /// cooldowns do not keep.
    pub(crate) fn clear_unauthorized(&mut self, id: &str, now: Instant) -> bool {
        self.rejected.remove(id);
        let mut changed = false;
        self.cooldowns.retain(|(cid, model), c| {
            let error = c.error.to_ascii_lowercase();
            let unauthorized = c.status == 401
                || error.contains("status 401")
                || error.contains("401 unauthorized")
                || (!model.is_empty() && error.contains("unauthorized"));
            if cid != id || !unauthorized {
                return true;
            }
            changed = true;
            let Some((end, kind)) = c.quota_block(now) else {
                return false;
            };
            c.quota = true;
            c.quota_kind = Some(kind);
            c.quota_under = None;
            c.deadline = c.deadline.max(end);
            c.status = kind.status;
            // Go clears `LastError` and puts the quota reason in a status message that
            // names the failure.
            if error.contains("unauthorized") {
                c.error = kind.reason.into();
            }
            true
        });
        changed
    }
}
