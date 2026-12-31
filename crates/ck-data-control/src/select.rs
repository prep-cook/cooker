//! Selection: session and LCP bindings, tiers, the strategy
//! mapping, and the `Selector` that orders them around ck-quota's `Upstream`. Lock order:
//! the `Selector` lock, then the `Upstream` lock; no lock is held across `.await` (every
//! method is synchronous).

pub mod affinity;
pub mod balance;

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ck_config::routing::{Routing, Strategy as Configured};
use ck_quota::upstream::{
    Action, Choice, CoolingRules, Failed, Member, Observed, Strategy, Upstream, admits, canonical_model,
};

use crate::lcp;

use self::affinity::bind_dispatch;

mod types;
pub use types::*;

/// A selection's affinity keys: the session, and its parent or alias when distinct.
struct AffinityKeys {
    primary: affinity::Key,
    fallback: Option<affinity::Key>,
}

fn session_keys(route: &RouteMatch, session: &SessionKeys) -> Option<AffinityKeys> {
    let primary = session.session.as_deref().filter(|s| !s.is_empty())?;
    let scope = route.providers.join(",");
    let model = canonical_model(&route.model);
    let key = |id: &str| (scope.clone(), model.to_owned(), id.to_owned(), session.caller.clone());
    let parent = session.parent.as_deref().filter(|p| !p.is_empty() && *p != primary);
    Some(AffinityKeys {
        primary: key(primary),
        fallback: parent.map(key),
    })
}

struct Inner {
    affinity: affinity::Cache,
    lcp: lcp::Matcher,
    /// The installed configuration's routing: what [`Selector::configure`] compares a
    /// publication with, and the live affinity switch. Everything else
    /// a selection or result reads comes from its own request's [`Selection::routing`].
    routing: Routing,
}

/// Session affinity under the request's routing, unless the installed one has since turned
/// it off.
fn affinity(inner: &Inner, routing: &Routing) -> bool {
    routing.session_affinity && inner.routing.session_affinity
}

/// Whether `routing` lets `c` serve `route` in retry round `round`, whatever cools.
fn eligible(c: &dyn Candidate, routing: &Routing, route: &RouteMatch, strategy: Strategy, round: usize) -> bool {
    !c.disabled()
        && !balance::out_of_scope(&routing.providers, c, &route.model)
        && c.retry_limit().unwrap_or(routing.request_retry) >= round
        && admits(c as &dyn Member, strategy)
}

/// The cooling rules of a configuration's `routing`.
pub fn cooling_rules(routing: &Routing) -> CoolingRules {
    CoolingRules {
        transient_error_cooldown_seconds: routing.transient_error_cooldown_seconds,
        max_trusted_cooldown: routing.max_trusted_cooldown,
    }
}

/// The credential the session is bound to, or its parent's. A binding selection refreshes
/// its own key.
fn bound_credential(
    cache: &mut affinity::Cache,
    keys: &AffinityKeys,
    selection: Selection<'_>,
    now: Instant,
    bind: bool,
) -> Option<String> {
    let ttl = selection.routing.session_affinity_ttl;
    cache.sweep(now, ttl);
    let subagent = !selection.session.fork && selection.session.subagent;
    let primary = if bind {
        cache.get_and_refresh(&keys.primary, now, ttl)
    } else {
        cache.get(&keys.primary, now)
    };
    match primary {
        Some(id) => Some(id),
        None => keys
            .fallback
            .as_ref()
            .and_then(|fallback| cache.get(fallback, now))
            .filter(|_| !subagent || selection.routing.session_affinity_subagents),
    }
}

/// The pick of candidate `i` with the stamps of its acquisition.
fn picked(
    candidates: &[&dyn Candidate],
    (i, a): (usize, ck_quota::upstream::Acquired),
    pick: Pick,
    lcp: Option<lcp::Match>,
) -> Picked {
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

    /// Inspection for tests: the installed routing.
    #[doc(hidden)]
    pub fn routing(&self) -> Routing {
        self.lock().routing.clone()
    }

    /// Installs `next`. A change of strategy or affinity settings restarts the rotation, the
    /// bindings and the matcher; cooldowns stay.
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

    /// Picks a candidate and binds the session to it, in one `Selector` lock.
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
        // `load-balancers` routes stay sticky whatever `session-affinity` says.
        let bindings = affinity(&inner, routing) || selection.route.load_balancer.is_some();
        let Inner { affinity, lcp, .. } = &mut *inner;
        let route = selection.route;
        let strategy = strategy(route.load_balancer.is_some(), routing.strategy);
        let ready = self.ready_indices(selection, strategy, candidates, now)?;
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
        let unavailable = || AcquireError::Unavailable {
            retry_after: None,
            cause: None,
        };
        // The LCP binding of a request without an explicit session.
        if let Some(request) = selection.lcp.filter(|_| bindings) {
            let namespace = request.namespace(&route.model);
            let found = lcp.find_for_selection(&namespace, request.prepared(), now, bind);
            // A known trajectory stays on its credential while that one is available.
            if let Some(found) = found.as_ref()
                && let Some(i) = find(&found.auth)
                && let Some(got) = sticky(i)
            {
                return Ok(picked(candidates, got, Pick::Sticky, Some(found.clone())));
            }
            let got = fresh().ok_or_else(unavailable)?;
            let pick = if found.is_some() { Pick::Rebind } else { Pick::Fresh };
            let mut picked = picked(candidates, got, pick, None);
            if bind {
                bind_dispatch(&mut inner, selection, &mut picked, now);
            }
            return Ok(picked);
        }
        let Some(keys) = bindings.then(|| session_keys(route, selection.session)).flatten() else {
            let got = fresh().ok_or_else(unavailable)?;
            return Ok(picked(candidates, got, Pick::Fresh, None));
        };
        let bound = bound_credential(affinity, &keys, selection, now, bind);
        // A bound credential that is no longer available is replaced, not inherited.
        let reuse = bound.as_deref().and_then(find).and_then(sticky);
        let (got, pick) = match reuse {
            Some(got) => (got, Pick::Sticky),
            None => (
                fresh().ok_or_else(unavailable)?,
                if bound.is_some() { Pick::Rebind } else { Pick::Fresh },
            ),
        };
        let mut picked = picked(candidates, got, pick, None);
        if bind {
            bind_dispatch(&mut inner, selection, &mut picked, now);
        }
        Ok(picked)
    }

    /// Whether a pick for `selection` finds one of `candidates` ready now, else why not. It
    /// takes nothing.
    pub fn can_pick(&self, s: Selection<'_>, candidates: &[&dyn Candidate], now: Instant) -> Result<(), AcquireError> {
        let strategy = strategy(s.route.load_balancer.is_some(), s.routing.strategy);
        self.ready_indices(s, strategy, candidates, now).map(drop)
    }

    /// The indices of the candidates that may serve now, or why none can.
    fn ready_indices(
        &self,
        selection: Selection<'_>,
        strategy: Strategy,
        candidates: &[&dyn Candidate],
        now: Instant,
    ) -> Result<Vec<usize>, AcquireError> {
        let (routing, route) = (selection.routing, selection.route);
        let eligible: Vec<usize> = (0..candidates.len())
            .filter(|i| {
                let c = candidates[*i];
                !selection.exclude.iter().any(|e| e == c.id())
                    && eligible(c, routing, route, strategy, route.retry_round)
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
        Ok(ready)
    }

    pub fn bind_dispatch(&self, selection: Selection<'_>, picked: &mut Picked, now: Instant) {
        bind_dispatch(&mut self.lock(), selection, picked, now);
    }

    /// A pick without a binding: the highest tier with a ready candidate goes to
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

    /// A new upstream dispatch of `picked`: stamped right before each send, so a cooldown
    /// recorded before it no longer predates the attempt.
    pub fn redispatch(&self, picked: &mut Picked) {
        picked.seq = self.upstream.dispatch();
    }

    /// Whether `candidate` cannot serve `model`: a live cooldown on the model or on the whole
    /// credential, or rejected tokens. OAuth grant blocks are not part of this check.
    pub fn blocked(&self, candidate: &dyn Candidate, model: &str, now: Instant) -> bool {
        self.upstream.blocked(candidate as &dyn Member, model, now)
    }

    /// How long until another retry round may start, or `None` when no candidate gets one or
    /// the wait exceeds `max-retry-interval`. `candidates` are the request's, `attempted` the
    /// credentials this round sent to, `routing` the request's.
    pub fn retry_wait(
        &self,
        routing: &Routing,
        route: &RouteMatch,
        candidates: &[&dyn Candidate],
        status: u16,
        attempted: &[String],
        now: Instant,
    ) -> Option<Duration> {
        let strategy = strategy(route.load_balancer.is_some(), routing.strategy);
        let eligible: Vec<&dyn Candidate> = (candidates.iter().copied())
            .filter(|c| eligible(*c, routing, route, strategy, route.retry_round + 1))
            .collect();
        let members: Vec<&dyn Member> = eligible.iter().map(|c| *c as &dyn Member).collect();
        let wait = (eligible.iter().zip(self.upstream.retry_waits(&members, now)))
            .filter_map(|(c, wait)| {
                let wait = wait?;
                if status == 429 && attempted.iter().any(|a| a == c.id()) && !c.cooling_disabled() {
                    Some(wait.max(Duration::from_secs(10)))
                } else {
                    Some(wait)
                }
            })
            .min()?;
        (wait <= routing.max_retry_interval).then_some(wait)
    }

    /// The upstream's first deliverable response frees the probe the pick reserved, unless the
    /// credential changed.
    pub fn accepted(&self, picked: &Picked, candidate: &dyn Candidate, now: Instant) {
        if candidate.id() != picked.id || candidate.revision() != picked.revision {
            return;
        }
        self.upstream
            .accept_probe_picked(&picked.id, &picked.model, picked.generation, now);
    }

    /// Records one attempt's result: first its cooldown, with the candidate's cooling switch
    /// and the request's cooling rules, then the bindings, in one `Selector` lock. A result
    /// for a credential edited or re-created since the pick is ignored.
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

    /// The binding half of [`Self::record`] alone, for a result that must not change
    /// availability, and for replaying Go's selector goldens.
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

    /// Inspection for tests, which assert on the matcher and binding cache directly.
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

    /// Keeps the bindings and quota state of `ids` alone.
    pub fn reconcile(&self, ids: &[&str]) {
        let kept: HashSet<_> = ids.iter().copied().collect();
        let mut inner = self.lock();
        inner.affinity.retain(|id| kept.contains(id));
        inner.lcp.retain(|id| kept.contains(id));
        self.upstream.reconcile(ids);
    }
}

/// Success refreshes the session's bindings to this credential, a
/// failure that cools releases them; request-scoped and transport failures leave them.
/// It reads only `Failure.action.cooldown`, not the cooling switch.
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

/// The in-tier strategy a route uses. A `load-balancers`
/// route is always random; any other route maps the configured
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

    #[test]
    fn reconcile_keeps_only_current_accounts_in_both_affinity_tables() {
        let selector = Selector::new(
            Routing::default(),
            Arc::new(Upstream::new(Default::default(), fastrand::Rng::with_seed(0))),
        );
        let ids: Vec<_> = (0..1000).map(|id| format!("account-{id}")).collect();
        let keep: Vec<_> = ids.iter().map(String::as_str).collect();
        let now = Instant::now();
        let ttl = Duration::from_secs(3600);
        let bindings = (0..4000u32).map(|i| {
            let mut fingerprint = [0; 32];
            fingerprint[..4].copy_from_slice(&i.to_le_bytes());
            let prepared = lcp::Prepared {
                fingerprints: vec![fingerprint],
                min_prefix: 1,
                ..Default::default()
            };
            let key = ("provider".into(), "model".into(), i.to_string(), "caller".into());
            let auth = keep.get(i as usize % 1001).copied();
            (key, prepared, auth)
        });
        {
            let mut inner = selector.lock();
            for (key, prepared, auth) in bindings.clone() {
                let auth = auth.unwrap_or("removed");
                inner.affinity.bind(auth, &[key], now, ttl);
                inner.lcp.bind("scope", &prepared, auth, now).unwrap();
            }
            let lookups = std::cell::Cell::new(0);
            let accounts: HashSet<_> = keep.iter().copied().chain(["removed"]).collect();
            inner.lcp.retain(|auth| {
                lookups.set(lookups.get() + 1);
                accounts.contains(auth)
            });
            assert_eq!(lookups.get(), bindings.len());
        }
        selector.reconcile(&keep);
        for (key, prepared, auth) in bindings {
            assert_eq!(selector.affinity_get(&key, now).as_deref(), auth);
            assert_eq!(
                selector.lcp_find("scope", &prepared, now).map(|m| m.auth).as_deref(),
                auth
            );
        }
    }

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
