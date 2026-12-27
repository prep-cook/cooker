use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ck_config::routing::{Providers, Routing, Strategy};
use ck_data_control::lcp;
use ck_data_control::select::{Candidate, Selector, SessionKeys};
use ck_provider::candidate::{ProviderCandidate, Rules, classify};
use ck_provider::credential::Credential;
use ck_provider::exec::{ExecError, FailureScope};
use ck_quota::upstream::{CoolingRules, Upstream, Windows};
use serde_json::Value;

#[derive(Clone)]
struct Policy {
    strategy: Strategy,
    session_affinity: bool,
    session_affinity_ttl: Duration,
    session_affinity_subagents: bool,
    request_retry: usize,
    providers: Providers,
}

/// The old `Policy::default()` (round-robin, affinity off).
impl Default for Policy {
    fn default() -> Self {
        Self {
            strategy: Strategy::RoundRobin,
            session_affinity: false,
            session_affinity_ttl: Duration::from_secs(3600),
            session_affinity_subagents: true,
            request_retry: 0,
            providers: Providers::default(),
        }
    }
}

impl Policy {
    fn routing(&self) -> Routing {
        let mut r = Routing::default();
        r.strategy = self.strategy;
        r.session_affinity = self.session_affinity;
        r.session_affinity_ttl = self.session_affinity_ttl;
        r.session_affinity_subagents = self.session_affinity_subagents;
        r.request_retry = self.request_retry;
        r.providers = self.providers.clone();
        r
    }
}

#[derive(Clone, Default)]
struct Selection {
    providers: Vec<String>,
    provider: String,
    model: String,
    session: Option<String>,
    session_parent: Option<String>,
    session_fork: bool,
    lcp: Option<Arc<lcp::Request>>,
}

fn selection(model: &str) -> Selection {
    Selection {
        provider: "claude".into(),
        model: model.into(),
        ..Default::default()
    }
}

enum Outcome {
    Success,
    Failure(ExecError),
}

impl Outcome {
    fn classified(&self, c: &Credential) -> ck_data_control::select::Outcome {
        match self {
            Outcome::Success => ck_data_control::select::Outcome::Success,
            Outcome::Failure(e) => ck_data_control::select::Outcome::Failure(classify(e, c, &Rules::default())),
        }
    }
}

fn cred(id: &str, extra: Value) -> Credential {
    let mut metadata = extra.as_object().unwrap().clone();
    metadata.insert("type".into(), "claude".into());
    ck_provider::credentials::from_document(
        std::path::Path::new("/mock"),
        &std::path::Path::new("/mock").join(id),
        metadata,
    )
    .unwrap()
    .unwrap()
}

fn tag<'a>(creds: &[&'a Credential]) -> Vec<(&'a Credential, &'static str)> {
    creds.iter().map(|c| (*c, "claude")).collect()
}

#[derive(Default)]
struct Scheduler(Option<Selector>);

impl Scheduler {
    /// The selector, built under `p` on first use. Later calls keep the configured
    /// routing, as the old live policy (`affinity_off`) overrode a lease's policy;
    /// only [`Self::configure`] changes it.
    fn selector(&mut self, p: &Policy) -> &Selector {
        if self.0.is_none() {
            let up = Arc::new(Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0)));
            self.0 = Some(Selector::new(p.routing(), up));
        }
        self.0.as_ref().unwrap()
    }

    fn sel(&self) -> &Selector {
        self.0.as_ref().unwrap()
    }

    /// Old `configure(previous, next)`.
    fn configure(&mut self, previous: &Policy, next: &Policy) {
        self.selector(previous).configure(next.routing());
    }

    fn route(sel: &Selection) -> ck_data_control::select::RouteMatch {
        ck_data_control::select::RouteMatch {
            model: sel.model.clone(),
            providers: if sel.providers.is_empty() {
                vec![sel.provider.clone()]
            } else {
                sel.providers.clone()
            },
            load_balancer: None,
            retry_round: 0,
        }
    }

    fn keys(sel: &Selection) -> SessionKeys {
        let (s, p) = (
            sel.session.clone().unwrap_or_default(),
            sel.session_parent.clone().unwrap_or_default(),
        );
        SessionKeys {
            caller: String::new(),
            session: sel.session.clone(),
            parent: sel.session_parent.clone(),
            fork: sel.session_fork,
            subagent: ck_provider::session::is_subagent_session(&s, &p),
        }
    }

    fn pick_session<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        sel: &Selection,
        p: &Policy,
        ranks: &dyn Fn(&Credential) -> Windows,
        now: Instant,
    ) -> Option<(&'a Credential, Option<lcp::Match>)> {
        let cands: Vec<ProviderCandidate> = candidates
            .iter()
            .map(|(c, provider)| {
                let model =
                    ck_provider::registry::dynamic::selection_model(&std::collections::HashMap::new(), c, &sel.model);
                let mut pc =
                    ProviderCandidate::new(Arc::new((*c).clone()), &Rules::default(), &sel.model, model, ranks(c));
                pc.provider = (*provider).to_owned();
                pc
            })
            .collect();
        let refs: Vec<&dyn Candidate> = cands.iter().map(|c| c as _).collect();
        let (route, keys) = (Self::route(sel), Self::keys(sel));
        let routing = p.routing();
        let selection = ck_data_control::select::Selection {
            routing: &routing,
            route: &route,
            session: &keys,
            lcp: sel.lcp.as_deref(),
            exclude: &[],
        };
        let picked = self.selector(p).pick(selection, &refs, now).ok()?;
        Some((candidates[picked.index].0, picked.lcp))
    }

    fn pick_ranked<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        sel: &Selection,
        p: &Policy,
        ranks: &dyn Fn(&Credential) -> Windows,
        now: Instant,
    ) -> Option<&'a Credential> {
        self.pick_session(candidates, sel, p, ranks, now).map(|(c, _)| c)
    }

    fn pick<'a>(
        &mut self,
        candidates: &[(&'a Credential, &str)],
        sel: &Selection,
        p: &Policy,
        now: Instant,
    ) -> Option<&'a Credential> {
        self.pick_ranked(candidates, sel, p, &|_| Windows::default(), now)
    }

    fn session_result(
        &mut self,
        c: &Credential,
        sel: &Selection,
        outcome: &Outcome,
        p: &Policy,
        lcp: Option<&lcp::Match>,
        now: Instant,
    ) {
        let (route, keys) = (Self::route(sel), Self::keys(sel));
        let routing = p.routing();
        let selection = ck_data_control::select::Selection {
            routing: &routing,
            route: &route,
            session: &keys,
            lcp: sel.lcp.as_deref(),
            exclude: &[],
        };
        self.selector(p)
            .session_result(selection, &c.id, &outcome.classified(c), lcp, now);
    }

    fn record(&mut self, c: &Credential, model: &str, outcome: &Outcome, p: &Policy, now: Instant) {
        let up = Arc::clone(self.selector(p).upstream());
        let observed = ck_data_control::select::observed(&outcome.classified(c), false);
        up.apply(
            &c.id,
            model,
            &observed,
            &CoolingRules::default(),
            up.generation(),
            0,
            now,
        );
    }

    fn wait(&mut self, c: &Credential, model: &str, now: Instant) -> Option<Duration> {
        self.0.as_ref().and_then(|s| s.upstream().wait(&c.id, model, now))
    }

    fn reset_cooldowns(&mut self, id: &str) -> Vec<String> {
        self.0
            .as_ref()
            .map(|s| s.upstream().reset_cooldowns(id))
            .unwrap_or_default()
    }
}

type Ranks<'a> = dyn Fn(&Credential) -> Windows + 'a;

/// Old `session_keys` for the probes: the primary affinity key.
struct Keys {
    primary: ck_data_control::select::affinity::Key,
}

fn session_keys(sel: &Selection) -> Option<Keys> {
    let primary = sel.session.clone().filter(|s| !s.is_empty())?;
    let scope = Scheduler::route(sel).providers.join(",");
    Some(Keys {
        primary: (
            scope,
            ck_quota::upstream::canonical_model(&sel.model).to_owned(),
            primary,
            String::new(),
        ),
    })
}

const DAY: u64 = 24 * 3600;

fn epoch(t: SystemTime) -> String {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().to_string()
}

/// Claude's measured headers observed at `now`: the 7-day reset `weekly` seconds
/// later and the 5-hour window's status and reset.
fn claude(now: SystemTime, weekly: u64, five_hour: &str, five_hour_reset: SystemTime) -> Windows {
    claude_at(now, now, weekly, five_hour, five_hour_reset)
}

/// [`claude`] observed at `observed` and read at `now`.
fn claude_at(
    observed: SystemTime,
    now: SystemTime,
    weekly: u64,
    five_hour: &str,
    five_hour_reset: SystemTime,
) -> Windows {
    let signals: std::collections::BTreeMap<String, String> = [
        ("Anthropic-Ratelimit-Unified-7d-Status", "allowed".to_owned()),
        ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.40".to_owned()),
        (
            "Anthropic-Ratelimit-Unified-7d-Reset",
            epoch(observed + Duration::from_secs(weekly)),
        ),
        ("Anthropic-Ratelimit-Unified-5h-Status", five_hour.to_owned()),
        ("Anthropic-Ratelimit-Unified-5h-Reset", epoch(five_hour_reset)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    ck_provider::quota_signals::observed("claude", &signals, observed, now)
}

fn soonest() -> Policy {
    Policy {
        strategy: Strategy::SoonestReset,
        ..Default::default()
    }
}

#[path = "old/affinity.rs"]
mod affinity;
#[path = "old/soonest_reset.rs"]
mod soonest_reset;
