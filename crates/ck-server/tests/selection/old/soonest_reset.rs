//! The `soonest-reset` strategy.

use super::*;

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

#[test]
fn default_strategy_stays_round_robin_and_ignores_resets() {
    // The configured default is random (owner 2026-11-19); an explicit round-robin keeps
    // alternating and ignores resets.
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

/// A management reset clears the probe record (the account is probed again) and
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
    let mut pick =
        |sel: &Selection, set: &[&Credential]| s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone();
    // The thread starts on `a` while it is the only account: that was `a`'s probe.
    assert_eq!(pick(&thread, &[&a]), "a");
    let fresh = selection("m");
    assert_eq!(pick(&fresh, &[&a, &b]), "b");
    s.reset_cooldowns("a");
    let mut pick =
        |sel: &Selection, set: &[&Credential]| s.pick_ranked(&tag(set), sel, &policy, &ranks, now).unwrap().id.clone();
    assert_eq!(pick(&fresh, &[&a, &b]), "a", "probed again");
    assert_eq!(pick(&fresh, &[&a, &b]), "b");
    assert_eq!(pick(&thread, &[&a, &b]), "a", "the pin is kept");
}
