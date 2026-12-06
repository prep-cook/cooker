// Source: prep-cook/cooker 546ca49d crates/ck-core/src/registry/dynamic.rs (canonical_model,
// :46-58); crates/ck-server/src/scheduling/scheduler.rs (Strategy :19-29, retry_status
// :586-589, and the module's submodules, each with its own source header).
//! Upstream credential state and the in-tier distribution strategies (design §4 and §7;
//! slice-2-plan §2.1-§2.3). This is the quota half of the old `Scheduler`: cooldowns,
//! probes, dispatch stamps, rejected tokens and rotation state behind one lock, and every
//! in-tier strategy. Session bindings, tiers and the orchestration live in ck-data-control,
//! the candidate data and error classification in ck-provider, which implements [`Member`].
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

/// An in-tier distribution strategy (old `Strategy`, scheduler.rs:19-29, plus `Random`).
/// The configured value lives in ck-config; ck-data-control maps one onto the other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Strategy {
    /// New (owner 2026-11-19): uniform over the tier; the default.
    #[default]
    Random,
    RoundRobin,
    FillFirst,
    WeightedRoundRobin,
    /// cooker addition (`soonest-reset`): spend the account whose weekly window resets
    /// soonest first, until it cools or a usage window runs out, then the next soonest.
    SoonestReset,
}

/// The cooldown policy of `routing.cooldown` (two fields of the old `Policy`,
/// scheduler.rs:262-321). The account-level `disable-cooling` is not here: ck-provider
/// resolves it per account and it arrives in [`Failed::cooling_disabled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoolingRules {
    /// routing.cooldown.transient-error-cooldown-seconds: int, 0 = 60s, negative disables.
    pub transient_error_cooldown_seconds: i64,
    /// routing.cooldown.max-trusted-cooldown (cooker only): the first bound on a quota
    /// reset an upstream states; zero trusts every reset, as Go does.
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

/// What a classified failure asks of cooldowns (old `ErrorAction`, scheduler.rs:432-441).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Action {
    /// A configured request-scoped rule decided this outcome.
    pub matched: bool,
    pub stop: bool,
    pub cooldown: bool,
    pub force_cooldown: bool,
}

/// One attempt's result as the cooldown transition reads it (old `Outcome` with its
/// `ExecError`, after ck-provider classified the error).
#[derive(Debug, Clone, PartialEq)]
pub enum Observed {
    Success,
    /// A result that must not change availability: old `Outcome::Neutral` and
    /// `Outcome::Cancelled`.
    Neutral,
    Failure(Failed),
}

/// A classified failure: the values old `apply` computed from the `ExecError` with
/// `classify` and `Policy`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Failed {
    /// The error's own status (`ExecError::status`), kept in the cooldown.
    pub status: u16,
    /// `classify::go_status`: the status Go's rules see.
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
    /// Old `Policy::error_action` for this credential.
    pub action: Action,
    /// The account's resolved cooling switch (old `Policy::cooling_disabled`, credential
    /// metadata, then its compatibility entry, then global; scheduler.rs:506-510).
    pub cooling_disabled: bool,
}

/// The candidate data a strategy and the availability checks read; ck-provider implements
/// it. Every method reads precomputed fields and takes no lock.
pub trait Member {
    /// The credential id.
    fn id(&self) -> &str;
    /// The provider key, for cross-provider grouping.
    fn provider(&self) -> &str;
    /// Old `weight` (scheduler.rs:587-603).
    fn weight(&self) -> i64;
    /// The account's cooldown-key model (old `admission`'s return value, account prefix
    /// removed). Keys cooldowns, availability and probes; never the rotation key.
    fn model(&self) -> &str;
    /// This pick's usage-window snapshot (replaces the old `Ranks` closure).
    fn windows(&self) -> &Windows;
    /// The token fingerprint old `credentials_changed` compared (no secret material).
    fn tokens(&self) -> &str;
}

/// What [`Upstream::acquire`] picks from.
pub enum Choice<'a> {
    /// No usable binding: distribute over the highest tier's members.
    Fresh {
        tier: &'a [&'a dyn Member],
        strategy: Strategy,
        /// The request's provider order (old `Selection::provider_keys`).
        providers: &'a [String],
        /// The rotation key: the public route model, account prefix included (old
        /// `canonical_model(selection.model)`, scheduler.rs:1144).
        route: &'a str,
    },
    /// Keep a bound member; rotation state is not read or written (old `pick_legacy`
    /// returns on a binding hit).
    Sticky { member: &'a dyn Member },
}

/// The member [`Upstream::acquire`] took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Acquired {
    /// Index into the tier (`0` for a sticky pick).
    pub index: usize,
    /// The generation the attempt carries (old `reserve_probe`'s return value).
    pub generation: u32,
    /// The dispatch stamp (old `dispatch`).
    pub seq: u64,
}

/// Why no eligible member is ready (old `ready`'s failure branch, runtime/state.rs:1440-1458).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unavailable {
    /// Every eligible member is in a quota cooldown: answer like a model cooldown.
    pub cooldown: bool,
    /// The shortest wait among them.
    pub wait: Option<Duration>,
    /// The latest-ending recorded failure.
    pub cause: Option<String>,
}

/// Old `admits` (scheduler.rs:1294-1296): weighted round-robin skips non-positive weights.
/// `strategy` is the route's own (a `load-balancers` route is always random).
pub fn admits(member: &dyn Member, strategy: Strategy) -> bool {
    State::admits(member, strategy)
}

/// Go `isCredentialRetryRoundStatus` (old scheduler.rs:586-589; ck-provider's `classify`
/// re-exports it).
pub fn retry_status(status: u16) -> bool {
    matches!(status, 403 | 408 | 429 | 500 | 502 | 503 | 504)
}

struct Inner {
    state: State,
    rng: fastrand::Rng,
    /// The installed configuration's rules, for restoring saved cooldowns (old store
    /// `policy`, replaced on every publication). A result uses the rules of the request it
    /// belongs to ([`Upstream::apply`]).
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

    /// Replaces the rules with a published configuration's (old `publish_policy`,
    /// runtime/state.rs:562-573): later restores use them; the state stays.
    pub fn set_rules(&self, rules: CoolingRules) {
        self.lock().rules = rules;
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Which of `members` are ready now: no cooldown or probe hold on their model key and
    /// no rejected tokens (old `ready`'s candidate filter, runtime/state.rs:1435-1438).
    pub fn ready(&self, members: &[&dyn Member], now: Instant) -> Vec<bool> {
        let inner = self.lock();
        members.iter().map(|m| inner.state.is_ready(*m, now)).collect()
    }

    /// Old `ready`'s failure branch over the eligible members (runtime/state.rs:1440-1458).
    pub fn unavailable(&self, eligible: &[&dyn Member], now: Instant) -> Unavailable {
        let inner = self.lock();
        let s = &inner.state;
        let cause = eligible
            .iter()
            .filter_map(|m| s.last_error(m.id(), m.model()))
            .max_by_key(|c| c.deadline)
            .map(|c| c.error.clone());
        let wait = eligible.iter().filter_map(|m| s.wait(m.id(), m.model(), now)).min();
        Unavailable {
            cooldown: !eligible.is_empty() && eligible.iter().all(|m| s.quota_cooling(m.id(), m.model(), now)),
            wait: if eligible.is_empty() { None } else { wait },
            cause,
        }
    }

    /// The quota side of old runtime/state.rs:2472-2478 in one lock: re-check
    /// availability, distribute (fresh) or keep the binding (sticky), reserve the probe of
    /// the picked member's model key (scheduler.rs:964-978) and take the dispatch stamp
    /// (:1332-1335). `None`: nothing in the tier, or the bound member, is ready.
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

    /// A further upstream dispatch of an acquired member (old `Lease::redispatch`,
    /// runtime/state.rs:1645-1652): each send of a pick, and each model of an alias pool,
    /// is stamped right before it runs (Go `nextExecutionSeq` per dispatch).
    pub fn dispatch(&self) -> u64 {
        self.lock().state.dispatch()
    }

    /// Whether `member`'s tokens were rejected (old `tokens_rejected`).
    pub fn tokens_rejected(&self, member: &dyn Member) -> bool {
        self.lock().state.tokens_rejected(member)
    }

    /// The upstream accepted the attempt (its first deliverable response); old
    /// `accept_probe_picked` (scheduler.rs:925-947).
    pub fn accept_probe_picked(&self, id: &str, model: &str, generation: u32, now: Instant) {
        self.lock().state.accept_probe_picked(id, model, generation, now);
    }

    /// Applies one attempt's result (old `record_dispatched`, scheduler.rs:1336-1372) under
    /// `rules`, the cooling rules of the configuration the attempt's request was served from
    /// (old `Lease::policy`, runtime/state.rs:1624-1683), not a later publication's.
    #[expect(clippy::too_many_arguments, reason = "old record_dispatched's arguments")]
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

    /// Whether credential `id` still holds the rejected token fingerprint `tokens` (old
    /// `tokens_rejected` for a credential outside a pick, e.g. the store's scan).
    pub fn tokens_rejected_for(&self, id: &str, tokens: &str) -> bool {
        self.lock().state.rejected_tokens(id, tokens)
    }

    /// Records rejected tokens (old `reject_tokens`).
    pub fn reject_tokens(&self, id: &str, tokens: &str) {
        self.lock().state.reject_tokens(id, tokens);
    }

    /// Clears one credential's cooldowns and probes, returning the models that were
    /// cooling (the quota half of old `reset`, scheduler.rs:1713-1726).
    pub fn reset(&self, id: &str) -> Vec<String> {
        self.lock().state.reset(id)
    }

    /// The rotation half of old `configure` (scheduler.rs:840-852): rotations, cursors and
    /// `soonest-reset` probes restart; cooldowns stay.
    pub fn reset_rotation(&self) {
        let mut inner = self.lock();
        inner.state.rotations.clear();
        inner.state.cursors.clear();
        inner.state.probes.clear();
    }

    /// Keeps only the state of `ids` (the quota half of old `reconcile`; not wired, 9.x).
    pub fn reconcile(&self, ids: &[&str]) {
        self.lock().state.reconcile(ids);
    }

    /// Old `clear_disabled` with each credential's "disabled or cooling disabled" flag
    /// (not wired, 9.x).
    pub fn clear_disabled(&self, credentials: &[(&str, bool)]) -> bool {
        self.lock().state.clear_disabled(credentials)
    }

    /// Unexpired cooldowns of one credential (old `cooldowns_of`; management, 9.x).
    pub fn cooldowns_of(&self, id: &str, now: Instant) -> Vec<CooldownState> {
        self.lock().state.cooldowns_of(id, now)
    }

    /// Old `reset_cooldowns` (management, 9.x).
    pub fn reset_cooldowns(&self, id: &str) -> Vec<String> {
        self.lock().state.reset_cooldowns(id)
    }

    /// Old `clear_unauthorized` (9.x).
    pub fn clear_unauthorized(&self, id: &str, now: Instant) -> bool {
        self.lock().state.clear_unauthorized(id, now)
    }

    /// Old `records` (persistence, 9.1).
    pub fn records(&self, id: &str, provider: &str, now: Instant, wall: SystemTime) -> Vec<Record> {
        self.lock().state.records(id, provider, now, wall)
    }

    /// Old `restore` (persistence, 9.1).
    pub fn restore(&self, id: &str, record: &Record, has_model_records: bool, now: Instant, wall: SystemTime) -> bool {
        let mut inner = self.lock();
        let cap = inner.rules.max_trusted_cooldown;
        inner.state.restore(id, record, has_model_records, cap, now, wall)
    }

    /// How long the member's model key waits, if it does (old `wait`).
    pub fn wait(&self, id: &str, model: &str, now: Instant) -> Option<Duration> {
        self.lock().state.wait(id, model, now)
    }

    /// Old `cooling`: a live cooldown on the member's model key or the credential.
    pub fn cooling(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.cooling(id, model, now)
    }

    /// The generation of an attempt that no pick produced (old
    /// `outside_selection_generation`): it answers no bounded window.
    pub fn outside_selection_generation(&self) -> u32 {
        self.lock().state.outside_selection_generation()
    }

    /// Old `quota_cooling`: a live quota cooldown on the model key or the credential.
    pub fn quota_cooling(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.quota_cooling(id, model, now)
    }

    /// Inspection for the migrated scheduler tests: no rotation state is kept.
    #[doc(hidden)]
    pub fn rotations_is_empty(&self) -> bool {
        let inner = self.lock();
        inner.state.rotations.is_empty() && inner.state.cursors.is_empty()
    }

    /// The current generation (what old test-only `record` passed as the pick's).
    pub fn generation(&self) -> u32 {
        self.lock().state.generation
    }

    /// Old `retry_eligible`.
    pub fn retry_eligible(&self, id: &str, model: &str, now: Instant) -> bool {
        self.lock().state.retry_eligible(id, model, now)
    }
}

/// Go `canonicalModelKey`: the model without its terminal `(thinking)` suffix.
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
