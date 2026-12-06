//! Cross-crate selection tests (slice-2-plan §2.1 cross-crate group, §6.3): the real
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
    aliases: HashMap<String, Vec<OAuthAlias>>,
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

/// §6.4 item 37: the cooldown transition runs, then the binding is released.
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

/// §6.4 item 40.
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

/// §6.4 items 61–63: the account's resolved cooling switch reaches ck-quota; a forced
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

/// §6.4 item 60.
#[test]
fn reset_invalidates_bindings_and_clears_cooldowns() {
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
    assert_eq!(w.selector.reset(&c.credential.id), Vec::<String>::new());
    assert_eq!(w.selector.reset(&b.credential.id), ["fast".to_owned()]);
    assert_eq!(w.wait(&b, now), None, "cooldowns cleared");
    let (p2, c2) = w.pick("fast", Some("s1"), now).unwrap();
    assert_eq!(
        (c2.credential.id.as_str(), p2.pick),
        (c.credential.id.as_str(), Pick::Fresh),
        "the binding is gone"
    );
}

/// §6.4 item 58: the first deliverable response frees a reserved probe.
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

/// §6.4 item 57: the dispatch stamp is taken at the pick, so a success dispatched before a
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

/// §6.4 items 67 and 68: rotation follows the public route (prefix included), cooldowns the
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

const LB: &str = "api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://a/v1\n      keys: [{api-key: a1}, {api-key: a2}]\n      models: [{name: model-a, alias: fast}]\n    - name: up-b\n      base-url: http://b/v1\n      keys: [{api-key: b1}]\n      models: [{name: model-b, alias: fast}]\n    - name: up-c\n      base-url: http://c/v1\n      keys: [{api-key: c1}]\n      models: [{name: fast}]\nload-balancers:\n  - name: fast\n    targets: [up-b/fast, up-a/*]\n";

/// §6.4 items 47, 54, 55: a `load-balancers` route owns its bare name, tiers left to right,
/// random within a tier and sticky even with `session-affinity: false`.
#[test]
fn load_balancer_tier_ignores_global_strategy_and_stays_sticky() {
    let w = World::new(&with_routing(
        "routing:\n  strategy: fill-first\n  session-affinity: false\n",
        LB,
    ));
    let now = Instant::now();
    let (route, cands) = w.route("fast");
    assert!(route.load_balancer.is_some());
    let keys: Vec<&str> = cands.iter().map(World::key).collect();
    assert_eq!(keys, ["a1", "a2", "b1"], "up-c is not a target (D8)");
    let (p, b) = w.pick("fast", Some("s"), now).unwrap();
    assert_eq!(World::key(&b), "b1", "the first tier");
    w.record("fast", Some("s"), &p, &b, &w.fail(&b, status(503, "unavailable")), now);
    // Tier two is random, not fill-first: over many sessions both accounts serve.
    let mut seen = std::collections::BTreeSet::new();
    for i in 0..40 {
        let s = format!("s{i}");
        let (p, c) = w.pick("fast", Some(&s), now).unwrap();
        seen.insert(World::key(&c).to_owned());
        // Sticky despite `session-affinity: false`.
        let (p2, c2) = w.pick("fast", Some(&s), now).unwrap();
        assert_eq!(
            (c2.credential.id.as_str(), p2.pick),
            (c.credential.id.as_str(), Pick::Sticky),
            "{s}"
        );
        let _ = p;
    }
    assert_eq!(seen.into_iter().collect::<Vec<_>>(), ["a1", "a2"]);
}

/// §6.4 item 48 (D9): the global exclude empties that target's tier.
#[test]
fn excluded_provider_tier_is_empty() {
    let w = World::new(&with_routing("routing:\n  providers:\n    exclude: [UP-B]\n", LB));
    let now = Instant::now();
    for _ in 0..5 {
        let (_, c) = w.pick("fast", None, now).unwrap();
        assert_ne!(World::key(&c), "b1");
    }
}

/// Configured strategies outside `load-balancers` keep their old behaviour (§6.4 item 49).
#[test]
fn explicit_round_robin_rotates_and_unset_is_random() {
    let w = World::new(&with_routing(
        "routing:\n  strategy: round-robin\n  session-affinity: false\n",
        TWO_KEYS,
    ));
    let now = Instant::now();
    let picks: Vec<String> = (0..4)
        .map(|_| World::key(&w.pick("fast", None, now).unwrap().1).to_owned())
        .collect();
    let order = w.by_id("fast");
    assert_eq!(
        picks,
        [order[0].clone(), order[1].clone(), order[0].clone(), order[1].clone()]
    );
    let (routing, _) = ck_config::routing(TWO_KEYS).unwrap();
    assert_eq!(routing.strategy, Configured::Random);
}

/// Old `ready`'s failure shape: every account quota-cooling answers like a cooldown.
#[test]
fn exhausted_candidates_answer_with_the_cooldown_shape() {
    let w = World::new(TWO_KEYS);
    let now = Instant::now();
    for _ in 0..2 {
        let (p, c) = w.pick("fast", None, now).unwrap();
        w.record("fast", None, &p, &c, &w.fail(&c, status(429, "quota")), now);
    }
    match w.pick("fast", None, now) {
        Err(AcquireError::Cooldown { wait, cause }) => {
            assert!(wait > Duration::ZERO);
            assert_eq!(cause.as_deref(), Some("quota"));
        }
        other => panic!("{other:?}"),
    }
    match w.pick("unknown", None, now) {
        Err(AcquireError::Unavailable { retry_after: None, .. }) => {}
        other => panic!("{other:?}"),
    }
}

/// Review fix (2026-11-19, item 3): `session-affinity-subagents: false` holds on a sticky
/// `load-balancers` route even when ordinary affinity is off (plan §4.2): a subagent does not
/// inherit its parent's account. (Reviewer's `review_lb_respects_explicit_subagent_opt_out`.)
#[test]
fn load_balancer_subagent_opt_out_holds_with_affinity_off() {
    let w = World::new(&with_routing(
        "routing:\n  session-affinity: false\n  session-affinity-subagents: false\nload-balancers:\n  - name: fast\n    targets: [up/fast]\n",
        TWO_KEYS,
    ));
    let now = Instant::now();
    let (parent, _) = w.pick("fast", Some("parent"), now).unwrap();
    assert_eq!(parent.pick, Pick::Fresh);
    let (route, cands) = w.route("fast");
    let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
    let keys = SessionKeys {
        session: Some("child".into()),
        parent: Some("parent".into()),
        subagent: true,
        ..SessionKeys::default()
    };
    let child = w
        .selector
        .pick(selection(&w.routing, &route, &keys), &refs, now)
        .unwrap();
    assert_eq!(
        child.pick,
        Pick::Fresh,
        "the subagent does not inherit the parent's binding"
    );
    // With subagent affinity on (the default), the same child keeps the parent's account.
    let w = World::new(&with_routing(
        "routing:\n  session-affinity: false\nload-balancers:\n  - name: fast\n    targets: [up/fast]\n",
        TWO_KEYS,
    ));
    let (parent, _) = w.pick("fast", Some("parent"), now).unwrap();
    let (route, cands) = w.route("fast");
    let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
    let child = w
        .selector
        .pick(selection(&w.routing, &route, &keys), &refs, now)
        .unwrap();
    assert_eq!((child.pick, child.id.as_str()), (Pick::Sticky, parent.id.as_str()));
}

/// §6.4 item 39 (reviewer's `review_pick_and_record_are_serialised_between_ready_and_distribution`):
/// a record cannot run between `pick`'s availability check and its distribution. A candidate
/// pauses inside tier matching (after `Upstream::ready` released the upstream lock, while the
/// `Selector` lock is held); a concurrent `record` must wait until the pick finishes.
#[test]
fn pick_and_record_are_serialised_between_ready_and_distribution() {
    use ck_data_control::select::Candidate;
    use ck_quota::upstream::Member;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex, mpsc};

    struct Paused {
        c: ProviderCandidate,
        once: AtomicBool,
        entered: mpsc::SyncSender<()>,
        released: Arc<(Mutex<bool>, Condvar)>,
    }
    impl Member for Paused {
        fn id(&self) -> &str {
            self.c.id()
        }
        fn provider(&self) -> &str {
            self.c.provider()
        }
        fn weight(&self) -> i64 {
            self.c.weight()
        }
        fn model(&self) -> &str {
            self.c.model()
        }
        fn windows(&self) -> &Windows {
            self.c.windows()
        }
        fn tokens(&self) -> &str {
            self.c.tokens()
        }
    }
    impl Candidate for Paused {
        fn selector_names(&self) -> &[String] {
            if !self.once.swap(true, Ordering::SeqCst) {
                self.entered.send(()).unwrap();
                let (lock, cv) = &*self.released;
                let mut released = lock.lock().unwrap();
                while !*released {
                    released = cv.wait(released).unwrap();
                }
            }
            self.c.selector_names()
        }
        fn prefix(&self) -> &str {
            self.c.prefix()
        }
        fn priority(&self) -> i64 {
            self.c.priority()
        }
        fn disabled(&self) -> bool {
            self.c.disabled()
        }
        fn retry_limit(&self) -> Option<usize> {
            self.c.retry_limit()
        }
        fn cooling_disabled(&self) -> bool {
            self.c.cooling_disabled()
        }
        fn revision(&self) -> u64 {
            self.c.revision()
        }
    }

    let w = Arc::new(World::new(&with_routing(
        "routing:\n  strategy: fill-first\n  providers:\n    order: [up]\n",
        TWO_KEYS,
    )));
    let now = Instant::now();
    let (prior, c) = w.pick("fast", None, now).unwrap();
    let (route, mut cands) = w.route("fast");
    cands.retain(|x| x.id() == c.id());
    let (tx, rx) = mpsc::sync_channel(1);
    let released = Arc::new((Mutex::new(false), Condvar::new()));
    let wrapped = Paused {
        c: cands.remove(0),
        once: AtomicBool::new(false),
        entered: tx,
        released: released.clone(),
    };
    let w1 = w.clone();
    let picking = std::thread::spawn(move || {
        let keys = sess(None);
        w1.selector
            .pick(selection(&w1.routing, &route, &keys), &[&wrapped], now)
    });
    rx.recv_timeout(Duration::from_secs(2))
        .expect("pick reached tier matching after ready");
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let (done_tx, done_rx) = mpsc::sync_channel(1);
    let w2 = w.clone();
    let recording = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        w2.record("fast", None, &prior, &c, &w2.fail(&c, status(503, "unavailable")), now);
        done_tx.send(()).unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        done_rx.recv_timeout(Duration::from_millis(100)).is_err(),
        "record must wait until pick finishes"
    );
    let (lock, cv) = &*released;
    *lock.lock().unwrap() = true;
    cv.notify_one();
    picking.join().unwrap().unwrap();
    done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    recording.join().unwrap();
}

// ---- The 546ca49d scheduler tests of the cross-crate group (slice-2-plan §2.1) ----
//
// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs (tests 2372,
// 2410, 3527, 4055, 4115, 4175, 4195, 4231, 4250, 4601). The bodies are the baseline's
// (4231 with changed expectations, marked); the old `Scheduler`, `Policy` and `Selection`
// are rebuilt below over the real `Selector`, `Upstream` and `ProviderCandidate`.
mod old {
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
        Credential::from_file(
            std::path::Path::new("/mock"),
            &std::path::Path::new("/mock").join(id),
            metadata,
        )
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
                    let model = ck_provider::registry::dynamic::selection_model(
                        &std::collections::HashMap::new(),
                        c,
                        &sel.model,
                    );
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
        primary: (String, String, String),
    }

    fn session_keys(sel: &Selection) -> Option<Keys> {
        let primary = sel.session.clone().filter(|s| !s.is_empty())?;
        let scope = Scheduler::route(sel).providers.join(",");
        Some(Keys {
            primary: (
                scope,
                ck_quota::upstream::canonical_model(&sel.model).to_owned(),
                primary,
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

    // Source: scheduler.rs:2372
    #[test]
    fn affinity_beats_recovered_priority_until_unusable_or_expired() {
        let low = cred("a", serde_json::json!({"priority":-1}));
        let high = cred("b", serde_json::json!({"priority":9}));
        let p = Policy {
            strategy: Strategy::FillFirst,
            session_affinity: true,
            session_affinity_ttl: Duration::from_secs(10),
            ..Default::default()
        };
        let sel = Selection {
            session: Some("session".into()),
            ..selection("m")
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        assert_eq!(s.pick(&tag(&[&low]), &sel, &p, now).unwrap().id, "a");
        assert_eq!(
            s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(5))
                .unwrap()
                .id,
            "a"
        );
        assert_eq!(
            s.pick(&tag(&[&low, &high]), &sel, &p, now + Duration::from_secs(15))
                .unwrap()
                .id,
            "b"
        );
        assert_eq!(
            s.pick(&tag(&[&low]), &sel, &p, now + Duration::from_secs(16))
                .unwrap()
                .id,
            "a"
        );
        assert_eq!(s.pick(&tag(&[&low, &high]), &selection("m"), &p, now).unwrap().id, "b");
    }

    // Source: scheduler.rs:2410
    #[test]
    fn provider_order_ranks_unbound_picks_and_never_moves_a_bound_session() {
        let (cfg, _) =
            ck_config::routing("routing:\n  providers:\n    order: [claude/a, [claude/b, claude/c]]\n").unwrap();
        // `b`'s priority does not lift it over the first tier.
        let (a, b, c) = (
            cred("a", serde_json::json!({})),
            cred("b", serde_json::json!({"priority": 9})),
            cred("c", serde_json::json!({})),
        );
        let p = Policy {
            strategy: Strategy::RoundRobin,
            session_affinity: true,
            providers: cfg.providers.clone(),
            ..Default::default()
        };
        let session = |id: &str| Selection {
            session: Some(id.into()),
            ..selection("m")
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        // Without `a`, the second tier balances new sessions.
        let one = s.pick(&tag(&[&b, &c]), &session("one"), &p, now).unwrap().id.clone();
        let two = s.pick(&tag(&[&b, &c]), &session("two"), &p, now).unwrap().id.clone();
        assert_ne!(one, two);
        // `a` recovers: bound sessions stay where they are, new ones go to `a`.
        for _ in 0..3 {
            assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("one"), &p, now).unwrap().id, one);
            assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("two"), &p, now).unwrap().id, two);
        }
        assert_eq!(s.pick(&tag(&[&a, &b, &c]), &session("three"), &p, now).unwrap().id, "a");
    }

    // Source: scheduler.rs:3527
    /// Go `SessionAffinitySelector` (`Enrich`, `Pick` with fill-first, `OnResult`):
    /// goldens from tests/reference/server/main.go.
    #[test]
    fn session_affinity_matches_go_selector() {
        let fixture: Value = serde_json::from_str(include_str!("fixtures/server_go.json")).unwrap();
        let cases = fixture["affinity"].as_array().unwrap();
        assert_eq!(cases.len(), 25);
        for case in cases {
            let name = case["name"].as_str().unwrap();
            let lcp_case = case["lcp"].as_bool().unwrap_or_default();
            let creds: Vec<Credential> = ["a", "b", "c"]
                .iter()
                .map(|id| {
                    let mut c = cred(id, serde_json::json!({}));
                    if let Some(p) = case["priorities"][*id].as_str() {
                        c.attributes.insert("priority".into(), p.into());
                    }
                    c
                })
                .collect();
            let policy = Policy {
                strategy: Strategy::FillFirst,
                session_affinity: true,
                session_affinity_subagents: case["subagent_affinity"].as_bool().unwrap(),
                ..Default::default()
            };
            let mut s = Scheduler::default();
            let now = Instant::now();
            for (i, step) in case["steps"].as_array().unwrap().iter().enumerate() {
                let mut headers = axum::http::HeaderMap::new();
                for pair in step["headers"].as_array().into_iter().flatten() {
                    headers.append(
                        axum::http::HeaderName::from_bytes(pair[0].as_str().unwrap().as_bytes()).unwrap(),
                        pair[1].as_str().unwrap().parse().unwrap(),
                    );
                }
                let payload = step["payload"].as_str().unwrap_or_default().as_bytes();
                let format = ck_provider::format::Format::parse(case["format"].as_str().unwrap_or("openai")).unwrap();
                let caller = match step["caller"].as_str() {
                    Some(c) => c,
                    None => case["caller"].as_str().unwrap_or_default(),
                };
                let caller = if lcp_case { caller } else { "" };
                let session = ck_provider::session::resolve(format, &headers, payload, None, caller);
                // dispatch::run's LCP step.
                let lcp = (lcp_case && !session.explicit)
                    .then(|| ck_provider::session::lcp::lcp_request(format.as_str(), payload, caller))
                    .flatten()
                    .map(std::sync::Arc::new);
                let sel = Selection {
                    session: session.id,
                    session_parent: session.parent,
                    session_fork: session.fork,
                    lcp,
                    ..selection("m")
                };
                let find = |id: &str| creds.iter().find(|c| c.id == id).unwrap();
                let outcome = |op: &str| {
                    if op.ends_with("ok") {
                        Outcome::Success
                    } else {
                        let status = step["status"].as_u64().unwrap() as u16;
                        let scope = if status >= 500 {
                            FailureScope::Credential
                        } else {
                            FailureScope::Request
                        };
                        let mut e = ExecError::local(status, scope, step["message"].as_str().unwrap());
                        e.headers.insert("content-type", "text/plain".parse().unwrap());
                        Outcome::Failure(e)
                    }
                };
                match step["op"].as_str().unwrap() {
                    op @ ("pick" | "pick_ok" | "pick_fail") => {
                        let available: Vec<&Credential> = step["available"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|id| find(id.as_str().unwrap()))
                            .collect();
                        let (picked, bound) = s
                            .pick_session(&tag(&available), &sel, &policy, &|_| Windows::default(), now)
                            .unwrap();
                        assert_eq!(picked.id, step["picked"].as_str().unwrap(), "{name} step {i}");
                        // The metadata Go's pickLCP wrote, as the attempt reports it.
                        let got = bound.as_ref().map(|m| {
                            let (node_kind, fork, compaction) = m.node();
                            serde_json::json!({
                                "session": m.session, "parent": m.parent, "node_kind": node_kind,
                                "fork": fork, "compaction": compaction, "generation": m.access,
                            })
                        });
                        assert_eq!(got.as_ref(), step.get("lcp"), "{name} step {i} lcp");
                        if op != "pick" {
                            let picked = picked.clone();
                            s.session_result(&picked, &sel, &outcome(op), &policy, bound.as_ref(), now);
                        }
                    }
                    op => {
                        s.session_result(
                            find(step["auth"].as_str().unwrap()),
                            &sel,
                            &outcome(op),
                            &policy,
                            None,
                            now,
                        );
                    }
                }
            }
        }
    }

    // Source: scheduler.rs:4055
    /// The asymmetric case: `a` resets in four days and `b` in one, so fill-first (id
    /// order) would take `a` and round-robin would alternate.
    #[test]
    fn soonest_reset_spends_the_earliest_weekly_window_first() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let in_an_hour = wall + Duration::from_secs(3600);
        // Both observed at `wall`, read at `now`; `b`'s 5-hour window in `b_five_hour`.
        let ranks_at = |b_five_hour: &'static str, now: SystemTime| {
            let (wa, wb) = (
                claude_at(wall, now, 4 * DAY, "allowed", in_an_hour),
                claude_at(wall, now, DAY, b_five_hour, in_an_hour),
            );
            move |cred: &Credential| if cred.id == "a" { wa } else { wb }
        };
        let policy = soonest();
        let mut s = Scheduler::default();
        let now = Instant::now();
        let ranks = ranks_at("allowed", wall);
        for _ in 0..3 {
            let picked = s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &ranks, now);
            assert_eq!(picked.unwrap().id, "b", "the sooner weekly reset is used up first");
        }
        // `b` cools on a 429: the next soonest takes over.
        s.record(
            &b,
            "m",
            &Outcome::Failure(ExecError::local(429, FailureScope::Credential, "quota")),
            &policy,
            now,
        );
        let ready: Vec<&Credential> = [&a, &b].into_iter().filter(|x| s.wait(x, "m", now).is_none()).collect();
        assert_eq!(ready.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(), ["a"]);
        assert_eq!(
            s.pick_ranked(&tag(&ready), &selection("m"), &policy, &ranks, now)
                .unwrap()
                .id,
            "a"
        );
        // Without the cooldown, `b`'s used-up 5-hour window also hands over to `a`...
        let mut s = Scheduler::default();
        let exhausted = ranks_at("rejected", wall);
        for _ in 0..2 {
            assert_eq!(
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &exhausted, now)
                    .unwrap()
                    .id,
                "a"
            );
        }
        // ...until that window resets, an hour later.
        let reset = ranks_at("rejected", in_an_hour + Duration::from_secs(1));
        assert_eq!(
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &reset, now)
                .unwrap()
                .id,
            "b"
        );
    }

    // Source: scheduler.rs:4115
    /// Accounts with no known reset get one probe request each, then rank by what they
    /// reported; one that reported nothing comes after the known resets.
    #[test]
    fn soonest_reset_probes_unknown_accounts_once_then_ranks_them() {
        let wall = SystemTime::now();
        let creds: Vec<Credential> = ["a", "b", "c", "d"]
            .iter()
            .map(|id| cred(id, serde_json::json!({})))
            .collect();
        let [a, b, c, d] = [&creds[0], &creds[1], &creds[2], &creds[3]];
        let in_an_hour = wall + Duration::from_secs(3600);
        // `d` resets in 3 days, `c` is used up, `a` and `b` were never observed.
        let known = |x: &Credential| match x.id.as_str() {
            "c" => claude(wall, DAY, "rejected", in_an_hour),
            "d" => claude(wall, 3 * DAY, "allowed", in_an_hour),
            _ => Windows::default(),
        };
        let policy = soonest();
        let mut s = Scheduler::default();
        let now = Instant::now();
        let pick = |s: &mut Scheduler, set: &[&Credential], ranks: &Ranks<'_>| {
            s.pick_ranked(&tag(set), &selection("m"), &policy, ranks, now)
                .unwrap()
                .id
                .clone()
        };
        // One probe each for the unknown accounts, then the known reset.
        let order: Vec<String> = (0..4).map(|_| pick(&mut s, &[a, b, c, d], &known)).collect();
        assert_eq!(order, ["a", "b", "d", "d"]);
        // `a`'s probe answered with a reset in 12 hours: it now ranks by it, ahead of
        // `d`; `b`'s answer reported nothing, so it stays behind the known resets.
        let learned = |x: &Credential| match x.id.as_str() {
            "a" => claude(wall + Duration::from_secs(1), 12 * 3600, "allowed", in_an_hour),
            _ => known(x),
        };
        assert_eq!(pick(&mut s, &[a, b, c, d], &learned), "a");
        assert_eq!(pick(&mut s, &[b, c, d], &learned), "d");
        assert_eq!(
            pick(&mut s, &[b, c], &learned),
            "b",
            "probed and unknown, still before used-up"
        );
        assert_eq!(
            pick(&mut s, &[c], &learned),
            "c",
            "a used-up account is the last resort"
        );
        // When `d`'s weekly reset passes, it is unknown again and gets a new probe.
        let passed = |x: &Credential| match x.id.as_str() {
            "d" => claude_at(
                wall,
                wall + Duration::from_secs(3 * DAY + 1),
                3 * DAY,
                "allowed",
                in_an_hour,
            ),
            _ => learned(x),
        };
        assert_eq!(pick(&mut s, &[a, b, d], &passed), "d");
        assert_eq!(pick(&mut s, &[a, b, d], &passed), "a");
    }

    // Source: scheduler.rs:4175
    #[test]
    fn soonest_reset_rotates_equal_ranks() {
        let wall = SystemTime::now();
        let creds: Vec<Credential> = ["a", "b"].iter().map(|id| cred(id, serde_json::json!({}))).collect();
        let in_an_hour = wall + Duration::from_secs(3600);
        // The same reset for both.
        let ranks = |_: &Credential| claude(wall, 2 * DAY, "allowed", in_an_hour);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let turns: Vec<String> = (0..4)
            .map(|_| {
                s.pick_ranked(&tag(&[&creds[0], &creds[1]]), &selection("m"), &soonest(), &ranks, now)
                    .unwrap()
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(turns, ["a", "b", "a", "b"]);
    }

    // Source: scheduler.rs:4195
    #[test]
    fn soonest_reset_never_moves_a_session_pin() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let in_an_hour = wall + Duration::from_secs(3600);
        let ranks = |x: &Credential| claude(wall, if x.id == "a" { 4 * DAY } else { DAY }, "allowed", in_an_hour);
        let policy = Policy {
            session_affinity: true,
            ..soonest()
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut pinned = selection("m");
        pinned.session = Some("claude:thread-1".into());
        // The thread starts while only `a` is available, and keeps `a` afterwards.
        assert_eq!(
            s.pick_ranked(&tag(&[&a]), &pinned, &policy, &ranks, now).unwrap().id,
            "a"
        );
        for _ in 0..2 {
            assert_eq!(
                s.pick_ranked(&tag(&[&a, &b]), &pinned, &policy, &ranks, now)
                    .unwrap()
                    .id,
                "a"
            );
        }
        // A new thread starts on the soonest reset.
        let mut other = selection("m");
        other.session = Some("claude:thread-2".into());
        assert_eq!(
            s.pick_ranked(&tag(&[&a, &b]), &other, &policy, &ranks, now).unwrap().id,
            "b"
        );
    }

    // Source: scheduler.rs:4231
    #[test]
    fn default_strategy_stays_round_robin_and_ignores_resets() {
        // Slice 2 (owner 2026-11-19, plan §4.1): the configured default is now random; an
        // explicit round-robin keeps alternating and ignores resets. Was: the old
        // `Policy::default()` (round-robin) was asserted and used below.
        assert_eq!(ck_config::routing::Routing::default().strategy, Strategy::Random);
        let round_robin = Policy {
            strategy: Strategy::RoundRobin,
            ..Default::default()
        };
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let ranks = |x: &Credential| claude(wall, if x.id == "a" { 4 * DAY } else { DAY }, "allowed", wall);
        let mut s = Scheduler::default();
        let now = Instant::now();
        let turns: Vec<String> = (0..4)
            .map(|_| {
                s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &round_robin, &ranks, now)
                    .unwrap()
                    .id
                    .clone()
            })
            .collect();
        assert_eq!(turns, ["a", "b", "a", "b"]);
    }

    // Source: scheduler.rs:4250
    #[test]
    fn soonest_reset_in_mixed_providers_stays_in_the_first_group() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let x = cred("x", serde_json::json!({}));
        let in_an_hour = wall + Duration::from_secs(3600);
        // The second provider's `x` resets soonest, but fill-first order picks the group.
        let ranks = |c: &Credential| {
            let days = match c.id.as_str() {
                "a" => 4,
                "b" => 2,
                _ => 1,
            };
            claude(wall, days * DAY, "allowed", in_an_hour)
        };
        let sel = Selection {
            providers: vec!["claude".into(), "codex".into()],
            model: "m".into(),
            ..Default::default()
        };
        let candidates = [(&a, "claude"), (&b, "claude"), (&x, "codex")];
        let mut s = Scheduler::default();
        let picked = s.pick_ranked(&candidates, &sel, &soonest(), &ranks, Instant::now());
        assert_eq!(picked.unwrap().id, "b");
    }

    // Source: scheduler.rs:4601
    /// P2: a management reset clears the probe record (the account is probed again) and
    /// leaves session affinity alone.
    #[test]
    fn soonest_reset_management_reset_re_arms_the_probe_and_keeps_affinity() {
        let wall = SystemTime::now();
        let (a, b) = (cred("a", serde_json::json!({})), cred("b", serde_json::json!({})));
        let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
        let ranks = |x: &Credential| if x.id == "a" { Windows::default() } else { b_known };
        let policy = Policy {
            session_affinity: true,
            ..soonest()
        };
        let mut s = Scheduler::default();
        let now = Instant::now();
        let mut thread = selection("m");
        thread.session = Some("claude:thread-1".into());
        let mut pick = |sel: &Selection, set: &[&Credential]| {
            s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone()
        };
        // The thread starts on `a` while it is the only account: that was `a`'s probe.
        assert_eq!(pick(&thread, &[&a]), "a");
        let fresh = selection("m");
        assert_eq!(pick(&fresh, &[&a, &b]), "b");
        s.reset_cooldowns("a");
        let mut pick = |sel: &Selection, set: &[&Credential]| {
            s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone()
        };
        assert_eq!(pick(&fresh, &[&a, &b]), "a", "probed again");
        assert_eq!(pick(&fresh, &[&a, &b]), "b");
        assert_eq!(pick(&thread, &[&a, &b]), "a", "the pin is kept");
    }

    // Source: scheduler.rs:3640
    /// The failure of a request picked before a policy change removes nothing bound
    /// after it, though the change replaced the matcher.
    #[test]
    fn delayed_failure_keeps_binding_made_after_policy_change() {
        let a = cred("a", serde_json::json!({}));
        let p = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let next = Policy {
            session_affinity_ttl: Duration::from_secs(600),
            ..p.clone()
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let request = ck_provider::session::lcp::lcp_request("openai", body, "client-key").unwrap();
        let sel = Selection {
            lcp: Some(std::sync::Arc::new(request.clone())),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let mut old = None;
        for _ in 0..5 {
            old = s.pick_session(&tag(&[&a]), &sel, &p, &ranks, now).unwrap().1;
        }
        let old = old.unwrap();
        s.configure(&p, &next);
        let fresh = s
            .pick_session(&tag(&[&a]), &sel, &next, &ranks, now)
            .unwrap()
            .1
            .unwrap();
        assert!(fresh.access > old.access, "{} after {}", fresh.access, old.access);
        let failure = Outcome::Failure(ExecError::local(500, FailureScope::Credential, "boom"));
        s.session_result(&a, &sel, &failure, &p, Some(&old), now);
        let namespace = request.namespace("m");
        let kept = s.sel().lcp_find(&namespace, request.prepared(), now);
        assert_eq!(kept.map(|m| m.auth), Some("a".to_owned()));
    }

    // Source: scheduler.rs:3681
    /// After session affinity is turned off, a request picked while it was on binds
    /// nothing: neither its result nor a retry under its policy.
    #[test]
    fn leases_from_before_disabling_affinity_bind_nothing() {
        let a = cred("a", serde_json::json!({}));
        let on = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let off = Policy::default();
        let now = Instant::now();
        let mut s = Scheduler::default();
        s.configure(&off, &on);
        let body = br#"{"messages":[{"role":"user","content":"hello"}]}"#;
        let request = ck_provider::session::lcp::lcp_request("openai", body, "client-key").unwrap();
        let namespace = request.namespace("m");
        let lcp = Selection {
            lcp: Some(std::sync::Arc::new(request.clone())),
            ..selection("m")
        };
        let explicit = Selection {
            session: Some("s1".into()),
            ..selection("m")
        };
        let ranks = |_: &Credential| Windows::default();
        let bound = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
        assert!(bound.is_some());
        s.configure(&on, &off);
        assert!(s.sel().lcp_find(&namespace, request.prepared(), now).is_none());
        s.session_result(&a, &lcp, &Outcome::Success, &on, bound.as_ref(), now);
        s.session_result(&a, &explicit, &Outcome::Success, &on, None, now);
        let retry = s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1;
        assert!(retry.is_none());
        s.pick_session(&tag(&[&a]), &explicit, &on, &ranks, now);
        assert!(s.sel().lcp_find(&namespace, request.prepared(), now).is_none());
        assert!(
            s.sel()
                .affinity_get(&session_keys(&explicit).unwrap().primary, now)
                .is_none()
        );
        // Turning it back on binds again.
        s.configure(&off, &on);
        assert!(s.pick_session(&tag(&[&a]), &lcp, &on, &ranks, now).unwrap().1.is_some());
    }

    // Source: scheduler.rs:3720
    #[test]
    fn policy_change_resets_rotation_and_affinity_but_keeps_cooldowns() {
        let a = cred("a", serde_json::json!({}));
        let b = cred("b", serde_json::json!({}));
        let p = Policy {
            session_affinity: true,
            ..Default::default()
        };
        let now = Instant::now();
        let mut s = Scheduler::default();
        let mut selection = selection("m");
        selection.session = Some("session".into());
        assert_eq!(s.pick(&tag(&[&a, &b]), &selection, &p, now).unwrap().id, "a");
        s.record(
            &a,
            "other",
            &Outcome::Failure(ExecError::local(429, FailureScope::Model, "quota")),
            &p,
            now,
        );
        let mut next = p.clone();
        next.request_retry = 2;
        s.configure(&p, &next);
        assert!(
            !s.sel().upstream().rotations_is_empty(),
            "retry-only change preserves selector state"
        );
        assert!(!s.sel().affinity_is_empty());
        next.session_affinity_ttl = Duration::from_secs(5);
        s.configure(&p, &next);
        assert!(s.sel().upstream().rotations_is_empty());
        assert!(s.sel().affinity_is_empty());
        assert_eq!(s.wait(&a, "other", now), Some(Duration::from_secs(1)));
    }
}

/// `keys` single-model keys `c0..` on one entry, with `routing` in front.
fn keyed(routing: &str, keys: usize) -> String {
    let keys: Vec<String> = (0..keys).map(|i| format!("{{api-key: c{i}}}")).collect();
    format!(
        "{routing}api-keys:\n  openai-compatibility:\n    - name: up\n      base-url: http://up/v1\n      keys: [{}]\n      models: [{{name: m-up, alias: fast}}]\n",
        keys.join(", ")
    )
}

fn retrying(cap: u64, extra: &str) -> String {
    format!("routing:\n  retry:\n    request-retry: 1\n    max-retry-interval: {cap}\n{extra}")
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `retry_wait_skips_cooldowns_beyond_the_cap_and_non_retryable_statuses` (:5250-5292).
// Changed: each credential is picked and failed through ck-data-control's `Selector` over
// the real ck-provider candidates instead of recorded into the old store's scheduler, and
// the policy comes from the routing config.
/// `TestRetryRoundAvailabilityRejectsStaleQuotaForNonRetryableStatus`: the next round
/// waits for the earliest cooldown within max-retry-interval, skipping longer ones,
/// and a credential cooling after a 402 or 404 never permits a round, whatever its
/// deadline, while one cooling after a 429 does.
#[test]
fn retry_wait_skips_cooldowns_beyond_the_cap_and_non_retryable_statuses() {
    let now = Instant::now();
    // One credential per (status, retry-after seconds), each cooling from `now`.
    let wait = |cap: u64, cooldowns: &[(u16, u64)]| {
        let w = World::new(&keyed(&retrying(cap, "  strategy: fill-first\n"), cooldowns.len()));
        for (status, seconds) in cooldowns {
            let (picked, c) = w.pick("fast", None, now).unwrap();
            let mut error = ExecError::local(*status, FailureScope::Model, "cooling");
            error.retry_after = Some(Duration::from_secs(*seconds));
            w.record("fast", None, &picked, &c, &w.fail(&c, error), now);
        }
        let (route, cands) = w.route("fast");
        let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
        w.selector.retry_wait(&w.routing, &route, &refs, 429, &[], now)
    };
    let short_and_long = wait(30, &[(429, 10), (429, 60)]);
    assert!(
        short_and_long.is_some_and(|w| !w.is_zero() && w <= Duration::from_secs(10)),
        "{short_and_long:?}"
    );
    assert_eq!(wait(30, &[(429, 60)]), None, "only a cooldown beyond the cap");
    assert!(wait(3600, &[(429, 60)]).is_some(), "rate limit");
    assert_eq!(wait(3600, &[(402, 60)]), None, "payment required");
    assert_eq!(wait(3600, &[(404, 60)]), None, "not found");
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `retry_wait_obeys_exact_cap_and_attempted_quota_floor` (:5294-5371). Changed: one service
// per policy (the old test changed the policy of one store between asks), failures recorded
// through the `Selector`, and the round taken from the route match.
#[test]
fn retry_wait_obeys_exact_cap_and_attempted_quota_floor() {
    let now = Instant::now();
    let ask = |w: &World, status: u16, tried: bool, round: usize, at: Instant| {
        let (mut route, cands) = w.route("fast");
        route.retry_round = round;
        let refs: Vec<&dyn ck_data_control::select::Candidate> = cands.iter().map(|c| c as _).collect();
        let tried: Vec<String> = if tried {
            vec![cands[0].credential.id.clone()]
        } else {
            vec![]
        };
        w.selector.retry_wait(&w.routing, &route, &refs, status, &tried, at)
    };
    let quota = || ExecError::local(429, FailureScope::Model, "quota");
    let fail = |w: &World, at: Instant| {
        let (picked, c) = w.pick("fast", None, at).unwrap();
        w.record("fast", None, &picked, &c, &w.fail(&c, quota()), at);
    };
    let w = World::new(&keyed(&retrying(0, ""), 1));
    // A transport fault (status 0) retries immediately.
    assert_eq!(ask(&w, 0, true, 0, now), Some(Duration::ZERO));
    // An attempted credential after a 429 waits at least 10s, which the default
    // max-retry-interval of 0 forbids; an untried one may go immediately.
    assert_eq!(ask(&w, 429, true, 0, now), None);
    assert_eq!(ask(&w, 429, false, 0, now), Some(Duration::ZERO));
    let w = World::new(&keyed(&retrying(10, ""), 1));
    assert_eq!(ask(&w, 429, true, 0, now), Some(Duration::from_secs(10)));
    fail(&w, now);
    let later = now + Duration::from_millis(1);
    assert_eq!(ask(&w, 429, true, 0, later), Some(Duration::from_secs(10)));
    let w = World::new(&keyed(&retrying(9, ""), 1));
    fail(&w, now);
    assert_eq!(ask(&w, 429, true, 0, later), None);
    let w = World::new(&keyed(&retrying(0, "  cooldown:\n    disable-cooling: true\n"), 1));
    fail(&w, later);
    assert_eq!(
        ask(&w, 429, true, 0, later),
        Some(Duration::ZERO),
        "disabled cooling has no floor"
    );
    assert_eq!(ask(&w, 0, true, 1, later), None);
}

/// A 429 with a reset six days away (`max-trusted-cooldown` bounds it).
fn weekly_limit(scope: FailureScope) -> ExecError {
    let mut error = ExecError::local(429, scope, "usage_limit_reached");
    error.retry_after = Some(Duration::from_secs(6 * 24 * 3600));
    error
}

const BOUNDED: &str = "routing:\n  cooldown:\n    max-trusted-cooldown: 10\n";

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `a_stale_probe_cancellation_keeps_the_newer_reservation` (:5372-5407). Changed: the window
// is opened by a recorded pick at `opened` instead of written into the old scheduler, and
// the first probe's hold lapses by asking `PROBE_HOLD` (30 s) later instead of rewriting
// its instant; cancellations are `Selector::record` with `Outcome::Cancelled`.
/// A probe whose hold lapsed was taken over by a later pick: the first probe's
/// cancellation leaves the account reserved for the second, whose own does not.
#[test]
fn a_stale_probe_cancellation_keeps_the_newer_reservation() {
    let w = World::new(&keyed(BOUNDED, 1));
    let opened = Instant::now();
    // A bounded window of the 10 s minimum that ended a second ago.
    let (p, c) = w.pick("fast", None, opened).unwrap();
    w.record(
        "fast",
        None,
        &p,
        &c,
        &w.fail(&c, weekly_limit(FailureScope::Model)),
        opened,
    );
    let now = opened + Duration::from_secs(11);
    let (first, c) = w.pick("fast", None, now).expect("the probe");
    assert_eq!(
        (first.id.as_str(), first.model.as_str()),
        (p.id.as_str(), p.model.as_str()),
        "the window's key"
    );
    assert!(w.pick("fast", None, now).is_err(), "reserved");
    // The first probe's hold lapses, and the next pick probes again.
    let later = now + Duration::from_secs(31);
    let (second, _) = w.pick("fast", None, later).expect("the second probe");
    w.record("fast", None, &first, &c, &Outcome::Cancelled, later);
    assert!(w.pick("fast", None, later).is_err(), "still reserved");
    w.record("fast", None, &second, &c, &Outcome::Cancelled, later);
    assert!(w.pick("fast", None, later).is_ok(), "its own cancellation frees it");
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `a_late_success_keeps_a_newer_window` (:5454-5489). Changed: picks, acceptance and
// results go through the `Selector`; the ended credential-wide window is opened by a pick
// recorded 11 s before the stream's success instead of written into the old scheduler.
/// A request picked before a bounded window opened succeeds after it (a stream that
/// outlived the 429): its answer is older than the window, which stays, live or
/// ended, until its own probe.
#[test]
fn a_late_success_keeps_a_newer_window() {
    let now = Instant::now();
    // A model window, opened by a request picked after the stream.
    let w = World::new(&keyed("", 1));
    let (stream, c) = w.pick("fast", None, now).unwrap();
    let (other, _) = w.pick("fast", None, now).unwrap();
    w.record(
        "fast",
        None,
        &other,
        &c,
        &w.fail(&c, weekly_limit(FailureScope::Model)),
        now,
    );
    assert!(w.pick("fast", None, now).is_err(), "cooling");
    w.selector.accepted(&stream, &c, now);
    w.record("fast", None, &stream, &c, &Outcome::Success, now);
    assert!(w.pick("fast", None, now).is_err(), "the window stands");
    // A credential-wide window that already ended keeps its probe.
    let w = World::new(&keyed(BOUNDED, 1));
    let opened = now;
    let (stream, c) = w.pick("fast", None, opened).unwrap();
    let (window, _) = w.pick("fast", None, opened).unwrap();
    w.record(
        "fast",
        None,
        &window,
        &c,
        &w.fail(&c, weekly_limit(FailureScope::Credential)),
        opened,
    );
    let later = opened + Duration::from_secs(11);
    w.selector.accepted(&stream, &c, later);
    w.record("fast", None, &stream, &c, &Outcome::Success, later);
    let _probe = w.pick("fast", None, later).expect("the window's probe");
    assert!(w.pick("fast", None, later).is_err(), "one probe");
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/runtime/state.rs
// `successes_dispatched_before_a_cooldown_keep_it` (:5410-5452). Changed: picks, results
// and the re-dispatch go through the `Selector`; the credits-fallback lease
// (`lease_credential`, Antigravity) is not part of this assembly, so that leg is left to
// the lane that brings the Antigravity executor (L7).
/// Go 35af74f9 (TestManager_Issue6643_InFlightSuccessesKeepFreshQuotaCooldown):
/// successes of requests dispatched before a 429 was recorded leave the cooldown; a lease
/// dispatched again after it (a refresh-and-retry) clears it.
#[test]
fn successes_dispatched_before_a_cooldown_keep_it() {
    let now = Instant::now();
    let w = World::new(&keyed("", 1));
    let (in_flight, c) = w.pick("fast", None, now).unwrap();
    let (mut retried, _) = w.pick("fast", None, now).unwrap();
    let (failed, _) = w.pick("fast", None, now).unwrap();
    let mut quota = ExecError::local(429, FailureScope::Model, "rate limited");
    quota.retry_after = Some(Duration::from_secs(3600));
    w.record("fast", None, &failed, &c, &w.fail(&c, quota), now);
    assert!(w.pick("fast", None, now).is_err(), "cooling");
    w.record("fast", None, &in_flight, &c, &Outcome::Success, now);
    assert!(w.pick("fast", None, now).is_err(), "a stale success keeps it");
    w.selector.redispatch(&mut retried);
    w.record("fast", None, &retried, &c, &Outcome::Success, now);
    assert!(w.pick("fast", None, now).is_ok(), "a later dispatch clears it");
}
