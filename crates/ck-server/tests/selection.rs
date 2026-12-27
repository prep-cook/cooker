//! Cross-crate selection tests: the real
//! ck-config routing view, ck-provider credentials, registry and `ProviderCandidate`,
//! ck-data-control's `Selector` and ck-quota's `Upstream`, assembled as the server will.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ck_config::routing::{LoadBalancer, Routing, Strategy as Configured};
use ck_data_control::select::{AcquireError, Outcome, Pick, Picked, RouteMatch, Selection, Selector, SessionKeys};
use ck_provider::candidate::{ProviderCandidate, Rules, candidates, classify, route_match};
use ck_provider::credential::Credential;
use ck_provider::exec::{ExecError, FailureScope};
use ck_provider::registry::dynamic::{OAuthAlias, Registry, global_aliases};
use ck_quota::upstream::{CoolingRules, Upstream, Windows};

struct World {
    creds: Vec<Arc<Credential>>,
    registry: Registry,
    aliases: Arc<HashMap<String, Vec<OAuthAlias>>>,
    rules: Rules,
    lbs: Vec<LoadBalancer>,
    /// The routing every selection here is made under (one configuration version).
    routing: Routing,
    selector: Selector,
}

impl World {
    fn new(text: &str) -> Self {
        let cfg = ck_config::Config::parse(text).unwrap();
        let (routing, lbs) = ck_config::routing(text).unwrap();
        Self::with(routing, lbs, &cfg)
    }

    fn with(routing: Routing, lbs: Vec<LoadBalancer>, cfg: &ck_config::Config) -> Self {
        let creds: Vec<Arc<Credential>> = ck_provider::credentials::from_config(cfg)
            .into_iter()
            .map(Arc::new)
            .collect();
        let registry = Registry::build(cfg, &creds);
        let aliases = global_aliases(cfg);
        let rules = Rules::new(&routing, cfg);
        let cooling = CoolingRules {
            transient_error_cooldown_seconds: routing.transient_error_cooldown_seconds,
            max_trusted_cooldown: routing.max_trusted_cooldown,
        };
        let upstream = Arc::new(Upstream::new(cooling, fastrand::Rng::with_seed(7)));
        Self {
            creds,
            registry,
            aliases,
            rules,
            lbs,
            selector: Selector::new(routing.clone(), upstream),
            routing,
        }
    }

    fn route(&self, model: &str) -> (RouteMatch, Vec<ProviderCandidate>) {
        let (route, targets) = route_match(&self.registry, &self.creds, model, &self.lbs);
        let cands = candidates(
            &self.registry,
            &self.aliases,
            &self.creds,
            &route,
            targets.as_deref(),
            &self.rules,
            &|_| Windows::default(),
        );
        (route, cands)
    }

    /// The api key of a candidate, which names it in these configs.
    fn key(c: &ProviderCandidate) -> &str {
        c.credential
            .attributes
            .get("api_key")
            .map(String::as_str)
            .unwrap_or_default()
    }

    /// The candidates' keys in credential-id order: the order fill-first and round-robin
    /// walk a tier in.
    fn by_id(&self, model: &str) -> Vec<String> {
        let (_, mut cands) = self.route(model);
        cands.sort_by(|a, b| a.credential.id.cmp(&b.credential.id));
        cands.iter().map(|c| Self::key(c).to_owned()).collect()
    }

    fn pick(
        &self,
        model: &str,
        session: Option<&str>,
        now: Instant,
    ) -> Result<(Picked, ProviderCandidate), AcquireError> {
        let (route, cands) = self.route(model);
        let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
        let keys = sess(session);
        let picked = self
            .selector
            .pick(selection(&self.routing, &route, &keys), &refs, now)?;
        let c = cands[picked.index].clone();
        Ok((picked, c))
    }

    fn record(
        &self,
        model: &str,
        session: Option<&str>,
        picked: &Picked,
        c: &ProviderCandidate,
        outcome: &Outcome,
        now: Instant,
    ) {
        let (route, _) = self.route(model);
        let keys = sess(session);
        self.selector
            .record(selection(&self.routing, &route, &keys), picked, c, outcome, now);
    }

    fn fail(&self, c: &ProviderCandidate, error: ExecError) -> Outcome {
        Outcome::Failure(classify(&error, &c.credential, &self.rules))
    }

    fn wait(&self, c: &ProviderCandidate, now: Instant) -> Option<Duration> {
        self.selector.upstream().wait(&c.credential.id, &c.model, now)
    }
}

fn sess(session: Option<&str>) -> SessionKeys {
    SessionKeys {
        session: session.map(str::to_owned),
        ..SessionKeys::default()
    }
}

fn selection<'a>(routing: &'a Routing, route: &'a RouteMatch, keys: &'a SessionKeys) -> Selection<'a> {
    Selection {
        routing,
        route,
        session: keys,
        lcp: None,
        exclude: &[],
    }
}

fn status(code: u16, text: &str) -> ExecError {
    let mut e = ExecError::local(code, FailureScope::Model, text);
    e.headers.insert("content-type", "text/plain".parse().unwrap());
    e
}

const TWO_KEYS: &str = "api-keys:\n  openai-compatibility:\n    - name: up\n      base-url: http://up/v1\n      keys: [{api-key: a}, {api-key: b}]\n      models: [{name: m-up, alias: fast}]\n";

fn with_routing(routing: &str, entries: &str) -> String {
    format!("{routing}{entries}")
}

/// The cooldown transition runs, then the binding is released.
#[test]
fn record_applies_cooldown_before_releasing_binding() {
    let w = World::new(&with_routing("routing:\n  strategy: fill-first\n", TWO_KEYS));
    let now = Instant::now();
    let order = w.by_id("fast");
    let (p, c) = w.pick("fast", Some("s1"), now).unwrap();
    assert_eq!((World::key(&c), p.pick), (order[0].as_str(), Pick::Fresh));
    let (p2, c2) = w.pick("fast", Some("s1"), now).unwrap();
    assert_eq!((World::key(&c2), p2.pick), (order[0].as_str(), Pick::Sticky));
    w.record(
        "fast",
        Some("s1"),
        &p2,
        &c2,
        &w.fail(&c2, status(503, "unavailable")),
        now,
    );
    assert!(w.wait(&c, now).is_some(), "the failure cooled a");
    let (p3, c3) = w.pick("fast", Some("s1"), now).unwrap();
    assert_eq!(
        (World::key(&c3), p3.pick),
        (order[1].as_str(), Pick::Fresh),
        "the binding was released"
    );
}

#[test]
fn stale_revision_result_is_ignored() {
    let w = World::new(TWO_KEYS);
    let now = Instant::now();
    let (p, c) = w.pick("fast", None, now).unwrap();
    let mut edited = (*c.credential).clone();
    edited.revision += 1;
    let newer = ProviderCandidate {
        credential: Arc::new(edited),
        ..c.clone()
    };
    w.record("fast", None, &p, &newer, &w.fail(&c, status(503, "unavailable")), now);
    assert_eq!(w.wait(&c, now), None, "a result for an older revision is dropped");
    w.record("fast", None, &p, &c, &w.fail(&c, status(503, "unavailable")), now);
    assert!(w.wait(&c, now).is_some());
}

/// The account's resolved cooling switch reaches ck-quota; a forced
/// cooldown overrides it; the global setting is only the last fallback.
#[test]
fn per_account_cooling_override_reaches_the_quota_transition() {
    let entries = "api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://a/v1\n      disable-cooling: true\n      keys: [{api-key: a}]\n      models: [{name: m, alias: fast}]\n    - name: up-b\n      base-url: http://b/v1\n      keys: [{api-key: b}]\n      models: [{name: m, alias: fast}]\n    - name: up-c\n      base-url: http://c/v1\n      disable-cooling: false\n      request-scoped-errors: [{status: 503, match: [forced], action: continue-and-cooldown}]\n      keys: [{api-key: c}]\n      models: [{name: m, alias: fast}]\n";
    let now = Instant::now();
    let by_key = |w: &World, key: &str| {
        let (_, cands) = w.route("fast");
        cands.into_iter().find(|c| World::key(c) == key).unwrap()
    };
    let cool = |w: &World, key: &str, text: &str| {
        let c = by_key(w, key);
        let picked = Picked {
            index: 0,
            pick: Pick::Fresh,
            id: c.credential.id.clone(),
            model: c.model.clone(),
            revision: c.credential.revision,
            generation: w.selector.upstream().generation(),
            seq: 0,
            lcp: None,
        };
        w.record("fast", None, &picked, &c, &w.fail(&c, status(503, text)), now);
        w.wait(&c, now).is_some()
    };
    let w = World::new(entries);
    assert!(!cool(&w, "a", "unavailable"), "a: the entry disables cooling");
    assert!(cool(&w, "b", "unavailable"), "b: cooling is on");
    assert!(cool(&w, "c", "forced"), "c: a forced cooldown");
    let w = World::new(&with_routing(
        "routing:\n  cooldown:\n    disable-cooling: true\n",
        entries,
    ));
    assert!(!cool(&w, "b", "unavailable"), "b: the global switch is its fallback");
    assert!(
        cool(&w, "c", "unavailable"),
        "c: the entry's false beats the global true"
    );
}

#[test]
fn a_reset_clears_cooldowns_and_keeps_bindings() {
    let w = World::new(&with_routing("routing:\n  strategy: fill-first\n", TWO_KEYS));
    let now = Instant::now();
    let (p, c) = w.pick("fast", Some("s1"), now).unwrap();
    w.record("fast", Some("s1"), &p, &c, &Outcome::Success, now);
    let (_, b) = {
        let (_, cands) = w.route("fast");
        (
            0,
            cands.into_iter().find(|x| x.credential.id != c.credential.id).unwrap(),
        )
    };
    let picked_b = Picked {
        id: b.credential.id.clone(),
        model: b.model.clone(),
        revision: b.credential.revision,
        ..p.clone()
    };
    w.record(
        "fast",
        None,
        &picked_b,
        &b,
        &w.fail(&b, status(503, "unavailable")),
        now,
    );
    assert!(w.wait(&b, now).is_some());
    let upstream = w.selector.upstream();
    assert_eq!(upstream.reset_cooldowns(&c.credential.id), Vec::<String>::new());
    assert_eq!(upstream.reset_cooldowns(&b.credential.id), ["fast".to_owned()]);
    assert_eq!(w.wait(&b, now), None, "cooldowns cleared");
    let (p2, c2) = w.pick("fast", Some("s1"), now).unwrap();
    assert_eq!(
        (c2.credential.id.as_str(), p2.pick),
        (c.credential.id.as_str(), Pick::Sticky),
        "the binding stays"
    );
}

/// The first deliverable response frees a reserved probe.
#[test]
fn first_response_frees_the_probe() {
    let w = World::new(TWO_KEYS);
    let start = Instant::now();
    let (p, c) = w.pick("fast", None, start).unwrap();
    let mut e = status(429, "usage_limit_reached");
    e.retry_after = Some(Duration::from_secs(6 * 24 * 3600));
    w.record("fast", None, &p, &c, &w.fail(&c, e), start);
    let end = start + Duration::from_secs(3600);
    // Pin to the cooled account: the other is excluded.
    let (route, cands) = w.route("fast");
    let other = cands.iter().find(|x| x.credential.id != c.credential.id).unwrap();
    let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
    let keys = sess(None);
    let exclude = [other.credential.id.clone()];
    let sel = Selection {
        exclude: &exclude,
        ..selection(&w.routing, &route, &keys)
    };
    let probe = w.selector.pick(sel, &refs, end).unwrap();
    assert_eq!(probe.id, c.credential.id);
    assert!(w.wait(&c, end).is_some(), "the probe holds the window");
    w.selector.accepted(&probe, &c, end);
    assert_eq!(w.wait(&c, end), None, "accepted: the account is free");
}

/// The dispatch stamp is taken at the pick, so a success dispatched before a
/// newer failure leaves that failure's cooldown.
#[test]
fn failure_between_pick_and_send_keeps_the_newer_cooldown() {
    let w = World::new(&with_routing("routing:\n  strategy: fill-first\n", TWO_KEYS));
    let now = Instant::now();
    let (first, c) = w.pick("fast", None, now).unwrap();
    let (second, c2) = w.pick("fast", None, now).unwrap();
    assert_eq!(c.credential.id, c2.credential.id);
    assert!(first.seq < second.seq);
    w.record(
        "fast",
        None,
        &second,
        &c2,
        &w.fail(&c2, status(503, "unavailable")),
        now,
    );
    w.record("fast", None, &first, &c, &Outcome::Success, now);
    assert!(w.wait(&c, now).is_some(), "the older success leaves the newer cooldown");
}

/// Rotation follows the public route (prefix included), cooldowns the
/// account's own model.
#[test]
fn bare_and_prefixed_routes_keep_separate_rotation_cursors() {
    let entries = "api-keys:\n  openai-compatibility:\n    - name: up\n      prefix: team\n      base-url: http://up/v1\n      keys: [{api-key: a}, {api-key: b}]\n      models: [{name: m-up, alias: fast}]\n";
    let w = World::new(&with_routing(
        "routing:\n  strategy: round-robin\n  session-affinity: false\n",
        entries,
    ));
    let now = Instant::now();
    let key = |m: &str| World::key(&w.pick(m, None, now).unwrap().1).to_owned();
    let order = w.by_id("fast");
    let (first, second) = (order[0].as_str(), order[1].as_str());
    assert_eq!(key("fast"), first);
    assert_eq!(key("team/fast"), first, "its own cursor");
    assert_eq!(key("team/fast"), second);
    // Cool `first` under its model: both routes skip it.
    let (p, c) = w.pick("fast", None, now).unwrap();
    assert_eq!(World::key(&c), second);
    let (_, cands) = w.route("fast");
    let a = cands.iter().find(|x| World::key(x) == first).unwrap();
    let picked_a = Picked {
        id: a.credential.id.clone(),
        model: a.model.clone(),
        revision: a.credential.revision,
        ..p
    };
    w.record("fast", None, &picked_a, a, &w.fail(a, status(503, "unavailable")), now);
    assert_eq!(key("fast"), second);
    assert_eq!(key("team/fast"), second);
}

// ---- Scheduler tests over the real selector ----
//
// `old` rebuilds `Scheduler`, `Policy` and `Selection` over the real `Selector`, `Upstream` and
// `ProviderCandidate`.
#[path = "selection/old.rs"]
mod old;

#[path = "selection/load_balancers.rs"]
mod load_balancers;
#[path = "selection/retry_windows.rs"]
mod retry_windows;
