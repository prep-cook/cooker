// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs (SessionKeys,
// session_keys :773-792; configure :833-852; pick_session, pick_legacy :1013-1085;
// session_result :1086-1135; reset :1713-1726; reconcile :1934-1941; clear_disabled
// :1923-1932) and crates/ck-server/src/runtime/state.rs (AcquireError, Outcome :1463-1479,
// :1584-1594; ready :1414-1461; select_ranked :2459-2491; accept_probe :2647-2661;
// record_model :2672-2709). Rewritten where the old single `&mut Scheduler` became the
// `Selector` lock over the bindings plus ck-quota's `Upstream` lock; the branch bodies are
// the old ones (see verification.md, slice 2 track S).
//! Selection (slice-2-plan §2.1, §2.3, §5.1): session and LCP bindings, tiers, the strategy
//! mapping, and the `Selector` that orders them around ck-quota's `Upstream`. Lock order:
//! the `Selector` lock, then the `Upstream` lock; no lock is held across `.await` (every
//! method is synchronous).

pub mod affinity;
pub mod balance;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ck_config::routing::{Routing, Strategy as Configured};
use ck_quota::upstream::{
    Action, Choice, CoolingRules, Failed, Member, Observed, Strategy, Upstream, admits, canonical_model,
};

use crate::lcp;

use self::affinity::bind_dispatch;

/// The candidate view the orchestration reads (slice-2-plan §2.3); ck-provider implements it
/// for `ProviderCandidate`. Every method reads precomputed fields.
pub trait Candidate: Member {
    /// The `routing.providers` / `load-balancers` selectors that name this candidate: its
    /// `api-keys` entry name (and, for a login file, its type and `type/file` forms).
    fn selector_names(&self) -> &[String];
    /// The account prefix (old `credential_prefix`), for `excludes_direct`.
    fn prefix(&self) -> &str;
    /// Old `priority`.
    fn priority(&self) -> i64;
    fn disabled(&self) -> bool;
    /// The credential's own `request_retry` (old `retry_limit` before the global fallback).
    fn retry_limit(&self) -> Option<usize>;
    /// The resolved account cooling switch (old `Policy::cooling_disabled`).
    fn cooling_disabled(&self) -> bool;
    /// The credential revision; a result or acceptance for an older one is ignored.
    fn revision(&self) -> u64;
}

/// A classified failure (old `ExecError` after `classify` and `error_action`); ck-provider
/// builds it. The account's cooling switch is not here: it comes from the candidate.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Failure {
    pub status: u16,
    pub go_status: u16,
    pub retry_after: Option<Duration>,
    pub text: String,
    pub model_support: bool,
    pub cloudflare: bool,
    pub invalid_grant: bool,
    pub credential_scoped: bool,
    pub action: Action,
}

/// One attempt's result (old `runtime::state::Outcome`, with a classified failure).
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Success,
    Failure(Failure),
    /// A failure that must not change availability (compact request faults, a missing
    /// count_tokens endpoint).
    Neutral(Failure),
    /// The client went away before the response finished.
    Cancelled,
}

/// The `Failure -> Observed` mapping (slice-2-plan §2.3): every flag carries over, and
/// `cooling_disabled` is the candidate's resolved switch.
pub fn observed(outcome: &Outcome, cooling_disabled: bool) -> Observed {
    match outcome {
        Outcome::Success => Observed::Success,
        Outcome::Neutral(_) | Outcome::Cancelled => Observed::Neutral,
        Outcome::Failure(f) => Observed::Failure(Failed {
            status: f.status,
            go_status: f.go_status,
            retry_after: f.retry_after,
            text: f.text.clone(),
            model_support: f.model_support,
            cloudflare: f.cloudflare,
            invalid_grant: f.invalid_grant,
            credential_scoped: f.credential_scoped,
            action: f.action,
            cooling_disabled,
        }),
    }
}

/// Why nothing was picked (old `AcquireError` without `Prepare`, which is the executor's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcquireError {
    /// No candidate is ready. `retry_after` is set when candidates exist but are all
    /// blocked (Go `auth_unavailable`); unset means none is eligible (`auth_not_found`).
    Unavailable {
        retry_after: Option<Duration>,
        cause: Option<String>,
    },
    /// Every eligible candidate is quota-cooling for this model.
    Cooldown { wait: Duration, cause: Option<String> },
}

/// The route of a request (the old `Selection`'s route fields).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteMatch {
    /// The route model: the requested model, thinking suffix kept, account prefix included.
    pub model: String,
    /// Provider keys that may serve it, in preference order (old `provider_keys`).
    pub providers: Vec<String>,
    /// A `load-balancers` route: its targets' entry names, left to right.
    pub load_balancer: Option<Vec<String>>,
    pub retry_round: usize,
}

/// The request's explicit session (the old `Selection`'s session fields). `subagent` is
/// ck-provider's `is_subagent_session(session, parent)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionKeys {
    pub session: Option<String>,
    pub parent: Option<String>,
    pub fork: bool,
    pub subagent: bool,
}

/// What [`Selector::pick`] reads about the request.
#[derive(Clone, Copy)]
pub struct Selection<'a> {
    /// The `routing` of the configuration the request was served from (old `Lease::policy`):
    /// exclusions, order, strategy, retries, affinity settings and cooling rules stay those
    /// of the request's version when a later publication changes them (design §11).
    pub routing: &'a Routing,
    pub route: &'a RouteMatch,
    pub session: &'a SessionKeys,
    /// The LCP contract of a request without an explicit session.
    pub lcp: Option<&'a lcp::Request>,
    /// Credential ids already tried in this request.
    pub exclude: &'a [String],
}

/// What selection reads about one request, kept for its attempts' results (design §5:
/// the request's configuration, its `RouteMatch`, `SessionKeys` and LCP contract): a result
/// written after the handler moved on still names the request's bindings and policy.
#[derive(Clone)]
pub struct Routed {
    /// The request’s pinned routing policy, including any router provider scope.
    pub routing: Arc<Routing>,
    pub route: RouteMatch,
    pub session: SessionKeys,
    pub lcp: Option<lcp::Request>,
}

impl Routed {
    /// The selection of this request with `exclude` tried.
    pub fn selection<'a>(&'a self, exclude: &'a [String]) -> Selection<'a> {
        Selection {
            routing: &self.routing,
            route: &self.route,
            session: &self.session,
            lcp: self.lcp.as_ref(),
            exclude,
        }
    }
}

/// How the candidate was chosen (design §13 attempt record).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pick {
    /// A live binding was kept.
    Sticky,
    /// A binding existed but its credential is not available: a fresh pick replaced it.
    Rebind,
    Fresh,
}

/// A picked candidate and the stamps its results answer with.
#[derive(Debug, Clone, PartialEq)]
pub struct Picked {
    /// Index into the candidates passed to [`Selector::pick`].
    pub index: usize,
    pub pick: Pick,
    pub id: String,
    /// The cooldown-key model (`Member::model`).
    pub model: String,
    pub revision: u64,
    /// Old `reserve_probe`'s generation.
    pub generation: u32,
    /// Old `dispatch` stamp.
    pub seq: u64,
    pub lcp: Option<lcp::Match>,
}

/// A selection's affinity keys: the session, and its parent or alias when distinct.
struct AffinityKeys {
    primary: affinity::Key,
    fallback: Option<affinity::Key>,
}

fn session_keys(route: &RouteMatch, session: &SessionKeys) -> Option<AffinityKeys> {
    let primary = session.session.as_deref().filter(|s| !s.is_empty())?;
    let scope = route.providers.join(",");
    let model = canonical_model(&route.model).to_owned();
    let parent = session.parent.clone().unwrap_or_default();
    let fallback = (!parent.is_empty() && parent != primary).then(|| (scope.clone(), model.clone(), parent.clone()));
    Some(AffinityKeys {
        primary: (scope, model, primary.to_owned()),
        fallback,
    })
}

struct Inner {
    affinity: affinity::Cache,
    lcp: lcp::Matcher,
    /// The installed configuration's routing: what [`Selector::configure`] compares a
    /// publication with, and the live affinity switch (old `affinity_off`). Everything else
    /// a selection or result reads comes from its own request's [`Selection::routing`].
    routing: Routing,
}

/// Old `Scheduler::affinity` (scheduler.rs:853-856): session affinity under the request's
/// routing, unless the installed one has since turned it off.
fn affinity(inner: &Inner, routing: &Routing) -> bool {
    routing.session_affinity && inner.routing.session_affinity
}

/// The cooling rules of a configuration's `routing` (the old `Policy` fields ck-quota reads).
pub fn cooling_rules(routing: &Routing) -> CoolingRules {
    CoolingRules {
        transient_error_cooldown_seconds: routing.transient_error_cooldown_seconds,
        max_trusted_cooldown: routing.max_trusted_cooldown,
    }
}

/// Session/LCP bindings and the orchestration around [`Upstream`].
pub struct Selector {
    inner: Mutex<Inner>,
    upstream: Arc<Upstream>,
}

impl Selector {
    pub fn new(routing: Routing, upstream: Arc<Upstream>) -> Self {
        let lcp = lcp::Matcher::new(lcp::Limits {
            ttl: routing.session_affinity_ttl,
            ..Default::default()
        });
        Self {
            inner: Mutex::new(Inner {
                affinity: affinity::Cache::default(),
                lcp,
                routing,
            }),
            upstream,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn upstream(&self) -> &Arc<Upstream> {
        &self.upstream
    }

    /// Inspection for the migrated 546ca49d runtime tests (old `Runtime::policy()`): the
    /// installed routing.
    #[doc(hidden)]
    pub fn routing(&self) -> Routing {
        self.lock().routing.clone()
    }

    /// Old `configure`: a change of strategy or affinity settings restarts the rotation
    /// (ck-quota `reset_rotation`), the bindings and the matcher; cooldowns stay.
    pub fn configure(&self, next: Routing) {
        let mut inner = self.lock();
        let previous = &inner.routing;
        if previous.strategy != next.strategy
            || previous.session_affinity != next.session_affinity
            || previous.session_affinity_ttl != next.session_affinity_ttl
            || previous.session_affinity_subagents != next.session_affinity_subagents
        {
            self.upstream.reset_rotation();
            inner.affinity.clear();
            inner.lcp.reset(lcp::Limits {
                ttl: next.session_affinity_ttl,
                ..Default::default()
            });
        }
        inner.routing = next;
    }

    /// Picks a candidate (old `ready` + `pick_session` + `reserve_probe` + `dispatch`,
    /// runtime/state.rs:2472-2478, in one `Selector` lock with one `Upstream::acquire`).
    pub fn pick(
        &self,
        selection: Selection<'_>,
        candidates: &[&dyn Candidate],
        now: Instant,
    ) -> Result<Picked, AcquireError> {
        self.pick_inner(selection, candidates, now, true)
    }

    /// Reads the binding during selection; the caller binds only after passing local fences.
    pub fn pick_for_dispatch(
        &self,
        selection: Selection<'_>,
        candidates: &[&dyn Candidate],
        now: Instant,
    ) -> Result<Picked, AcquireError> {
        self.pick_inner(selection, candidates, now, false)
    }

    fn pick_inner(
        &self,
        selection: Selection<'_>,
        candidates: &[&dyn Candidate],
        now: Instant,
        bind: bool,
    ) -> Result<Picked, AcquireError> {
        let mut inner = self.lock();
        let routing = selection.routing;
        // `load-balancers` routes stay sticky whatever `session-affinity` says (§4.2).
        let bindings = affinity(&inner, routing) || selection.route.load_balancer.is_some();
        let Inner { affinity, lcp, .. } = &mut *inner;
        let route = selection.route;
        let strategy = strategy(route.load_balancer.is_some(), routing.strategy);
        // Old `ready`'s eligibility filter.
        let eligible: Vec<usize> = (0..candidates.len())
            .filter(|i| {
                let c = candidates[*i];
                !c.disabled()
                    && !selection.exclude.iter().any(|e| e == c.id())
                    && !balance::out_of_scope(&routing.providers, c, &route.model)
                    && c.retry_limit().unwrap_or(routing.request_retry) >= route.retry_round
                    && admits(c as &dyn Member, strategy)
            })
            .collect();
        let members: Vec<&dyn Member> = eligible.iter().map(|i| candidates[*i] as &dyn Member).collect();
        let ready_flags = self.upstream.ready(&members, now);
        let ready: Vec<usize> = eligible
            .iter()
            .zip(&ready_flags)
            .filter(|(_, r)| **r)
            .map(|(i, _)| *i)
            .collect();
        if ready.is_empty() {
            let u = self.upstream.unavailable(&members, now);
            if u.cooldown {
                return Err(AcquireError::Cooldown {
                    wait: u.wait.unwrap_or_default(),
                    cause: u.cause,
                });
            }
            return Err(AcquireError::Unavailable {
                retry_after: u.wait,
                cause: u.cause,
            });
        }
        let find = |id: &str| ready.iter().copied().find(|i| candidates[*i].id() == id);
        let fresh = || self.fresh(route, routing, strategy, &ready, candidates, now);
        let sticky = |i: usize| {
            self.upstream
                .acquire(
                    Choice::Sticky {
                        member: candidates[i] as &dyn Member,
                    },
                    now,
                )
                .map(|a| (i, a))
        };
        let picked = |(i, a): (usize, ck_quota::upstream::Acquired), pick: Pick, lcp: Option<lcp::Match>| {
            let c = candidates[i];
            Picked {
                index: i,
                pick,
                id: c.id().to_owned(),
                model: c.model().to_owned(),
                revision: c.revision(),
                generation: a.generation,
                seq: a.seq,
                lcp,
            }
        };
        let unavailable = || AcquireError::Unavailable {
            retry_after: None,
            cause: None,
        };
        // Old `pick_session`: the LCP binding of a request without an explicit session.
        if let Some(request) = selection.lcp.filter(|_| bindings) {
            let namespace = request.namespace(&route.model);
            let found = lcp.find_for_selection(&namespace, request.prepared(), now, bind);
            // A known trajectory stays on its credential while that one is available.
            if let Some(found) = found.as_ref()
                && let Some(i) = find(&found.auth)
                && let Some(got) = sticky(i)
            {
                return Ok(picked(got, Pick::Sticky, Some(found.clone())));
            }
            let got = fresh().ok_or_else(unavailable)?;
            let pick = if found.is_some() { Pick::Rebind } else { Pick::Fresh };
            let mut picked = picked(got, pick, None);
            if bind {
                bind_dispatch(&mut inner, selection, &mut picked, now);
            }
            return Ok(picked);
        }
        // Old `pick_legacy`.
        let ttl = routing.session_affinity_ttl;
        let Some(keys) = bindings.then(|| session_keys(route, selection.session)).flatten() else {
            let got = fresh().ok_or_else(unavailable)?;
            return Ok(picked(got, Pick::Fresh, None));
        };
        affinity.sweep(now, ttl);
        let subagent = !selection.session.fork && selection.session.subagent;
        let primary = if bind {
            affinity.get_and_refresh(&keys.primary, now, ttl)
        } else {
            affinity.get(&keys.primary, now)
        };
        let bound = match primary {
            Some(id) => Some(id),
            None => keys
                .fallback
                .as_ref()
                .and_then(|fallback| affinity.get(fallback, now))
                .filter(|_| !subagent || routing.session_affinity_subagents),
        };
        // A bound credential that is no longer available is replaced, not inherited.
        let reuse = bound.as_deref().and_then(find).and_then(sticky);
        let (got, pick) = match reuse {
            Some(got) => (got, Pick::Sticky),
            None => (
                fresh().ok_or_else(unavailable)?,
                if bound.is_some() { Pick::Rebind } else { Pick::Fresh },
            ),
        };
        let mut picked = picked(got, pick, None);
        if bind {
            bind_dispatch(&mut inner, selection, &mut picked, now);
        }
        Ok(picked)
    }

    pub fn bind_dispatch(&self, selection: Selection<'_>, picked: &mut Picked, now: Instant) {
        bind_dispatch(&mut self.lock(), selection, picked, now);
    }

    /// Old `pick_unbound` after the tiers: the highest tier with a ready candidate goes to
    /// `Upstream::acquire`.
    fn fresh(
        &self,
        route: &RouteMatch,
        routing: &Routing,
        strategy: Strategy,
        ready: &[usize],
        candidates: &[&dyn Candidate],
        now: Instant,
    ) -> Option<(usize, ck_quota::upstream::Acquired)> {
        let refs: Vec<&dyn Candidate> = ready.iter().map(|i| candidates[*i]).collect();
        for top in balance::tiers(route, &routing.providers, &refs) {
            let tier: Vec<&dyn Member> = top.iter().map(|j| refs[*j] as &dyn Member).collect();
            let choice = Choice::Fresh {
                tier: &tier,
                strategy,
                providers: &route.providers,
                route: &route.model,
            };
            if let Some(got) = self.upstream.acquire(choice, now) {
                return Some((ready[top[got.index]], got));
            }
        }
        None
    }

    /// A new upstream dispatch of `picked` (old `Lease::redispatch`, runtime/state.rs:
    /// 1645-1652): stamped right before each send, so a cooldown recorded before it no longer
    /// predates the attempt (Go `nextExecutionSeq` per dispatch; dispatch/attempt.rs:348).
    pub fn redispatch(&self, picked: &mut Picked) {
        let _inner = self.lock();
        picked.seq = self.upstream.dispatch();
    }

    /// Old runtime `blocked` (runtime/state.rs:2526-2531) for one execution-state key: a
    /// live cooldown on `model` or on the whole credential, or rejected tokens. OAuth grant
    /// blocks do not exist in this slice.
    pub fn blocked(&self, candidate: &dyn Candidate, model: &str, now: Instant) -> bool {
        let _inner = self.lock();
        self.upstream.cooling(candidate.id(), model, now) || self.upstream.tokens_rejected(candidate as &dyn Member)
    }

    /// Old `retry_wait` (runtime/state.rs:2600-2645): how long until another retry round
    /// may start, or `None` when no candidate gets one or the wait exceeds
    /// `max-retry-interval`. `candidates` are the request's (old `admission` over the
    /// store), `attempted` the credentials this round sent to, `routing` the request's.
    pub fn retry_wait(
        &self,
        routing: &Routing,
        route: &RouteMatch,
        candidates: &[&dyn Candidate],
        status: u16,
        attempted: &[String],
        now: Instant,
    ) -> Option<Duration> {
        let _inner = self.lock();
        let strategy = strategy(route.load_balancer.is_some(), routing.strategy);
        let wait = candidates
            .iter()
            .filter(|c| !c.disabled())
            .filter(|c| {
                c.retry_limit().unwrap_or(routing.request_retry) > route.retry_round
                    && admits(**c as &dyn Member, strategy)
            })
            .filter(|c| {
                self.upstream.retry_eligible(c.id(), c.model(), now)
                    && !self.upstream.tokens_rejected(**c as &dyn Member)
            })
            .map(|c| {
                let wait = self.upstream.wait(c.id(), c.model(), now).unwrap_or_default();
                if status == 429 && attempted.iter().any(|a| a == c.id()) && !c.cooling_disabled() {
                    wait.max(Duration::from_secs(10))
                } else {
                    wait
                }
            })
            .min()?;
        (wait <= routing.max_retry_interval).then_some(wait)
    }

    /// The upstream's first deliverable response (old `Lease::accepted` /
    /// `accept_probe`): frees the probe the pick reserved, unless the credential changed.
    pub fn accepted(&self, picked: &Picked, candidate: &dyn Candidate, now: Instant) {
        let _inner = self.lock();
        if candidate.id() != picked.id || candidate.revision() != picked.revision {
            return;
        }
        self.upstream
            .accept_probe_picked(&picked.id, &picked.model, picked.generation, now);
    }

    /// Records one attempt's result (old `record_model`): first ck-quota's transition
    /// (old `record_dispatched`) with the candidate's cooling switch and the request's
    /// cooling rules, then the bindings (old `session_result`), in one `Selector` lock. A
    /// result for a credential edited or re-created since the pick is ignored.
    pub fn record(
        &self,
        selection: Selection<'_>,
        picked: &Picked,
        candidate: &dyn Candidate,
        outcome: &Outcome,
        now: Instant,
    ) {
        let mut inner = self.lock();
        if candidate.id() != picked.id || candidate.revision() != picked.revision {
            return;
        }
        let observed = observed(outcome, candidate.cooling_disabled());
        self.upstream.apply(
            &picked.id,
            &picked.model,
            &observed,
            &cooling_rules(selection.routing),
            picked.generation,
            picked.seq,
            now,
        );
        session_result(&mut inner, selection, &picked.id, outcome, picked.lcp.as_ref(), now);
    }

    /// The binding half of [`Self::record`] alone (old `session_result`), for a result
    /// that must not change availability, and for replaying Go's selector goldens.
    pub fn session_result(
        &self,
        selection: Selection<'_>,
        id: &str,
        outcome: &Outcome,
        lcp: Option<&lcp::Match>,
        now: Instant,
    ) {
        let mut inner = self.lock();
        session_result(&mut inner, selection, id, outcome, lcp, now);
    }

    /// Inspection for the migrated 546ca49d scheduler tests (they assert on the matcher
    /// and binding cache directly); not part of the selection seam.
    #[doc(hidden)]
    pub fn lcp_find(&self, namespace: &str, prepared: &lcp::Prepared, now: Instant) -> Option<lcp::Match> {
        self.lock().lcp.find(namespace, prepared, now)
    }

    #[doc(hidden)]
    pub fn affinity_get(&self, key: &affinity::Key, now: Instant) -> Option<String> {
        self.lock().affinity.get(key, now)
    }

    #[doc(hidden)]
    pub fn affinity_is_empty(&self) -> bool {
        self.lock().affinity.is_empty()
    }

    /// Old `reset`: the credential's bindings go, then its cooldowns and probes; returns
    /// the models that were cooling.
    pub fn reset(&self, id: &str) -> Vec<String> {
        let mut inner = self.lock();
        inner.affinity.invalidate(id);
        inner.lcp.invalidate(id);
        self.upstream.reset(id)
    }

    /// Old `reconcile` (not wired, 9.x): keeps the bindings and quota state of `ids`.
    pub fn reconcile(&self, ids: &[&str]) {
        let mut inner = self.lock();
        inner.affinity.retain(|id| ids.contains(&id));
        inner.lcp.retain(|id| ids.contains(&id));
        self.upstream.reconcile(ids);
    }

    /// Old `clear_disabled` (not wired, 9.x): drops the cooldowns of candidates that are
    /// disabled or have cooling disabled.
    pub fn clear_disabled(&self, candidates: &[&dyn Candidate]) -> bool {
        let _inner = self.lock();
        let flags: Vec<(&str, bool)> = candidates
            .iter()
            .map(|c| (c.id(), c.disabled() || c.cooling_disabled()))
            .collect();
        self.upstream.clear_disabled(&flags)
    }
}

/// Old `session_result`: success refreshes the session's bindings to this credential, a
/// failure that cools releases them; request-scoped and transport failures leave them.
/// It reads only `Failure.action.cooldown` (old `:1100`), not the cooling switch.
fn session_result(
    inner: &mut Inner,
    selection: Selection<'_>,
    id: &str,
    outcome: &Outcome,
    lcp: Option<&lcp::Match>,
    now: Instant,
) {
    let route = selection.route;
    if !(affinity(inner, selection.routing) || route.load_balancer.is_some()) {
        return;
    }
    let success = match outcome {
        Outcome::Success => true,
        Outcome::Failure(error) if error.action.cooldown => false,
        _ => return,
    };
    if let Some(request) = selection.lcp {
        let namespace = request.namespace(&route.model);
        if success {
            inner.lcp.touch(&namespace, request.prepared(), id, now);
        } else {
            let generation = lcp.map_or(0, |m| m.access);
            inner
                .lcp
                .remove(&namespace, &request.prepared().fingerprints, id, generation, now);
        }
        if lcp.is_some() {
            return;
        }
    }
    let Some(keys) = session_keys(route, selection.session) else {
        return;
    };
    let mut targets = vec![keys.primary.clone()];
    if let Some(fallback) = keys.fallback
        && !selection.session.subagent
    {
        targets.push(fallback);
    }
    let ttl = selection.routing.session_affinity_ttl;
    for key in &targets {
        if success {
            inner.affinity.touch(key, id, now, ttl);
        } else {
            inner.affinity.compare_and_delete(key, id);
        }
    }
}

/// The in-tier strategy a route uses (slice-2-plan §2.3 `strategy`). A `load-balancers`
/// route is always random (owner 2026-11-19, §4.2); any other route maps the configured
/// value exhaustively, so a new variant on either side fails to compile.
pub fn strategy(load_balancer: bool, configured: Configured) -> Strategy {
    if load_balancer {
        return Strategy::Random;
    }
    match configured {
        Configured::Random => Strategy::Random,
        Configured::RoundRobin => Strategy::RoundRobin,
        Configured::FillFirst => Strategy::FillFirst,
        Configured::WeightedRoundRobin => Strategy::WeightedRoundRobin,
        Configured::SoonestReset => Strategy::SoonestReset,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // New (slice 2, §6.3; ablations 49 and 54).
    #[test]
    fn configured_strategies_map_one_to_one_and_load_balancers_are_random() {
        for (configured, expected) in [
            (Configured::Random, Strategy::Random),
            (Configured::RoundRobin, Strategy::RoundRobin),
            (Configured::FillFirst, Strategy::FillFirst),
            (Configured::WeightedRoundRobin, Strategy::WeightedRoundRobin),
            (Configured::SoonestReset, Strategy::SoonestReset),
        ] {
            assert_eq!(strategy(false, configured), expected, "{configured:?}");
            assert_eq!(strategy(true, configured), Strategy::Random, "{configured:?}");
        }
    }
}
