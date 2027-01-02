//! Recording the result of a dispatched request.

use super::super::Failed;
use super::*;

impl State {
    /// Applies one attempt's outcome. `picked` is the generation its
    /// lease was picked at ([`Self::reserve_probe`]): a bounded window or probe
    /// reservation newer than that is not answered by it. `seq` is its dispatch stamp
    /// ([`Self::dispatch`], 0 when unknown): a success leaves alone a live cooldown that
    /// a failure recorded after the dispatch, and a usage limit that answers a dispatch
    /// from before the credential's last reset records nothing.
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
        // Such a limit is the one the reset lifted. Other failures speak of the sign-in or
        // the upstream's health, which a reset does not change.
        let outcome = match outcome {
            Observed::Failure(error)
                if plain_429(error) && seq > 0 && self.resets.get(cid).is_some_and(|&last| seq <= last) =>
            {
                &Observed::Neutral
            }
            _ => outcome,
        };
        self.apply(cid, model, outcome, policy, picked, seq, now);
        // The failing key gets the dispatch watermark; a credential-wide 429 also stamps
        // the credential and every sibling. A credential-level failure stamps the
        // credential even when it skips the cooldown.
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
        self.release_probe(cid, model, picked);
        match outcome {
            Observed::Success => self.recover(cid, model, picked, seq, now),
            Observed::Neutral => {}
            Observed::Failure(error) if error.action.cooldown => self.cool(cid, model, error, policy, picked, now),
            Observed::Failure(_) => {}
        }
    }

    /// Any answer ends a probe reservation on the keys it touches, except one taken
    /// after its lease was picked (a later probe's, once this one's hold lapsed).
    fn release_probe(&mut self, cid: &str, model: &str, picked: u32) {
        for m in [model, ""] {
            if let Some(s) = self.cooldowns.get_mut(&(cid.to_owned(), m.to_owned()))
                && !s.newer_than(picked)
            {
                s.trust.probe = None;
            }
        }
    }

    /// A success clears the cooldowns it proves recovered.
    fn recover(&mut self, cid: &str, model: &str, picked: u32, seq: u64, now: Instant) {
        let key = (cid.to_owned(), model.to_owned());
        // Active credential quota survives success on an in-flight sibling.
        let global = (cid.to_owned(), String::new());
        if self.cooldowns.get(&global).is_some_and(|s| s.quota && s.deadline > now) {
            return;
        }
        // A live cooldown recorded after this attempt was dispatched: the success
        // predates the failure and proves no recovery.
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
            // escalated forget it too. A model's own ended bounded window still waits
            // for its probe, and one a newer probe reserved or answered keeps its state.
            for ((id, _), s) in &mut self.cooldowns {
                if *id == cid && s.deadline <= now && (!s.trust.bounded || s.deadline == ended) && !s.newer_than(picked)
                {
                    s.trust = Trust::default();
                }
            }
        }
        let paid = self.outside_selection(picked);
        let Some(s) = self.cooldowns.get_mut(&key) else {
            return;
        };
        if s.newer_than(picked) {
            return;
        }
        // Credits bypass a quota, not a challenge. A failure on the paid attempt
        // can hide the quota behind a longer cooldown of its own.
        if paid
            && let Some((end, kind)) = s.quota_block(now)
            && end > now
            && kind.reason != "cloudflare challenge"
        {
            if !s.quota {
                s.deadline = end;
                s.quota = true;
                s.quota_kind = Some(kind);
                s.quota_under = None;
                s.status = kind.status;
                s.credential = kind.reason == "credential_quota";
                s.error = kind.reason.into();
            }
            return;
        }
        self.cooldowns.remove(&key);
    }

    /// Cools the failing model, or the whole credential, for a failure that calls for it.
    fn cool(&mut self, cid: &str, model: &str, error: &Failed, policy: &CoolingRules, picked: u32, now: Instant) {
        let key = if error.credential_scoped {
            (cid.to_owned(), String::new())
        } else {
            (cid.to_owned(), model.to_owned())
        };
        // An ended bounded window that a newer probe took over, or that opened after this
        // attempt was picked, waits for its own probe: this older answer neither renews
        // nor replaces it. Inside a live window the handling below applies.
        if self
            .cooldowns
            .get(&key)
            .is_some_and(|s| s.deadline <= now && s.newer_than(picked))
        {
            return;
        }
        if self.answer_live_quota(&key, error, policy.max_trusted_cooldown, now) {
            return;
        }
        let prev = self.cooldowns.get(&key);
        let prev_deadline = prev.map(|s| s.deadline);
        let prev_live = prev.filter(|s| s.deadline > now).map(|s| s.deadline);
        let prev_trust = prev.map(|s| s.trust).unwrap_or_default();
        let quota_under = prev.and_then(|p| p.quota_block(now));
        let mut level = prev.filter(|s| s.quota).map(|s| s.level).unwrap_or(0);
        let (duration, trust) = self.failure_window(error, policy, prev_trust.window, &mut level, now);
        let Some(next) = duration.and_then(|d| now.checked_add(d)) else {
            if quota_under.is_none() {
                self.cooldowns.remove(&key);
            }
            return;
        };
        let deadline = prev_live.map_or(next, |p| p.max(next));
        // An answer from a request already in flight (a 503, a 401) inside a live bounded
        // quota window that outlasts it: the window stands as it is, quota and all, so
        // its saved record keeps the stated reset and count. Only bounded windows: any
        // other cooldown becomes the failure's, with the later deadline.
        if prev_live == Some(deadline)
            && let Some(slot) = self.cooldowns.get_mut(&key).filter(|s| s.quota && s.trust.bounded)
        {
            slot.error = error.text.clone();
            // The level still counts a Cloudflare challenge (unchanged for other causes).
            slot.level = level;
            return;
        }
        // Provenance follows the deadline: a longer earlier cooldown that stands keeps
        // its own bounded flag and stated reset.
        let trust = if deadline == next {
            trust
        } else {
            Trust {
                probe: None,
                ..prev_trust
            }
        };
        let entry = failure_entry(error, deadline, level, trust, quota_under);
        self.insert_failure(key, model, error, entry, prev_deadline, now);
    }

    /// A 429 inside a live quota window that only updates it: an in-flight answer to a
    /// bounded window, or a hintless one to any active quota. Returns whether it did.
    fn answer_live_quota(&mut self, key: &(String, String), error: &Failed, cap: Duration, now: Instant) -> bool {
        if !plain_429(error) || cooling_disabled(error) {
            return false;
        }
        let (cid, credential_quota) = (&key.0, error.credential_scoped);
        let prev = self.cooldowns.get(key);
        if let Some(hint) = error.retry_after {
            let stated = hint.max(Duration::from_secs(10));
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
                if let Some(slot) = self.cooldowns.get_mut(key) {
                    slot.deadline = deadline;
                    slot.error = error.text.clone();
                    slot.trust.stated = reset.or(slot.trust.stated);
                    window_trust = slot.trust;
                }
                if credential_quota {
                    // Model keys that inherited this credential window (same
                    // deadline, bounded) follow it when it moves up; longer
                    // independent cooldowns stand.
                    for ((id, m), state) in &mut self.cooldowns {
                        if id == cid && !m.is_empty() && state.trust.bounded && state.deadline == old {
                            state.deadline = deadline;
                            state.trust.stated = window_trust.stated;
                            state.trust.window = state.trust.window.max(window_trust.window);
                        }
                    }
                    self.extend_siblings(cid, deadline, None, now);
                }
                return true;
            }
        } else if let Some(prev) = prev.filter(|s| s.quota && s.deadline > now) {
            // An active quota deadline is reused, not extended.
            let deadline = prev.deadline;
            if let Some(slot) = self.cooldowns.get_mut(key) {
                slot.error = error.text.clone();
            }
            if credential_quota {
                self.extend_siblings(cid, deadline, None, now);
            }
            return true;
        }
        false
    }

    /// How long this failure cools for, and the trust window a stated reset opens.
    fn failure_window(
        &mut self,
        error: &Failed,
        policy: &CoolingRules,
        prev_window: Option<u32>,
        level: &mut u32,
        now: Instant,
    ) -> (Option<Duration>, Trust) {
        let mut duration = failure_duration(error, policy, level);
        // Causes other than a cut reset keep the trust count: nothing recovered.
        let mut trust = Trust {
            window: prev_window,
            ..Trust::default()
        };
        if plain_429(error)
            && error.retry_after.is_some()
            && let Some(stated) = duration
            && let Some((bound, window)) = bound(stated, policy.max_trusted_cooldown, prev_window)
        {
            self.generation = self.generation.wrapping_add(1);
            trust = Trust {
                window: Some(window),
                generation: self.generation,
                bounded: true,
                accepted: false,
                stated: now.checked_add(stated),
                probe: None,
            };
            duration = Some(bound);
        }
        // A forced cooldown lasts a minute when the policy produced none (for example
        // transient cooldowns disabled).
        let duration = match duration {
            None if error.action.force_cooldown => Some(Duration::from_secs(60)),
            d => d,
        };
        (duration, trust)
    }

    /// Stores a failure's cooldown; a credential-wide one reaches the model keys too.
    fn insert_failure(
        &mut self,
        key: (String, String),
        model: &str,
        error: &Failed,
        entry: Cooldown,
        prev_deadline: Option<Instant>,
        now: Instant,
    ) {
        if !error.credential_scoped {
            self.cooldowns.insert(key, entry);
            return;
        }
        let (cid, deadline) = (key.0.clone(), entry.deadline);
        let (level, trust, quota_under) = (entry.level, entry.trust, entry.quota_under);
        self.cooldowns.insert(key, entry);
        self.extend_siblings(&cid, deadline, prev_deadline, now);
        // The failing model also gets a quota state of its own (reason `quota`).
        if !model.is_empty() {
            let own = failure_entry(error, deadline, level, trust, quota_under);
            self.insert_own_quota((cid, model.to_owned()), own, own_reason(error), now);
        }
    }

    /// The failing model's state next to the credential's `entry`.
    fn insert_own_quota(&mut self, own: (String, String), entry: Cooldown, reason: &'static str, now: Instant) {
        // `extend_siblings` above already took a live own key to the credential's
        // deadline, unless it is longer, the model's own bounded window, or the
        // credential's window is bounded: then the own deadline stands.
        let own_deadline = self
            .cooldowns
            .get(&own)
            .filter(|s| s.deadline > now)
            .map_or(entry.deadline, |s| s.deadline);
        let own_trust = self.cooldowns.get(&own).map(|s| s.trust).unwrap_or_default();
        let own_window = own_trust.window;
        // The model's own window (longer, or bounded) wins: its provenance
        // goes with it.
        let mut trust = if own_deadline != entry.deadline {
            Trust {
                probe: None,
                ..own_trust
            }
        } else {
            entry.trust
        };
        trust.window = trust.window.max(own_window);
        let own_state = Cooldown {
            deadline: own_deadline,
            trust,
            quota_kind: entry.quota_kind.map(|kind| QuotaKind { reason, ..kind }),
            ..entry
        };
        self.cooldowns.insert(own, own_state);
    }

    /// A credential-scoped 429: live sibling model states become quota cooldowns
    /// (`credential_quota`) lasting at least as long as the credential. Under a bounded
    /// credential window, and for a model's own bounded window under any, a model's own
    /// deadline is left as it is: the credential's key holds the model until the
    /// credential's probe anyway, and a copied deadline would follow the credential's
    /// when an earlier reset moves it up, before the model's own deadline. Only copies take the credential's deadline: the copies of the
    /// window this one `renews` (the credential's previous deadline) move onto it even
    /// when they ended, so no copy outlives the account's recovery.
    fn extend_siblings(&mut self, cid: &str, deadline: Instant, renews: Option<Instant>, now: Instant) {
        let account = &self.cooldowns[&(cid.to_owned(), String::new())];
        let (level, trust, status) = (account.level, account.trust, account.status);
        let exhausted = account.quota_kind.is_some_and(|kind| kind.exhausted);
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
                state.model_unsupported = false;
                state.credential = true;
                state.level = level;
                state.quota_kind = Some(QuotaKind {
                    status,
                    exhausted,
                    reason: "credential_quota",
                });
            }
        }
    }
}

/// A forced cooldown applies the normal policy even when cooling is disabled.
fn cooling_disabled(error: &Failed) -> bool {
    error.cooling_disabled && !error.action.force_cooldown
}

/// A 429 that no more specific cause (model support, Cloudflare, `invalid_grant`) claims.
fn plain_429(error: &Failed) -> bool {
    error.go_status == 429 && !(error.model_support || error.cloudflare || error.invalid_grant)
}

/// The reason `records` names for the failing model's own quota.
fn own_reason(error: &Failed) -> &'static str {
    if error.cloudflare && !error.model_support {
        "cloudflare challenge"
    } else {
        "quota"
    }
}

/// The policy's cooldown for a failure, before any bound on a stated reset. `level` is
/// the quota backoff level, advanced when the backoff is used.
fn failure_duration(error: &Failed, policy: &CoolingRules, level: &mut u32) -> Option<Duration> {
    let disabled = cooling_disabled(error);
    let hint = error.retry_after.filter(|d| !d.is_zero());
    let mut backoff = || {
        let (d, next) = quota_backoff(*level);
        *level = next;
        d
    };
    if error.model_support {
        (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200)))
    } else if error.cloudflare {
        (!disabled).then(|| backoff().max(Duration::from_secs(10)))
    } else if error.invalid_grant {
        (!disabled).then_some(Duration::from_secs(1800))
    } else {
        match error.go_status {
            401..=403 => (!disabled).then_some(Duration::from_secs(1800)),
            404 => (!disabled).then(|| hint.unwrap_or(Duration::from_secs(43200))),
            429 => {
                if disabled {
                    None
                } else if let Some(hint) = error.retry_after {
                    // A present hint, even zero, gets the 10s floor; only an absent one
                    // backs off.
                    Some(hint.max(Duration::from_secs(10)))
                } else {
                    Some(backoff())
                }
            }
            408 | 500 | 502..=504 | 520..=526 => transient(policy, hint, disabled),
            _ => transient(policy, None, disabled),
        }
    }
}

/// The cooldown a failure sets on the key it cools.
fn failure_entry(
    error: &Failed,
    deadline: Instant,
    level: u32,
    trust: Trust,
    quota_under: Option<(Instant, QuotaKind)>,
) -> Cooldown {
    let quota = plain_429(error) || (error.cloudflare && !error.model_support);
    let reason = if error.credential_scoped {
        "credential_quota"
    } else {
        own_reason(error)
    };
    Cooldown {
        deadline,
        level,
        status: error.status,
        forced: error.action.force_cooldown,
        quota,
        model_unsupported: error.model_support && !error.credential_scoped,
        error: error.text.clone(),
        since: SystemTime::now(),
        credential: false,
        trust,
        quota_kind: quota.then_some(QuotaKind {
            // A shorter limit cannot undo the refusal that still sets the deadline.
            exhausted: error.quota_exhausted
                || quota_under.is_some_and(|(end, kind)| end == deadline && kind.exhausted),
            status: error.status,
            reason,
        }),
        quota_under: quota_under.filter(|_| !quota),
        recorded: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upstream::{Action, Upstream};

    fn failure(status: u16, retry_after: Option<Duration>, quota_exhausted: bool) -> Observed {
        Observed::Failure(Failed {
            status,
            go_status: status,
            quota_exhausted,
            retry_after,
            action: Action {
                cooldown: true,
                ..Default::default()
            },
            ..Default::default()
        })
    }

    #[test]
    fn restored_cooldowns_only_allow_credits_for_exhausted_quota() {
        let rules = CoolingRules::default();
        let upstream = || Upstream::new(rules, fastrand::Rng::with_seed(1));
        let live = upstream();
        let restored = upstream();
        let (now, wall) = (Instant::now(), SystemTime::now());
        let wait = Duration::from_secs(10);
        for (model, exhausted) in [("quota", true), ("limit", false)] {
            let failure = failure(429, Some(wait), exhausted);
            live.apply("key", model, &failure, &rules, 0, live.dispatch(), now);
        }
        for record in live.records("key", "antigravity", now, wall) {
            assert!(restored.restore("key", &record, now, wall));
        }
        assert!(restored.quota_cooling("key", "limit", now));
        assert!(!restored.quota_exhausted("key", "limit", now));
        assert!(restored.quota_exhausted("key", "quota", now));
        assert!(!restored.quota_exhausted("key", "quota", now + wait));
    }

    #[test]
    fn credential_quota_under_401_expires_at_its_own_deadline() {
        let rules = CoolingRules::default();
        let upstream = Upstream::new(rules, fastrand::Rng::with_seed(1));
        let now = Instant::now();
        let wait = Duration::from_secs(600);
        for failure in [failure(429, Some(wait), true), failure(401, None, false)] {
            upstream.apply("key", "", &failure, &rules, 0, upstream.dispatch(), now);
        }
        assert!(!upstream.quota_cooling("key", "model", now));
        assert!(upstream.quota_exhausted("key", "model", now));
        assert!(upstream.cooling("key", "model", now + wait));
        assert!(!upstream.quota_exhausted("key", "model", now + wait));
    }

    #[test]
    fn short_limit_keeps_exhaustion_until_the_quota_reset() {
        let rules = CoolingRules::default();
        let upstream = Upstream::new(rules, fastrand::Rng::with_seed(1));
        let now = Instant::now();
        let wait = Duration::from_secs(600);
        let quota = failure(429, Some(wait), true);
        let limit = failure(429, Some(Duration::from_secs(10)), false);
        for failure in [quota, limit] {
            upstream.apply("key", "model", &failure, &rules, 0, upstream.dispatch(), now);
        }
        assert!(upstream.quota_exhausted("key", "model", now + wait - Duration::from_secs(1)));
        assert!(!upstream.quota_exhausted("key", "model", now + wait));
    }

    #[test]
    fn late_503_preserves_quota() {
        let mut state = State::default();
        let now = Instant::now();
        let policy = CoolingRules {
            transient_error_cooldown_seconds: -1,
            ..Default::default()
        };
        let wait = Duration::from_secs(120);
        let first = state.dispatch();
        let second = state.dispatch();
        for (seq, status, retry_after) in [(first, 429, Some(wait)), (second, 503, None)] {
            let failure = failure(status, retry_after, false);
            state.record_dispatched("key", "model", &failure, &policy, 0, seq, now);
        }
        assert_eq!(state.wait("key", "model", now), Some(wait));
        assert!(state.quota_cooling("key", "model", now));
    }
}
