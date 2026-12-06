// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs
// (Scheduler's cooldown, probe, dispatch and token state :715-745; quota_cooling ..
// reserve_probe :858-984; admits, reject_tokens, tokens_rejected :1294-1311; dispatch,
// record_dispatched, apply, extend_siblings, reset :1330-1726; records .. clear_unauthorized
// :1728-2043). The session-affinity and LCP halves of `Scheduler` moved to ck-data-control's
// `Selector`. Body changes are listed in verification.md (slice-2 track S): the credential
// is its id (`c.id` -> `cid`), `Outcome`/`ExecError` became `Observed` (ck-provider
// classifies the error first), `Policy` became `CoolingRules`, and reset/reconcile no longer
// touch the bindings.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime};

use super::cooldown::{Cooldown, MAX_TRUST_WINDOW, PROBE_HOLD, QuotaKind, Trust, bound, quota_backoff, transient};
use super::distribute::Rotation;
use super::records::{LastError, Quota, Record};
use super::windows::Probes;
use super::{CoolingRules, Member, Observed, Strategy, canonical_model, retry_status};

/// The state behind one [`super::Upstream`] lock: the cooldown, probe, dispatch, token and
/// rotation halves of the old `Scheduler` (scheduler.rs:715-745).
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
    /// the refused tokens were still current, by id, with those tokens' fingerprint.
    pub(crate) rejected: HashMap<String, String>,
}

impl State {
    /// Old `ready`'s candidate filter (runtime/state.rs:1435-1438): no wait on the
    /// member's model key and no rejected tokens.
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

    /// Old `admits` (scheduler.rs:1294-1296), with the route's own strategy and the weight
    /// `Member::weight` supplies.
    pub(crate) fn admits(member: &dyn Member, strategy: Strategy) -> bool {
        strategy != Strategy::WeightedRoundRobin || member.weight() > 0
    }

    /// Records that neither of the credential's tokens can recover without a new sign-in.
    /// Old `reject_tokens` kept the whole credential; this keeps the token fingerprint
    /// ck-provider computes (`Member::tokens`).
    pub(crate) fn reject_tokens(&mut self, id: &str, tokens: &str) {
        self.rejected.insert(id.to_owned(), tokens.to_owned());
    }

    /// Whether the credential still holds the tokens [`Self::reject_tokens`] recorded
    /// (old `!credentials_changed(recorded, c)`): the fingerprints are equal.
    pub(crate) fn tokens_rejected(&self, member: &dyn Member) -> bool {
        self.rejected_tokens(member.id(), member.tokens())
    }

    pub(crate) fn rejected_tokens(&self, id: &str, tokens: &str) -> bool {
        self.rejected.get(id).is_some_and(|r| r == tokens)
    }

    /// Stamps one upstream dispatch (Go `nextExecutionSeq`).
    pub fn dispatch(&mut self) -> u64 {
        self.dispatched += 1;
        self.dispatched
    }

    /// Applies one attempt's outcome (Go `MarkResult`). `picked` is the generation its
    /// lease was picked at ([`Self::reserve_probe`]): a bounded window or probe
    /// reservation newer than that is not answered by it. `seq` is its dispatch stamp
    /// ([`Self::dispatch`], 0 when unknown): a success leaves alone a live cooldown that
    /// a failure recorded after the dispatch (Go 35af74f9).
    #[allow(clippy::too_many_arguments)]
    pub fn record_dispatched(
        &mut self,
        cid: &str,
        model: &str,
        outcome: &Observed,
        policy: &CoolingRules,
        picked: u32,
        seq: u64,
        now: Instant,
    ) {
        let model = canonical_model(model);
        self.apply(cid, model, outcome, policy, picked, seq, now);
        // Go stamps the failing state with the dispatch watermark; a credential-wide 429
        // also stamps the credential and every sibling state. A credential-level failure
        // stamps the credential even when it skips the cooldown (Go's auth-level branch
        // has no skip).
        if let Observed::Failure(error) = outcome {
            let action = error.action;
            if action.cooldown || model.is_empty() {
                let disabled = error.cooling_disabled && !action.force_cooldown;
                let all = error.credential_scoped && !disabled;
                for ((id, m), s) in &mut self.cooldowns {
                    if *id == cid && (all || m == model) {
                        s.recorded = self.dispatched;
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn apply(
        &mut self,
        cid: &str,
        model: &str,
        outcome: &Observed,
        policy: &CoolingRules,
        picked: u32,
        seq: u64,
        now: Instant,
    ) {
        let key = (cid.to_owned(), model.to_owned());
        // Any answer ends a probe reservation on the keys it touches, except one taken
        // after its lease was picked (a later probe's, once this one's hold lapsed).
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(cid.to_owned(), m.to_owned()))
                && !s.newer_than(picked)
            {
                s.trust.probe = None;
            }
        }
        let error = match outcome {
            Observed::Success => {
                // Active credential quota survives success on an in-flight sibling.
                let global = (cid.to_owned(), String::new());
                if self.cooldowns.get(&global).is_some_and(|s| s.quota && s.deadline > now) {
                    return;
                }
                // A live cooldown recorded after this attempt was dispatched: the success
                // predates the failure and proves no recovery (Go `retainModelCooldown`,
                // `retainAuthCooldown`).
                if seq > 0
                    && self
                        .cooldowns
                        .get(&key)
                        .is_some_and(|s| s.deadline > now && s.recorded >= seq)
                {
                    return;
                }
                // A request that started before a bounded window opened leaves it for the
                // window's own probe.
                if let Some(ended) = self
                    .cooldowns
                    .get(&global)
                    .filter(|s| s.deadline <= now && !s.newer_than(picked))
                    .map(|s| s.deadline)
                {
                    self.cooldowns.remove(&global);
                    // The credential recovered: model keys that a credential-wide window
                    // escalated forget it too (their Go state is left as Go keeps it). A
                    // model's own ended bounded window still waits for its probe, and one
                    // a newer probe reserved or answered keeps its state.
                    for ((id, _), s) in &mut self.cooldowns {
                        if *id == cid
                            && s.deadline <= now
                            && (!s.trust.bounded || s.deadline == ended)
                            && !s.newer_than(picked)
                        {
                            s.trust = Trust::default();
                        }
                    }
                }
                if !self.cooldowns.get(&key).is_some_and(|s| s.newer_than(picked)) {
                    self.cooldowns.remove(&key);
                }
                return;
            }
            Observed::Neutral => return,
            Observed::Failure(error) => error,
        };
        let action = error.action;
        if !action.cooldown {
            return;
        }
        let credential_quota = error.credential_scoped;
        let key = if credential_quota {
            (cid.to_owned(), String::new())
        } else {
            key
        };
        // A forced cooldown applies the normal policy even when cooling is disabled.
        let disabled = error.cooling_disabled && !action.force_cooldown;
        let status = error.go_status;
        let text = error.text.clone();
        let prev = self.cooldowns.get(&key);
        // An ended bounded window that a newer probe took over, or that opened after this
        // attempt was picked, waits for its own probe: this older answer neither renews
        // nor replaces it. Inside a live window the handling below applies.
        if prev.is_some_and(|s| s.deadline <= now && s.newer_than(picked)) {
            return;
        }
        let prev_deadline = prev.map(|s| s.deadline);
        let prev_live = prev.filter(|s| s.deadline > now).map(|s| s.deadline);
        let prev_trust = prev.map(|s| s.trust).unwrap_or_default();
        // A live quota block this failure answers, if it is not a quota failure itself.
        let quota_under = prev.and_then(|p| p.quota_block(now));
        let mut level = prev.filter(|s| s.quota).map(|s| s.level).unwrap_or(0);
        // Causes other than a cut reset keep the trust count: nothing recovered.
        let mut trust = Trust {
            window: prev_trust.window,
            ..Trust::default()
        };
        let hint = error.retry_after.filter(|d| !d.is_zero());
        let mut quota = false;
        let mut cloudflare = false;
        let duration = if error.model_support {
            (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200)))
        } else if error.cloudflare {
            quota = true;
            cloudflare = true;
            (!disabled).then(|| {
                let (d, next) = quota_backoff(level);
                level = next;
                d.max(Duration::from_secs(10))
            })
        } else if error.invalid_grant {
            (!disabled).then_some(Duration::from_secs(1800))
        } else {
            match status {
                401..=403 => (!disabled).then_some(Duration::from_secs(1800)),
                404 => (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200))),
                429 => {
                    quota = true;
                    if credential_quota && prev.is_none_or(|s| !s.quota) {
                        level = 0;
                    }
                    if disabled {
                        None
                    } else if let Some(hint) = error.retry_after {
                        // A present hint, even zero, gets the 10s floor (Go
                        // minQuotaCooldownFloor); only an absent one backs off.
                        let stated = hint.max(Duration::from_secs(10));
                        let cap = policy.max_trusted_cooldown;
                        if !cap.is_zero()
                            && let Some(window) = prev.filter(|s| s.trust.bounded && s.deadline > now)
                        {
                            // A concurrent answer inside a live bounded window: the probe
                            // deadline and the count stand, but an earlier stated reset
                            // moves the probe up to it.
                            let reset = now.checked_add(stated);
                            let old = window.deadline;
                            let deadline = reset.map_or(old, |r| old.min(r));
                            let mut window_trust = window.trust;
                            if let Some(slot) = self.cooldowns.get_mut(&key) {
                                slot.deadline = deadline;
                                slot.error = text;
                                slot.trust.stated = reset.or(slot.trust.stated);
                                window_trust = slot.trust;
                            }
                            if credential_quota {
                                // Model keys that inherited this credential window (same
                                // deadline, bounded) follow it when it moves up; longer
                                // independent cooldowns stand.
                                for ((id, m), state) in &mut self.cooldowns {
                                    if *id == cid && !m.is_empty() && state.trust.bounded && state.deadline == old {
                                        state.deadline = deadline;
                                        state.trust.stated = window_trust.stated;
                                        state.trust.window = state.trust.window.max(window_trust.window);
                                    }
                                }
                                self.extend_siblings(cid, deadline, None, now);
                            }
                            return;
                        }
                        Some(match bound(stated, cap, prev_trust.window) {
                            Some((bound, window)) => {
                                self.generation = self.generation.wrapping_add(1);
                                trust = Trust {
                                    window: Some(window),
                                    generation: self.generation,
                                    bounded: true,
                                    accepted: false,
                                    stated: now.checked_add(stated),
                                    probe: None,
                                };
                                bound
                            }
                            None => stated,
                        })
                    } else if let Some(prev) = prev.filter(|s| s.quota && s.deadline > now) {
                        // Go `quotaCooldownAfterFailure`: an active quota deadline is
                        // reused, not extended.
                        let deadline = prev.deadline;
                        if let Some(slot) = self.cooldowns.get_mut(&key) {
                            slot.error = text;
                        }
                        if credential_quota {
                            self.extend_siblings(cid, deadline, None, now);
                        }
                        return;
                    } else {
                        let (d, next) = quota_backoff(level);
                        level = next;
                        Some(d)
                    }
                }
                408 | 500 | 502..=504 | 520..=526 => transient(policy, hint, disabled),
                _ => transient(policy, None, disabled),
            }
        };
        // Go falls back to the one-minute transient cooldown when a forced cooldown's
        // policy produced none (for example transient cooldowns disabled).
        let duration = match duration {
            None if action.force_cooldown => Some(Duration::from_secs(60)),
            d => d,
        };
        let Some(next) = duration.and_then(|d| now.checked_add(d)) else {
            self.cooldowns.remove(&key);
            return;
        };
        let deadline = prev_live.map_or(next, |p| p.max(next));
        // An answer from a request already in flight (a 503, a 401) inside a live bounded
        // quota window that outlasts it: the window stands as it is, quota and all, so
        // its saved record keeps the stated reset and count. Only bounded windows; Go's
        // own cooldowns merge as Go does.
        if prev_live == Some(deadline)
            && let Some(slot) = self.cooldowns.get_mut(&key).filter(|s| s.quota && s.trust.bounded)
        {
            slot.error = text;
            // Go's level still counts a Cloudflare challenge (unchanged for other causes).
            slot.level = level;
            return;
        }
        // Provenance follows the deadline: a longer earlier cooldown that stands keeps
        // its own bounded flag and stated reset.
        let provenance = |deadline: Instant| {
            if deadline == next {
                trust
            } else if prev_live == Some(deadline) {
                Trust {
                    probe: None,
                    ..prev_trust
                }
            } else {
                Trust {
                    window: trust.window,
                    ..Trust::default()
                }
            }
        };
        let kind = |reason| {
            quota.then_some(QuotaKind {
                status: error.status,
                reason,
            })
        };
        let own_reason = if cloudflare { "cloudflare challenge" } else { "quota" };
        let state = |deadline, reason| Cooldown {
            deadline,
            level,
            status: error.status,
            quota,
            error: text.clone(),
            since: SystemTime::now(),
            credential: false,
            trust: provenance(deadline),
            quota_kind: kind(reason),
            quota_under: quota_under.filter(|_| !quota),
            recorded: 0,
        };
        let reason = if credential_quota {
            "credential_quota"
        } else {
            own_reason
        };
        self.cooldowns.insert(key, state(deadline, reason));
        if credential_quota {
            self.extend_siblings(cid, deadline, prev_deadline, now);
            // Go also records the failing model's own quota state (reason `quota`).
            if !model.is_empty() {
                let own = (cid.to_owned(), model.to_owned());
                // `extend_siblings` above already took a live own key to the credential's
                // deadline, unless it is longer, the model's own bounded window, or the
                // credential's window is bounded: then the own deadline stands.
                let own_deadline = self
                    .cooldowns
                    .get(&own)
                    .filter(|s| s.deadline > now)
                    .map_or(deadline, |s| s.deadline);
                let own_trust = self.cooldowns.get(&own).map(|s| s.trust).unwrap_or_default();
                let own_window = own_trust.window;
                let mut own_state = state(own_deadline, own_reason);
                if own_deadline != deadline {
                    // The model's own window (longer, or bounded) wins: its provenance
                    // goes with it.
                    own_state.trust = Trust {
                        probe: None,
                        ..own_trust
                    };
                } else {
                    own_state.trust = provenance(deadline);
                }
                own_state.trust.window = own_state.trust.window.max(own_window);
                self.cooldowns.insert(own, own_state);
            }
        }
    }

    /// Go's credential-scoped 429: live sibling model states become quota cooldowns
    /// (`credential_quota`) lasting at least as long as the credential. Under a bounded
    /// credential window, and for a model's own bounded window under any, a model's own
    /// deadline is left as it is: the credential's key holds the model until the
    /// credential's probe anyway, and a copied deadline would follow the credential's
    /// when an earlier reset moves it up, before the model's own deadline (Go never
    /// shortens one). Only copies take the credential's deadline: the copies of the
    /// window this one `renews` (the credential's previous deadline) move onto it even
    /// when they ended, so no copy outlives the account's recovery.
    fn extend_siblings(&mut self, cid: &str, deadline: Instant, renews: Option<Instant>, now: Instant) {
        let (level, trust, status) = self
            .cooldowns
            .get(&(cid.to_owned(), String::new()))
            .map_or((0, Trust::default(), 429), |s| (s.level, s.trust, s.status));
        for ((id, model), state) in &mut self.cooldowns {
            if *id != cid || model.is_empty() {
                continue;
            }
            let copy = state.trust.bounded && (state.deadline == deadline || Some(state.deadline) == renews);
            if state.deadline > now || copy {
                let window = state.trust.window.max(trust.window);
                if copy || !(state.trust.bounded || trust.bounded) {
                    if deadline >= state.deadline {
                        state.trust = Trust { probe: None, ..trust };
                    }
                    state.deadline = state.deadline.max(deadline);
                }
                // A model further along its own escalation keeps its count.
                state.trust.window = window;
                state.quota = true;
                state.credential = true;
                state.level = level;
                state.quota_kind = Some(QuotaKind {
                    status,
                    reason: "credential_quota",
                });
            }
        }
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
                // Go's recovery time is the stated reset; the probe time is the retry.
                let recover = state
                    .trust
                    .stated
                    .filter(|r| state.trust.bounded && *r > state.deadline)
                    .map_or(at, |r| wall + (r - now));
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
                            next_recover_at: Some(recover),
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
        let recover = record.quota.next_recover_at.filter(|_| record.quota.exceeded);
        let saved = record.quota.trust_windows.map(|n| n.min(MAX_TRUST_WINDOW + 1));
        let model = record.model.trim();
        if model.is_empty() && has_model_records && record.quota.reason != "credential_quota" {
            return false;
        }
        let since = |at: SystemTime| at.duration_since(wall).unwrap_or_default();
        let (remaining, trust) = match (record.quota.exceeded && !cap.is_zero(), saved) {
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
        };
        if remaining.is_zero() {
            return false;
        }
        let deadline = now + remaining;
        let error = record.last_error.clone().unwrap_or_default();
        let status = match error.http_status {
            0 if record.quota.exceeded => 429,
            s => u16::try_from(s).unwrap_or(0),
        };
        let key = (cid.to_owned(), canonical_model(model).to_owned());
        let recorded = self.cooldowns.get(&key).map_or(0, |prev| prev.recorded);
        let prev = self.cooldowns.get(&key).filter(|prev| prev.deadline > now);
        let prev_wins = prev.is_some_and(|p| p.deadline > deadline);
        let deadline = prev.map_or(deadline, |prev| prev.deadline.max(deadline));
        let mut quota = (
            record.quota.exceeded,
            status,
            !model.is_empty() && record.quota.reason == "credential_quota",
        );
        let reason = match record.quota.reason.as_str() {
            "credential_quota" => "credential_quota",
            "cloudflare challenge" => "cloudflare challenge",
            _ => "quota",
        };
        let mut quota_kind = record.quota.exceeded.then_some(QuotaKind { status, reason });
        // A live quota block under the entry this merges with stays: a record saved while
        // a 401 answered a quota is the 401's alone.
        let quota_under = prev.and_then(|p| p.quota_block(now));
        let mut trust = trust;
        // With bounded trust on either side, provenance and the quota classification come
        // from the entry that supplies the deadline, and the counts merge. Without it the
        // merge is Go's.
        if let Some(prev) = prev.filter(|p| p.trust != Trust::default() || trust != Trust::default()) {
            let window = prev.trust.window.max(trust.window);
            if prev_wins {
                trust = Trust {
                    probe: None,
                    ..prev.trust
                };
                quota = (prev.quota, prev.status, prev.credential);
                quota_kind = prev.quota_kind;
            }
            trust.window = window;
        }
        // A bounded window this restore installs is newer than every lease in flight (a
        // restore also runs while serving, when `save-cooldown-status` turns on or its
        // directory moves); a live window it keeps keeps its generation.
        if trust.bounded && !prev_wins {
            self.generation = self.generation.wrapping_add(1);
            trust.generation = self.generation;
        }
        let (quota, status, credential) = quota;
        self.cooldowns.insert(
            key,
            Cooldown {
                deadline,
                level: record.quota.backoff_level,
                status,
                quota,
                error: if error.message.is_empty() {
                    record.reason.clone()
                } else {
                    error.message
                },
                since: record.updated_at.unwrap_or(wall),
                credential,
                trust,
                quota_kind: quota_kind.filter(|_| quota),
                quota_under: quota_under.filter(|_| !quota),
                // Go `mergeModelState` keeps the live state's watermark.
                recorded,
            },
        );
        true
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
