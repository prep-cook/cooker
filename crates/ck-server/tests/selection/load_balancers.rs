//! `load-balancers` routes and the atomicity of a pick.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, mpsc};

use ck_data_control::select::Candidate;
use ck_quota::upstream::Member;

use super::*;

const LB: &str = "api-keys:\n  openai-compatibility:\n    - name: up-a\n      base-url: http://a/v1\n      keys: [{api-key: a1}, {api-key: a2}]\n      models: [{name: model-a, alias: fast}]\n    - name: up-b\n      base-url: http://b/v1\n      keys: [{api-key: b1}]\n      models: [{name: model-b, alias: fast}]\n    - name: up-c\n      base-url: http://c/v1\n      keys: [{api-key: c1}]\n      models: [{name: fast}]\nload-balancers:\n  - name: fast\n    targets: [up-b/fast, up-a/*]\n";

/// A `load-balancers` route owns its bare name, tiers left to right,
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

/// The global exclude empties that target's tier.
#[test]
fn excluded_provider_tier_is_empty() {
    let w = World::new(&with_routing("routing:\n  providers:\n    exclude: [UP-B]\n", LB));
    let now = Instant::now();
    for _ in 0..5 {
        let (_, c) = w.pick("fast", None, now).unwrap();
        assert_ne!(World::key(&c), "b1");
    }
}

/// Configured strategies outside `load-balancers` keep their old behaviour.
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
    let cfg = ck_config::Config::parse(TWO_KEYS).unwrap();
    assert_eq!(cfg.routing.strategy, Configured::Random);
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

/// `session-affinity-subagents: false` holds on a sticky
/// `load-balancers` route even when ordinary affinity is off: a subagent does not
/// inherit its parent's account.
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

/// A candidate that stops the first pick inside tier matching until released.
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

/// A record cannot run between `pick`'s availability check and its distribution. A candidate
/// pauses inside tier matching (after `Upstream::ready` released the upstream lock, while the
/// `Selector` lock is held); a concurrent `record` must wait until the pick finishes.
#[test]
fn pick_and_record_are_serialised_between_ready_and_distribution() {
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
