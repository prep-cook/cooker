//! Picking a member: rotation, acquiring and the rules applied.

use super::*;

#[test]
fn rotation_tracks_previous_identity_and_provider_model_keys() {
    let a = cred("a");
    let b = cred("b");
    let c = cred("c");
    let p = Policy::default();
    let now = Instant::now();
    let mut s = State::default();
    assert_eq!(s.pick(&tag(&[&c, &b, &a]), &selection("m"), &p, now).unwrap().id, "a");
    assert_eq!(s.pick(&tag(&[&a, &c]), &selection("m"), &p, now).unwrap().id, "c");
    assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
    assert_eq!(s.pick(&tag(&[&a, &b]), &selection("other"), &p, now).unwrap().id, "a");
    assert_eq!(s.pick(&tag(&[&a, &b]), &selection("m(high)"), &p, now).unwrap().id, "b");
}

#[test]
fn smooth_weights_keep_signed_credits_across_temporary_exclusions() {
    let a = cred_w("a", 5);
    let b = cred_w("b", 1);
    let c = cred_w("c", 1);
    let p = Policy {
        strategy: Strategy::WeightedRoundRobin,
        ..Default::default()
    };
    let now = Instant::now();
    let mut s = State::default();
    let picks: Vec<_> = (0..7)
        .map(|_| {
            s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now)
                .unwrap()
                .id
                .clone()
        })
        .collect();
    assert_eq!(picks, ["a", "a", "b", "a", "c", "a", "a"]);
    let mut s = State::default();
    assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
    assert_eq!(s.pick(&tag(&[&b, &c]), &selection("m"), &p, now).unwrap().id, "b");
    assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "a");
    assert_eq!(s.pick(&tag(&[&a, &b, &c]), &selection("m"), &p, now).unwrap().id, "c");
    // The weight parsing and `admits` half moved to ck-provider candidate tests
    // (`weight_parsing_and_admission_match_baseline`).
}

// The single-lock acquire transaction and `Strategy::Random`.

fn fresh<'a>(tier: &'a [&'a dyn Member], strategy: Strategy, providers: &'a [String]) -> Choice<'a> {
    Choice::Fresh {
        tier,
        strategy,
        providers,
        route: "m",
    }
}

#[test]
fn acquire_rechecks_availability_reserves_the_probe_and_stamps_the_dispatch() {
    let (a, b) = (cred("a"), cred("b"));
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(7));
    let start = Instant::now();
    let providers = ["claude".to_owned()];
    let tier: [&dyn Member; 2] = [&a, &b];
    let o = hinted(FailureScope::Model, secs(6 * 24 * H)).observed();
    up.apply(
        "a",
        "m",
        &o,
        &CoolingRules::default(),
        up.outside_selection_generation(),
        0,
        start,
    );
    // `a` cools: only `b` is ever acquired, each with the next dispatch stamp.
    for seq in 1..=4 {
        let got = up.acquire(fresh(&tier, Strategy::Random, &providers), start).unwrap();
        assert_eq!((got.index, got.seq), (1, seq));
    }
    // A sticky pick of the cooling member is refused; once its bounded window ends, the
    // first acquire reserves its probe and the next finds it held.
    assert_eq!(up.acquire(Choice::Sticky { member: &a }, start), None);
    let end = start + secs(H);
    let probe = up.acquire(Choice::Sticky { member: &a }, end).unwrap();
    assert_eq!((probe.index, probe.seq), (0, 5));
    assert_eq!(up.wait("a", "m", end), Some(PROBE_HOLD));
    assert_eq!(up.acquire(Choice::Sticky { member: &a }, end), None);
    // Nothing ready in the tier: no stamp is spent.
    let only_a: [&dyn Member; 1] = [&a];
    assert_eq!(up.acquire(fresh(&only_a, Strategy::RoundRobin, &providers), end), None);
    assert_eq!(up.acquire(Choice::Sticky { member: &b }, end).unwrap().seq, 6);
}

#[test]
fn random_is_uniform_over_the_tier_and_seeded() {
    let creds: Vec<Cred> = ["a", "b", "c"].into_iter().map(cred).collect();
    let tier: Vec<&dyn Member> = creds.iter().map(|c| c as &dyn Member).collect();
    let providers = ["claude".to_owned()];
    let run = |seed| {
        let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(seed));
        let now = Instant::now();
        (0..300)
            .map(|_| {
                up.acquire(fresh(&tier, Strategy::Random, &providers), now)
                    .unwrap()
                    .index
            })
            .collect::<Vec<_>>()
    };
    let picks = run(42);
    assert_eq!(picks, run(42), "a seeded source repeats");
    for i in 0..3 {
        let n = picks.iter().filter(|p| **p == i).count();
        assert!((60..=140).contains(&n), "member {i} picked {n} of 300");
    }
    // Random keeps no rotation state: a round-robin pick afterwards starts at the first id.
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(1));
    let now = Instant::now();
    for _ in 0..5 {
        up.acquire(fresh(&tier, Strategy::Random, &providers), now);
    }
    assert_eq!(
        up.acquire(fresh(&tier, Strategy::RoundRobin, &providers), now)
            .unwrap()
            .index,
        0
    );
}

#[test]
fn sticky_acquire_leaves_the_rotation_alone() {
    let (a, b) = (cred("a"), cred("b"));
    let tier: [&dyn Member; 2] = [&a, &b];
    let providers = ["claude".to_owned()];
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
    let now = Instant::now();
    assert_eq!(
        up.acquire(fresh(&tier, Strategy::RoundRobin, &providers), now)
            .unwrap()
            .index,
        0
    );
    for _ in 0..3 {
        up.acquire(Choice::Sticky { member: &a }, now).unwrap();
    }
    assert_eq!(
        up.acquire(fresh(&tier, Strategy::RoundRobin, &providers), now)
            .unwrap()
            .index,
        1
    );
}

#[test]
fn rejected_tokens_hold_until_the_fingerprint_changes() {
    struct T(&'static str);
    impl Member for T {
        fn id(&self) -> &str {
            "a"
        }
        fn provider(&self) -> &str {
            "claude"
        }
        fn weight(&self) -> i64 {
            1
        }
        fn model(&self) -> &str {
            "m"
        }
        fn windows(&self) -> &Windows {
            const W: Windows = Windows {
                weekly_reset: None,
                rolled_over: None,
                exhausted: false,
            };
            &W
        }
        fn tokens(&self) -> &str {
            self.0
        }
    }
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
    let now = Instant::now();
    up.reject_tokens("a", "old", "refused");
    assert_eq!(up.ready(&[&T("old"), &T("new")], now), [false, true]);
    assert_eq!(up.acquire(Choice::Sticky { member: &T("old") }, now), None);
    assert!(up.acquire(Choice::Sticky { member: &T("new") }, now).is_some());
}

/// Availability and the probe follow each member's own model key, never the route.
#[test]
fn each_candidate_is_checked_under_its_own_model_key() {
    struct K(&'static str, &'static str);
    impl Member for K {
        fn id(&self) -> &str {
            self.0
        }
        fn provider(&self) -> &str {
            "claude"
        }
        fn weight(&self) -> i64 {
            1
        }
        fn model(&self) -> &str {
            self.1
        }
        fn windows(&self) -> &Windows {
            const W: Windows = Windows {
                weekly_reset: None,
                rolled_over: None,
                exhausted: false,
            };
            &W
        }
        fn tokens(&self) -> &str {
            ""
        }
    }
    let (a, b) = (K("a", "model-a"), K("b", "model-b"));
    let tier: [&dyn Member; 2] = [&a, &b];
    let providers = ["claude".to_owned()];
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
    let now = Instant::now();
    let o = unhinted(FailureScope::Model).observed();
    up.apply(
        "a",
        "model-a",
        &o,
        &CoolingRules::default(),
        up.outside_selection_generation(),
        0,
        now,
    );
    // The route's own key is free; `a` cools under its model, so fill-first takes `b`.
    up.apply(
        "b",
        "fast",
        &o,
        &CoolingRules::default(),
        up.outside_selection_generation(),
        0,
        now,
    );
    let choice = Choice::Fresh {
        tier: &tier,
        strategy: Strategy::FillFirst,
        providers: &providers,
        route: "fast",
    };
    assert_eq!(up.acquire(choice, now).unwrap().index, 1);
    assert_eq!(up.ready(&tier, now), [false, true]);
}

/// The first acquire after a bounded window ends reserves its probe, on the fresh path as on
/// the sticky one.
fn one_probe_per_expired_bounded_window(sticky: bool) {
    let a = cred("a");
    let tier: [&dyn Member; 1] = [&a];
    let providers = ["claude".to_owned()];
    let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
    let start = Instant::now();
    let o = hinted(FailureScope::Model, secs(6 * 24 * H)).observed();
    up.apply(
        "a",
        "m",
        &o,
        &CoolingRules::default(),
        up.outside_selection_generation(),
        0,
        start,
    );
    let end = start + secs(H);
    let choice = || {
        if sticky {
            Choice::Sticky { member: &a }
        } else {
            fresh(&tier, Strategy::Random, &providers)
        }
    };
    assert!(up.acquire(choice(), end).is_some(), "the probe is due");
    assert_eq!(up.wait("a", "m", end), Some(PROBE_HOLD), "reserved");
    assert_eq!(up.acquire(choice(), end), None, "one probe only");
}

#[test]
fn one_probe_per_expired_bounded_window_fresh() {
    one_probe_per_expired_bounded_window(false);
}

#[test]
fn one_probe_per_expired_bounded_window_sticky() {
    one_probe_per_expired_bounded_window(true);
}

fn quota_with_reset(status: u16, reset: u64) -> Failed {
    Failed {
        status,
        go_status: 429,
        retry_after: Some(secs(reset)),
        credential_scoped: true,
        quota_exhausted: status == 402,
        text: "quota refused".to_owned(),
        action: Action {
            cooldown: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn billing_selection_requires_a_unanimous_active_hold() {
    enum Other {
        Status(u16, &'static str),
        Rejected,
        Exhausted,
        Probe,
    }
    use Other::*;

    let rules = CoolingRules {
        max_trusted_cooldown: secs(120),
        ..Default::default()
    };
    let now = Instant::now();
    let (a, b) = (cred("a"), cred("b"));
    let billing = Some(HoldReason::Billing);
    let cases = [
        (Some(Status(402, "another refusal")), 0, Some(1800), billing, false),
        (Some(Status(429, "rate limit")), 0, Some(1), None, false),
        (Some(Status(404, "model not supported")), 0, Some(1800), None, false),
        (Some(Rejected), 0, Some(1800), None, false),
        (Some(Status(503, "outage")), 0, Some(60), None, false),
        (Some(Probe), 0, Some(30), None, false),
        (Some(Exhausted), 0, Some(120), None, true),
        (None, 1800, None, None, false),
    ];
    for (i, (other, elapsed, wait, held, cooldown)) in cases.into_iter().enumerate() {
        let up = Upstream::new(rules, fastrand::Rng::with_seed(0));
        let refusal = |status, message| go_classify::observed(&ExecError::local(status, FailureScope::Model, message));
        let apply = |id, failure, at| up.apply(id, "m", &Observed::Failure(failure), &rules, 0, up.dispatch(), at);
        let eligible: &[&dyn Member] = match other {
            Some(Exhausted) => &[&b],
            None => &[&a],
            _ => &[&a, &b],
        };
        if !matches!(other, Some(Exhausted)) {
            apply(&a, refusal(402, "payment required"), now);
        }
        match other {
            Some(Status(status, message)) => apply(&b, refusal(status, message), now),
            Some(Rejected) => {
                apply(&b, refusal(402, "another refusal"), now);
                up.reject_tokens(&b, b.tokens(), "invalid_grant");
            }
            Some(Exhausted) => apply(&b, quota_with_reset(402, 120), now),
            Some(Probe) => {
                apply(&b, quota_with_reset(429, 240), now - secs(120));
                assert!(up.acquire(Choice::Sticky { member: &b }, now).is_some());
            }
            None => {}
        }
        let at = now + secs(elapsed);
        assert_eq!(
            up.ready(eligible, at).iter().any(|&ready| ready),
            elapsed > 0,
            "case {i}"
        );
        let failure = up.unavailable(eligible, at);
        assert_eq!(
            (failure.wait, failure.held, failure.cooldown),
            (wait.map(secs), held, cooldown),
            "case {i}"
        );
        if held.is_some() {
            assert_eq!(failure.cause.as_deref(), Some("another refusal"));
        }
    }
}
