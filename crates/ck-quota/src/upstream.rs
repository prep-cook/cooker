//! Upstream credential state and the in-tier distribution strategies: cooldowns, probes,
//! dispatch stamps, rejected tokens and rotation state behind one lock, and every in-tier
//! strategy. Session bindings, tiers and the orchestration live in ck-data-control, the
//! candidate data and error classification in ck-provider, which implements [`Member`].
//! Nothing here stores to disk or reads configuration; times are parameters.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime};

mod cooldown;
mod distribute;
mod records;
mod state;
#[cfg(test)]
mod tests;
mod windows;

pub use records::{LastError, Quota, Record};
pub use state::CooldownState;
pub use windows::{Rollover, WindowId, Windows};

use state::State;

/// An in-tier distribution strategy.
/// The configured value lives in ck-config; ck-data-control maps one onto the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    /// Uniform over the tier; the default.
    #[default]
    Random,
    RoundRobin,
    FillFirst,
    WeightedRoundRobin,
    /// Spend the account whose weekly window resets soonest first, until it cools or a
    /// usage window runs out, then the next soonest.
    SoonestReset,
}

/// The cooldown policy of `routing.cooldown`.
/// The account-level `disable-cooling` is not here: ck-provider
/// resolves it per account and it arrives in [`Failed::cooling_disabled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoolingRules {
    /// routing.cooldown.transient-error-cooldown-seconds: int, 0 = 60s, negative disables.
    pub transient_error_cooldown_seconds: i64,
    /// routing.cooldown.max-trusted-cooldown: the first bound on a quota reset an upstream
    /// states; zero trusts every reset.
    pub max_trusted_cooldown: Duration,
}

impl Default for CoolingRules {
    fn default() -> Self {
        Self {
            transient_error_cooldown_seconds: 0,
            max_trusted_cooldown: Duration::from_secs(3600),
        }
    }
}

/// What a classified failure asks of cooldowns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Action {
    /// A configured request-scoped rule decided this outcome.
    pub matched: bool,
    pub stop: bool,
    pub cooldown: bool,
    pub force_cooldown: bool,
}

/// One attempt's result as the cooldown transition reads it, after ck-provider classified
/// the error.
#[derive(Debug, Clone, PartialEq)]
pub enum Observed {
    Success,
    /// A result that must not change availability, such as a cancelled attempt.
    Neutral,
    Failure(Failed),
}

/// A classified failure: what ck-provider's `classify` reads from an `ExecError`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Failed {
    /// The error's own status (`ExecError::status`), kept in the cooldown.
    pub status: u16,
    /// `classify::go_status`: the status the cooldown rules see.
    pub go_status: u16,
    /// The upstream's retry hint (`ExecError::retry_after`).
    pub retry_after: Option<Duration>,
    /// `classify::error_text`.
    pub text: String,
    /// `classify::is_model_support(go_status, text)`.
    pub model_support: bool,
    /// `classify::is_cloudflare(go_status, text)`.
    pub cloudflare: bool,
    /// `classify::is_invalid_grant(go_status, text)`.
    pub invalid_grant: bool,
    /// `classify::credential_scoped`: the failure cools the whole credential.
    pub credential_scoped: bool,
    /// The provider confirmed exhausted quota, not just a temporary limit.
    pub quota_exhausted: bool,
    /// What the request-scoped rules and the classification ask for.
    pub action: Action,
    /// The account's resolved cooling switch: its metadata, then its compatibility entry,
    /// then the global setting.
    pub cooling_disabled: bool,
}

/// The candidate data a strategy and the availability checks read; ck-provider implements
/// it. Every method reads precomputed fields and takes no lock.
pub trait Member {
    /// The credential id.
    fn id(&self) -> &str;
    /// The provider key, for cross-provider grouping.
    fn provider(&self) -> &str;
    /// Its share under weighted round-robin.
    fn weight(&self) -> i64;
    /// The account's cooldown-key model, account prefix removed. Keys cooldowns,
    /// availability and probes; never the rotation key.
    fn model(&self) -> &str;
    /// This pick's usage-window snapshot.
    fn windows(&self) -> &Windows;
    /// A fingerprint that changes with the tokens (no secret material).
    fn tokens(&self) -> &str;
}

/// What [`Upstream::acquire`] picks from.
pub enum Choice<'a> {
    /// No usable binding: distribute over the highest tier's members.
    Fresh {
        tier: &'a [&'a dyn Member],
        strategy: Strategy,
        /// The request's provider order.
        providers: &'a [String],
        /// The rotation key: the public route model, account prefix included.
        route: &'a str,
    },
    /// Keep a bound member; rotation state is not read or written.
    Sticky { member: &'a dyn Member },
}

/// The member [`Upstream::acquire`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acquired {
    /// Index into the tier (`0` for a sticky pick).
    pub index: usize,
    /// The generation the attempt carries: which bounded windows its answer may end.
    pub generation: u32,
    /// The dispatch stamp.
    pub seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HoldReason {
    ModelNotFound,
    Billing,
}

/// Why no eligible member is ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    /// Every eligible member is in a quota cooldown: answer like a model cooldown.
    pub cooldown: bool,
    /// Every eligible member is blocked solely for this reason.
    pub held: Option<HoldReason>,
    /// The shortest wait among them.
    pub wait: Option<Duration>,
    /// The failure that blocks longest, else the one whose cooldown ended last.
    pub cause: Option<String>,
}

/// Weighted round-robin skips non-positive weights.
/// `strategy` is the route's own (a `load-balancers` route is always random).
pub fn admits(member: &dyn Member, strategy: Strategy) -> bool {
    State::admits(member, strategy)
}

struct Inner {
    state: State,
    rng: fastrand::Rng,
    /// The installed configuration's rules, for restoring saved cooldowns. A result uses the
    /// rules of the request it belongs to ([`Upstream::apply`]).
    rules: CoolingRules,
}

/// The upstream credential state behind one lock. Lock order: ck-data-control's
/// `Selector` lock, then this one; nothing here calls out while holding it.
pub struct Upstream {
    inner: Mutex<Inner>,
}

impl Upstream {
    /// `rng` decides `Strategy::Random`; tests pass a seeded one.
    pub fn new(rules: CoolingRules, rng: fastrand::Rng) -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: State::default(),
                rng,
                rules,
            }),
        }
    }

    /// Replaces the rules with a published configuration's: later restores use them; the
    /// state stays.
    pub fn set_rules(&self, rules: CoolingRules) {
        self.lock().rules = rules;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Which of `members` are ready now: no cooldown or probe hold on their model key and
    /// no rejected tokens.
    pub fn ready(&self, members: &[&dyn Member], now: Instant) -> Vec<bool> {
        let inner = self.lock();
        members.iter().map(|m| inner.state.is_ready(*m, now)).collect()
    }

    /// Why none of the `eligible` members is ready.
    pub fn unavailable(&self, eligible: &[&dyn Member], now: Instant) -> Unavailable {
        let inner = self.lock();
        let s = &inner.state;
        let cause = s.cause(eligible, now);
        Unavailable {
            cooldown: !eligible.is_empty() && eligible.iter().all(|m| s.quota_cooling(m.id(), m.model(), now)),
            held: cause
                .and_then(|c| c.hold_reason(now))
                .filter(|&reason| eligible.iter().all(|m| s.held_for_only(*m, now, reason))),
            wait: eligible.iter().filter_map(|m| s.wait(m.id(), m.model(), now)).min(),
            cause: cause.map(|c| c.error.clone()),
        }
    }

    /// The quota side of a pick in one lock: re-check availability, distribute (fresh) or
    /// keep the binding (sticky), reserve the probe of the picked member's model key and
    /// take the dispatch stamp. `None`: nothing in the tier, or the bound member, is ready.
    pub fn acquire(&self, choice: Choice<'_>, now: Instant) -> Option<Acquired> {
        let mut inner = self.lock();
        let Inner { state, rng, .. } = &mut *inner;
        let (index, member) = match choice {
            Choice::Fresh {
                tier,
                strategy,
                providers,
                route,
            } => {
                let ready: Vec<&dyn Member> = tier.iter().copied().filter(|m| state.is_ready(*m, now)).collect();
                if ready.is_empty() {
                    return None;
                }
                let picked = state.distribute(&ready, providers, route, strategy, rng);
                let index = tier.iter().position(|m| std::ptr::addr_eq(*m, picked))?;
                (index, picked)
            }
            Choice::Sticky { member } => {
                if !state.is_ready(member, now) {
                    return None;
                }
                (0, member)
            }
        };
        let generation = state.reserve_probe(member.id(), member.model(), now);
        let seq = state.dispatch();
        Some(Acquired { index, generation, seq })
    }

    /// A further upstream dispatch of an acquired member: each send of a pick, and each
    /// model of an alias pool, is stamped right before it runs.
    pub fn dispatch(&self) -> u64 {
        self.lock().state.dispatch()
    }

    /// Whether a cooldown on `model` or on the whole credential, or rejected tokens, keep
    /// `member` from executing `model`.
    pub fn blocked(&self, member: &dyn Member, model: &str, now: Instant) -> bool {
        let inner = self.lock();
        inner.state.cooling(member.id(), model, now) || inner.state.tokens_rejected(member)
    }

    /// How long each of `members` still cools, zero for a ready one; `None` for one that no
    /// retry round waits for: its tokens were rejected, its cooldown has a cause that lasts,
    /// or a probe will answer for it.
    pub fn retry_waits(&self, members: &[&dyn Member], now: Instant) -> Vec<Option<Duration>> {
        let inner = self.lock();
        let s = &inner.state;
        members
            .iter()
            .map(|m| {
                (s.retry_eligible(m.id(), m.model(), now) && !s.tokens_rejected(*m))
                    .then(|| s.wait(m.id(), m.model(), now).unwrap_or_default())
            })
            .collect()
    }

    /// The upstream accepted the attempt picked at `generation` (its first deliverable
    /// response), which frees the probe it holds.
    pub fn accept_probe_picked(&self, id: &str, model: &str, generation: u32, now: Instant) {
        self.lock().state.accept_probe_picked(id, model, generation, now);
    }

    /// Applies one attempt's result under `rules`, the cooling rules of the configuration the
    /// attempt's request was served from, not a later publication's.
    #[expect(clippy::too_many_arguments, reason = "the key, the pick's stamps and the result")]
    pub fn apply(
        &self,
        id: &str,
        model: &str,
        observed: &Observed,
        rules: &CoolingRules,
        generation: u32,
        seq: u64,
        now: Instant,
    ) {
        self.lock()
            .state
            .record_dispatched(id, model, observed, rules, generation, seq, now);
    }

    /// Why, if credential `id` still holds the rejected token fingerprint `tokens`.
    pub fn rejection(&self, id: &str, tokens: &str) -> Option<&'static str> {
        self.lock().state.rejection(id, tokens)
    }

    /// Records rejected tokens with the words that say why.
    pub fn reject_tokens(&self, id: &str, tokens: &str, why: &'static str) {
        self.lock().state.reject_tokens(id, tokens, why);
    }

    /// Restarts rotations, cursors and `soonest-reset` probes; cooldowns stay.
    pub fn reset_rotation(&self) {
        let mut inner = self.lock();
        inner.state.rotations.clear();
        inner.state.cursors.clear();
        inner.state.probes.clear();
    }

    /// Keeps only the cooldowns, probes, rejected tokens and reset marks of `ids`.
    pub fn reconcile(&self, ids: &[&str]) {
        self.lock().state.reconcile(ids);
    }

    /// Each tuple gives the credential ID, whether it is disabled and whether cooling is off.
    /// A forced cooldown ignores only the cooling switch.
    pub fn clear_disabled(&self, credentials: &[(&str, bool, bool)]) -> bool {
        self.lock().state.clear_disabled(credentials)
    }

    /// Unexpired cooldowns of one credential, for management.
    pub fn cooldowns_of(&self, id: &str, now: Instant) -> Vec<CooldownState> {
        self.lock().state.cooldowns_of(id, now)
    }

    /// Clears one credential's cooldowns and `soonest-reset` probes; a usage limit that
    /// answers a request already sent does not cool it again. Returns the models that had a
    /// cooldown of their own: a credential-wide one has no model to name.
    pub fn reset_cooldowns(&self, id: &str) -> Vec<String> {
        self.lock().state.reset_cooldowns(id)
    }

    /// The credential has new tokens: drops its rejection and its 401 cooldowns, but keeps a
    /// quota block under one. Returns whether a cooldown changed.
    pub fn clear_unauthorized(&self, id: &str, now: Instant) -> bool {
        self.lock().state.clear_unauthorized(id, now)
    }

    /// The credential's live cooldowns as records to save, by model.
    pub fn records(&self, id: &str, provider: &str, now: Instant, wall: SystemTime) -> Vec<Record> {
        self.lock().state.records(id, provider, now, wall)
    }

    /// Restores one saved record under the installed rules, merged with a live cooldown of the
    /// same key. Returns whether it applied: an expired one does not.
    pub fn restore(&self, id: &str, record: &Record, now: Instant, wall: SystemTime) -> bool {
        let mut inner = self.lock();
        let cap = inner.rules.max_trusted_cooldown;
        inner.state.restore(id, record, cap, now, wall)
    }

    /// How long the member's model key waits, if it does.
    pub fn wait(&self, id: &str, model: &str, now: Instant) -> Option<Duration> {
        self.lock().state.wait(id, model, now)
    }

    /// A live cooldown on the member's model key or the credential.
    pub fn cooling(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.cooling(id, model, now)
    }

    /// The generation of an attempt that no pick produced: it answers no bounded window.
    pub fn outside_selection_generation(&self) -> u32 {
        self.lock().state.outside_selection_generation()
    }

    /// A live quota cooldown on the model key or the credential.
    pub fn quota_cooling(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.quota_cooling(id, model, now)
    }

    /// Only a confirmed quota refusal permits spending credits during a cooldown.
    pub fn quota_exhausted(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.quota_exhausted(id, model, now)
    }

    /// For tests: no rotation state is kept.
    #[doc(hidden)]
    pub fn rotations_is_empty(&self) -> bool {
        let inner = self.lock();
        inner.state.rotations.is_empty() && inner.state.cursors.is_empty()
    }

    /// The current generation, as a pick made now would carry it.
    pub fn generation(&self) -> u32 {
        self.lock().state.generation
    }
}

/// The model without its terminal `(thinking)` suffix.
pub fn canonical_model(model: &str) -> &str {
    let model = model.trim();
    if model.ends_with(')') {
        model
            .rsplit_once('(')
            .map(|(base, _)| base.trim())
            .filter(|base| !base.is_empty())
            .unwrap_or(model)
    } else {
        model
    }
}
