//! The per-route `load-balancers` list.

use super::*;

// ---------------------------------------------------------------------------------------
// `load-balancers`: `fast` is `[up-a/*, up-b/fast, up-c/model-c-fast]`, and
// `up-c` (mock C) exposes `model-c-fast` under its own name.

const LB: &str = "load-balancers:\n  - name: fast\n    targets: [up-a/*, up-b/fast, up-c/model-c-fast]\n";

fn up_c(mock: &Mock) -> String {
    entry("up-c", mock, &[KEY_C], &[("model-c-fast", None)], &[])
}

/// `routing`, the standard load balancer and `entries`.
fn balanced(routing: &str, entries: &[String]) -> String {
    format!("{routing}{LB}{}", upstreams(entries))
}

fn three() -> (Mock, Mock, Mock) {
    (Mock::start(vec![]), Mock::start(vec![]), Mock::start(vec![]))
}

#[test]
fn load_balancer_uses_targets_left_to_right() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    for n in 0..20 {
        let before = a.seen().len();
        let reply = ask(&service, "fast", None, n);
        assert_done(&reply);
        assert_eq!(a.seen().len(), before + 1, "A serves");
        assert_eq!(routed(&reply).as_deref(), Some("up-a"), "{}", reply.head);
    }
    assert!(sent_models(&a).iter().all(|m| m == "model-a"));
    assert!(b.seen().is_empty() && c.seen().is_empty());
}

#[test]
fn star_target_means_the_route_name() {
    let (a, b, c) = three();
    let with_other = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast")), ("model-a2", Some("other"))],
        &[],
    );
    let service = serve(&balanced("", &[with_other, up_b(&b), up_c(&c)]), 1000);
    for n in 0..20 {
        assert_done(&ask(&service, "fast", None, n));
    }
    let sent = sent_models(&a);
    assert_eq!(sent.len(), 20);
    assert!(sent.iter().all(|m| m == "model-a"), "never model-a2: {sent:?}");
}

#[test]
fn load_balancer_falls_through_to_each_tiers_model() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    let slow = || Reply::Json(429, SLOW_DOWN.into());
    // R1: A fails, the same request moves to the second tier and sends B's model.
    a.push(slow());
    assert_done(&ask(&service, "fast", None, 0));
    assert_eq!(sent_models(&b), ["model-b"]);
    // R2: A cools and B fails: the third tier with C's model.
    b.push(slow());
    assert_done(&ask(&service, "fast", None, 1));
    // R3: A and B both cool: straight to C.
    assert_done(&ask(&service, "fast", None, 2));
    assert_eq!(sent_models(&c), ["model-c-fast", "model-c-fast"]);
    assert_eq!((a.seen().len(), b.seen().len()), (1, 2));
    let lines = attempts(&service, 5);
    let mut requests: Vec<(String, Vec<(u64, String)>)> = Vec::new();
    for line in &lines {
        let id = request_id(line);
        let step = (number(line, "attempt"), target(line));
        match requests.iter_mut().find(|(r, _)| *r == id) {
            Some((_, steps)) => steps.push(step),
            None => requests.push((id, vec![step])),
        }
    }
    let steps: Vec<Vec<(u64, String)>> = requests.into_iter().map(|(_, s)| s).collect();
    let s = |n: u64, t: &str| (n, t.to_owned());
    assert_eq!(
        steps,
        [
            vec![s(1, "up-a/model-a"), s(2, "up-b/model-b")],
            vec![s(1, "up-b/model-b"), s(2, "up-c/model-c-fast")],
            vec![s(1, "up-c/model-c-fast")],
        ],
        "{lines:?}"
    );
}

/// `up-a` with two keys, each a separate account in the first tier.
fn up_a_two_keys(mock: &Mock, models: &[(&str, Option<&str>)]) -> String {
    entry("up-a", mock, &[KEY_A1, KEY_A2], models, &[])
}

#[test]
fn load_balancer_tier_is_random_and_sticky() {
    let (a, b, c) = three();
    let tail = balanced(
        "",
        &[up_a_two_keys(&a, &[("model-a", Some("fast"))]), up_b(&b), up_c(&c)],
    );
    let service = serve(&tail, 1000);
    let mut keys = BTreeSet::new();
    for n in 0..40 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 0);
        keys.insert(last_auth(&a));
    }
    // Uniform random over two keys: one key 40 times has probability 2 * 2^-40 = 2^-39.
    assert_eq!(keys.len(), 2, "both accounts of the tier: {keys:?}");
    assert_done(&ask(&service, "fast", Some("s1"), 40));
    let bound = last_auth(&a);
    for n in 41..60 {
        assert_done(&ask(&service, "fast", Some("s1"), n));
        assert_eq!(last_auth(&a), bound, "s1 keeps its account");
    }
    assert!(b.seen().is_empty() && c.seen().is_empty());
}

/// `up-a` (two keys) and `up-b` both also expose `slow`, an ordinary route.
fn with_slow(a: &Mock, b: &Mock, c: &Mock) -> Vec<String> {
    vec![
        up_a_two_keys(a, &[("model-a", Some("fast")), ("model-a-slow", Some("slow"))]),
        entry(
            "up-b",
            b,
            &[KEY_B],
            &[("model-b", Some("fast")), ("model-b-slow", Some("slow"))],
            &[],
        ),
        up_c(c),
    ]
}

/// The credentials that served the `slow` requests so far.
fn slow_accounts(a: &Mock, b: &Mock) -> BTreeSet<String> {
    a.seen()
        .iter()
        .chain(b.seen().iter())
        .filter(|s| upstream_body(s)["model"].as_str().is_some_and(|m| m.ends_with("-slow")))
        .filter_map(|s| s.auth.clone())
        .collect()
}

#[test]
fn load_balancer_tier_ignores_global_strategy() {
    let (a, b, c) = three();
    let routing = "routing:\n  strategy: fill-first\n";
    let service = serve(&balanced(routing, &with_slow(&a, &b, &c)), 1000);
    let mut keys = BTreeSet::new();
    for n in 0..40 {
        let session = format!("s{n}");
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some(&session), n), 0);
        keys.insert(last_auth(&a));
    }
    // Fill-first would put all 40 on the first key; random does so with probability 2^-39.
    assert_eq!(keys.len(), 2, "random within the tier: {keys:?}");
    for n in 40..50 {
        let session = format!("s{n}");
        assert_done(&ask(&service, "slow", Some(&session), n));
    }
    assert_eq!(slow_accounts(&a, &b).len(), 1, "the ordinary route keeps fill-first");
}

#[test]
fn load_balancer_stays_sticky_when_affinity_is_off() {
    let (a, b, c) = three();
    let routing = "routing:\n  strategy: round-robin\n  session-affinity: false\n";
    let service = serve(&balanced(routing, &with_slow(&a, &b, &c)), 1000);
    assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some("s1"), 0), 0);
    let bound = last_auth(&a);
    for n in 1..20 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", Some("s1"), n), 0);
        assert_eq!(last_auth(&a), bound, "the load-balancer route stays sticky");
    }
    for n in 20..26 {
        assert_done(&ask(&service, "slow", Some("s1"), n));
    }
    assert!(
        slow_accounts(&a, &b).len() >= 2,
        "the ordinary route is not sticky with affinity off (round-robin moves on)"
    );
}

#[test]
fn load_balancer_recovery_does_not_take_back_a_session() {
    let (a, b, c) = three();
    let service = serve(&balanced("", &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    a.push(Reply::Json(429, SLOW_DOWN.into()));
    assert_done(&ask(&service, "fast", Some("s1"), 0));
    assert_eq!((a.seen().len(), b.seen().len()), (1, 1), "s1 binds to B while A cools");
    thread::sleep(COOL);
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", Some("s1"), 1),
        1,
        "s1 keeps B"
    );
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", Some("s2"), 2),
        0,
        "s2 starts on A"
    );
}

#[test]
fn load_balancer_overrides_global_order_only_for_its_route() {
    let (a, b, c) = three();
    let routing = "routing:\n  providers:\n    order: [up-b, up-a]\n";
    let entries = vec![
        entry(
            "up-a",
            &a,
            &[KEY_A],
            &[("model-a", Some("fast")), ("model-a-slow", Some("slow"))],
            &[],
        ),
        entry(
            "up-b",
            &b,
            &[KEY_B],
            &[("model-b", Some("fast")), ("model-b-slow", Some("slow"))],
            &[],
        ),
        up_c(&c),
    ];
    let service = serve(&balanced(routing, &entries), 1000);
    for n in 0..10 {
        assert_eq!(
            served_by(&service, &[&a, &b, &c], "fast", None, n),
            0,
            "the entry's tiers"
        );
    }
    for n in 10..20 {
        assert_eq!(
            served_by(&service, &[&a, &b, &c], "slow", None, n),
            1,
            "the global order"
        );
    }
}

#[test]
fn load_balancer_route_owns_its_bare_name() {
    let (a, b, c) = three();
    let (d, e) = (Mock::start(vec![]), Mock::start(vec![]));
    let entries = vec![
        up_a(&a),
        up_b(&b),
        up_c(&c),
        entry(
            "up-d",
            &d,
            &[KEY_D],
            &[("model-d", Some("fast"))],
            &[("prefix", "team-d")],
        ),
        entry("up-e", &e, &[KEY_E], &[("fast", None)], &[]),
    ];
    let service = serve(&balanced("", &entries), 1000);
    for n in 0..20 {
        assert_done(&ask(&service, "fast", None, n));
    }
    assert!(
        d.seen().is_empty() && e.seen().is_empty(),
        "unlisted entries no longer serve `fast`"
    );
    assert_eq!(
        served_by(&service, &[&a, &b, &c, &d, &e], "team-d/fast", None, 20),
        3,
        "the prefixed path still reaches D"
    );
}

#[test]
fn same_provider_in_two_targets_refuses_to_start() {
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    let with_other = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast")), ("model-a2", Some("other"))],
        &[],
    );
    let lb = "load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/other]\n";
    let service = Service::configured(true, &format!("{lb}{}", upstreams(&[with_other, up_b(&b)])));
    let (status, output) = service.refused_start();
    assert!(!status.success(), "{output}");
    assert!(output.contains("load-balancers[0]"), "{output}");
    assert!(output.contains("up-a"), "names the repeated provider: {output}");
}

#[test]
fn load_balancer_name_survives_force_model_prefix() {
    let (a, b, c) = three();
    let prefixed = entry(
        "up-b",
        &b,
        &[KEY_B],
        &[("model-b", Some("fast"))],
        &[("prefix", "team-b")],
    );
    let routing = "routing:\n  force-model-prefix: true\n";
    let service = serve(&balanced(routing, &[up_a(&a), prefixed, up_c(&c)]), 1000);
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", None, 0),
        0,
        "`fast` is served"
    );
    a.push(Reply::Json(429, SLOW_DOWN.into()));
    assert_done(&ask(&service, "fast", None, 1));
    assert_eq!(
        served_by(&service, &[&a, &b, &c], "fast", None, 2),
        1,
        "A cools: up-b/fast"
    );
    assert!(sent_models(&b).iter().all(|m| m == "model-b"));
    assert_eq!(b.seen().len(), 2);
}

#[test]
fn excluded_provider_tier_is_empty() {
    let (a, b, c) = three();
    let routing = "routing:\n  providers:\n    exclude: [up-a]\n";
    let service = serve(&balanced(routing, &[up_a(&a), up_b(&b), up_c(&c)]), 1000);
    for n in 0..10 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 1);
    }
    assert!(a.seen().is_empty());
}

#[test]
fn disabled_target_falls_through() {
    let (a, b, c) = three();
    let disabled = entry(
        "up-a",
        &a,
        &[KEY_A],
        &[("model-a", Some("fast"))],
        &[("disabled", "true")],
    );
    let service = serve(&balanced("", &[disabled, up_b(&b), up_c(&c)]), 1000);
    for n in 0..5 {
        assert_eq!(served_by(&service, &[&a, &b, &c], "fast", None, n), 1);
    }
}

#[test]
fn invalid_load_balancers_refuse_to_start() {
    // Startup checks: one case each, with the item and the field
    // the error must name.
    let cases: [(&str, &str, &str); 7] = [
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/*]\n    weights: [1]\n",
            "load-balancers[0]",
            "weights",
        ),
        (
            "load-balancers:\n  - name: team/fast\n    targets: [up-a/*]\n",
            "load-balancers[0]",
            "name",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/*]\n  - name: FAST\n    targets: [up-b/fast]\n",
            "load-balancers[1]",
            "name",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: []\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a]\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-x/fast]\n",
            "load-balancers[0]",
            "targets",
        ),
        (
            "load-balancers:\n  - name: fast\n    targets: [up-a/fast, up-a/fast]\n",
            "load-balancers[0]",
            "targets",
        ),
    ];
    let (a, b) = (Mock::start(vec![]), Mock::start(vec![]));
    for (i, (lb, item, name)) in cases.into_iter().enumerate() {
        let service = Service::configured(true, &format!("{lb}{}", upstreams(&[up_a(&a), up_b(&b)])));
        let (status, output) = service.refused_start();
        assert!(!status.success(), "case {}: {output}", i + 1);
        assert!(
            output.contains(item) && output.contains(name),
            "case {}: names {item} and `{name}`: {output}",
            i + 1
        );
    }
}
