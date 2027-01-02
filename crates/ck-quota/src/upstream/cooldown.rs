use std::time::{Duration, Instant, SystemTime};

use super::{CoolingRules, HoldReason};

pub(crate) struct Cooldown {
    pub deadline: Instant,
    pub level: u32,
    pub status: u16,
    /// An error rule overrides the account's cooling switch.
    pub forced: bool,
    /// Quota-style cooldown (429 or Cloudflare): reported as a model cooldown.
    pub quota: bool,
    pub model_unsupported: bool,
    /// The failure that set it, for error summaries.
    pub error: String,
    /// When it was set, for `save-cooldown-status`.
    pub since: SystemTime,
    /// A model quota inherited from a credential-wide quota.
    pub credential: bool,
    /// Bounded trust of a stated quota reset, which counts apart from `level`.
    pub trust: Trust,
    /// What the quota is when `quota` is set: the status that set it and its reason as
    /// `records` names it (a Cloudflare challenge can answer 429).
    pub quota_kind: Option<QuotaKind>,
    /// A live quota block (its end and kind) that this non-quota failure answered: a
    /// recovery that clears a 401 keeps the block. Not saved: a record saved meanwhile is
    /// the failure's alone, and a restore keeps a live block from the entry it merges with.
    pub quota_under: Option<(Instant, QuotaKind)>,
    /// The dispatch watermark when a failure last recorded this entry: a success from a
    /// dispatch at or before it predates the failure and leaves a live cooldown alone.
    /// Zero after a restart.
    pub recorded: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QuotaKind {
    pub exhausted: bool,
    pub status: u16,
    pub reason: &'static str,
}

impl Cooldown {
    pub(crate) fn hold_reason(&self, now: Instant) -> Option<HoldReason> {
        // A provider can also use 402 to report exhausted quota.
        if self.deadline <= now || self.trust.probe.is_some_and(|end| end > now) || self.quota_block(now).is_some() {
            return None;
        }
        if self.status == 402 {
            Some(HoldReason::Billing)
        } else {
            self.model_unsupported.then_some(HoldReason::ModelNotFound)
        }
    }

    /// The live quota block this entry is or carries.
    pub(crate) fn quota_block(&self, now: Instant) -> Option<(Instant, QuotaKind)> {
        let block = if self.quota {
            self.quota_kind.map(|k| (self.deadline, k))
        } else {
            self.quota_under
        };
        block.filter(|(end, _)| *end > now || self.trust.stated.is_some_and(|r| r > now))
    }
}

/// Bounded trust of one cooldown (`max-trusted-cooldown`).
/// Costs nothing until a stated reset is cut: then one comparison per 429 and, per
/// recorded result, a probe check on the two keys the result touches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Trust {
    /// Exponent of the latest bounded window, which lasted `cap << window`. Kept after
    /// the window ends, so the next cut window doubles; a success clears it.
    pub window: Option<u32>,
    /// The state's generation when this bounded window opened or its probe was
    /// reserved ([`State::reserve_probe`](super::state::State::reserve_probe)). A lease picked before it holds an older
    /// answer, which neither ends the window nor frees the reservation. Cost: four
    /// bytes here and on each lease, one comparison per key a result touches.
    pub generation: u32,
    /// The deadline is the bound's: a concurrent 429 inside it keeps it.
    pub bounded: bool,
    /// A probe the upstream accepted (a stream started) answered this ended bounded
    /// window: it no longer reserves probes, but keeps its generation, so an older
    /// lease's late answer still cannot replace it. Fits in existing padding.
    pub accepted: bool,
    /// The upstream's stated reset behind a bounded deadline.
    pub stated: Option<Instant>,
    /// An unanswered probe request holds the ended window until this instant.
    pub probe: Option<Instant>,
}

impl Trust {
    /// The window's probe was accepted
    /// ([`State::accept_probe_picked`](super::state::State::accept_probe_picked)).
    pub(crate) fn accept(&mut self) {
        self.bounded = false;
        self.accepted = true;
        self.probe = None;
    }
}

/// Longest a probe reserves an ended bounded window. A 429 arrives within seconds; a
/// probe still unanswered after this is being served, and its result clears it anyway.
pub(crate) const PROBE_HOLD: Duration = Duration::from_secs(30);
/// Largest trust exponent: `cap << 20` is over a century for any cap of 1 h or more.
pub(crate) const MAX_TRUST_WINDOW: u32 = 20;

impl Cooldown {
    /// When this entry stops blocking picks: its deadline, or an unanswered probe.
    pub(crate) fn until(&self, now: Instant) -> Option<Instant> {
        let live = (self.deadline > now).then_some(self.deadline);
        live.max(self.trust.probe.filter(|p| *p > now))
    }

    /// A bounded window (still armed, or answered by an accepted probe) that opened, or
    /// had its probe reserved, after the lease picked at generation `picked`: that
    /// lease's answer does not answer it.
    pub(crate) fn newer_than(&self, picked: u32) -> bool {
        // Serial-number order, so the wrapping counter compares right while a lease is
        // fewer than 2^31 generations old.
        (self.trust.bounded || self.trust.accepted) && (self.trust.generation.wrapping_sub(picked) as i32) > 0
    }
}

/// The cooldown of a quota failure without a hint: 1s doubling to 30m.
pub(crate) fn quota_backoff(level: u32) -> (Duration, u32) {
    let seconds = (1u64 << level.min(11)).min(1800);
    if seconds >= 1800 {
        (Duration::from_secs(1800), level)
    } else {
        (Duration::from_secs(seconds), level + 1)
    }
}

/// Bounded trust for a stated quota reset: a reset longer
/// than the window's bound is cut to it, so the next ordinary request after the bound
/// probes the account and an early provider reset is noticed within the bound. The
/// first window is `cap`; each cut window after one that ended without a success is
/// twice the last (`window` is the last exponent). Returns the bound and its exponent,
/// or `None` when the stated reset is trusted as it is (it fits, or `cap` is zero).
pub(crate) fn bound(stated: Duration, cap: Duration, window: Option<u32>) -> Option<(Duration, u32)> {
    if cap.is_zero() {
        return None;
    }
    let step = window.map_or(0, |w| w.saturating_add(1)).min(MAX_TRUST_WINDOW);
    let bound = cap.saturating_mul(1 << step);
    (stated > bound).then_some((bound, step))
}

/// The cooldown of a temporary failure: the upstream's hint, else the configured seconds.
pub(crate) fn transient(policy: &CoolingRules, hint: Option<Duration>, disabled: bool) -> Option<Duration> {
    if disabled || policy.transient_error_cooldown_seconds < 0 {
        return None;
    }
    if let Some(hint) = hint.filter(|d| !d.is_zero()) {
        return Some(hint);
    }
    Some(Duration::from_secs(match policy.transient_error_cooldown_seconds {
        0 => 60,
        s => s as u64,
    }))
}
