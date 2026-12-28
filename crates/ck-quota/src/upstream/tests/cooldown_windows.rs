//! Cooldown windows: how far a reset is trusted and what may move a deadline.

use super::*;

/// A stated reset six days away is trusted for one hour, then for doubling windows
/// while the account keeps answering 429, and never past the stated reset. Success
/// clears the escalation; `0` trusts the stated reset.
#[test]
fn quota_resets_are_trusted_up_to_a_doubling_bound() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let reset = start + secs(6 * 24 * H);
    for (scope, key) in [(FailureScope::Model, "m"), (FailureScope::Credential, "")] {
        let mut s = State::default();
        let mut now = start;
        for window in [1, 2, 4, 8, 16, 32, 64] {
            s.record(&c, "m", &hinted(scope, reset - now), &p, now);
            assert_eq!(s.wait(&c, "m", now), Some(secs(window * H)), "{scope:?}");
            assert_eq!(entry(&s, &c, key).trust.stated, Some(reset), "{scope:?}: stated kept");
            assert_eq!(entry(&s, &c, key).level, 0, "{scope:?}: backoff level untouched");
            now += secs(window * H);
            assert!(s.retry_eligible(&c, "m", now));
        }
        // 127 hours have passed; the next window would be 128 hours, past the reset.
        s.record(&c, "m", &hinted(scope, reset - now), &p, now);
        assert_eq!(
            s.wait(&c, "m", now),
            Some(reset - now),
            "{scope:?}: capped by the stated reset"
        );
        // The account came back early: success clears the escalation.
        let mut s = State::default();
        s.record(&c, "m", &hinted(scope, reset - start), &p, start);
        let then = start + secs(H);
        s.record(&c, "m", &hinted(scope, reset - then), &p, then);
        assert_eq!(s.wait(&c, "m", then), Some(secs(2 * H)));
        let later = start + secs(3 * H);
        s.record(&c, "m", &Outcome::Success, &p, later);
        s.record(&c, "m", &hinted(scope, reset - later), &p, later);
        assert_eq!(
            s.wait(&c, "m", later),
            Some(secs(H)),
            "{scope:?}: back to the first bound"
        );
    }
    // A reset shorter than the bound is kept as stated.
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(30 * MIN)), &p, start);
    assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
    assert!(!entry(&s, &c, "m").trust.bounded);
    // `0` trusts the whole stated reset.
    let off = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, reset - start), &off, start);
    assert_eq!(s.wait(&c, "m", start), Some(reset - start));
}

/// The trust count is its own: the no-hint backoff level neither raises the first
/// bound nor is changed by a cut window.
#[test]
fn trust_count_and_backoff_level_are_separate() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    // No-hint 429s first: the backoff level climbs (1 s, 2 s, 4 s, ...).
    let mut s = State::default();
    let mut now = Instant::now();
    for _ in 0..9 {
        s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
        now += secs(600);
    }
    assert_eq!(entry(&s, &c, "m").level, 9);
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(H)), "the first bound, not 2^9 hours");
    assert_eq!(entry(&s, &c, "m").level, 9, "the backoff level stays");
    // Hinted first, then no-hint 429s after the window: the backoff runs from its
    // own level, and the next cut window still doubles.
    let mut s = State::default();
    let mut now = Instant::now();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    now += secs(H);
    s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(1)), "the first backoff step");
    now += secs(1);
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(2 * H)), "the trust count survived");
}

/// A stated reset that lands during a cooldown the bound did not set (a 5xx, a
/// 401, a no-hint 429 backoff) opens a bounded window instead of probing at once.
#[test]
fn a_reset_inside_another_cooldown_gets_the_bound() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    let first = |status: u16, scope| {
        let mut s = State::default();
        s.record(
            &c,
            "m",
            &Outcome::Failure(ExecError::local(status, scope, "earlier")),
            &p,
            start,
        );
        s
    };
    for (status, scope, earlier) in [
        (503, FailureScope::Credential, secs(60)),
        (429, FailureScope::Model, secs(1)),
    ] {
        let mut s = first(status, scope);
        assert_eq!(s.wait(&c, "m", start), Some(earlier));
        let at = start + Duration::from_millis(500);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, at);
        assert_eq!(s.wait(&c, "m", at), Some(secs(H)), "after {status}");
        assert!(entry(&s, &c, "m").trust.bounded, "after {status}");
        // A concurrent 6-day answer inside that window neither extends nor escalates.
        let later = at + secs(60);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, later);
        assert_eq!(s.wait(&c, "m", at), Some(secs(H)), "after {status}");
        assert_eq!(entry(&s, &c, "m").trust.window, Some(0), "after {status}");
    }
    // A longer cooldown from another cause stands, and is not marked bounded.
    let mut s = first(401, FailureScope::Credential);
    let cap = Policy {
        max_trusted_cooldown: secs(600),
        ..Policy::default()
    };
    s.record(&c, "m", &hinted(FailureScope::Model, days), &cap, start);
    assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
    assert!(!entry(&s, &c, "m").trust.bounded);
}

/// Inside a live bounded window, a concurrent stated reset keeps the probe deadline
/// unless it is earlier; with the setting off the later deadline wins.
#[test]
fn concurrent_resets_keep_or_shorten_the_window() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let window = |s: &mut State, policy: &Policy| {
        s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), policy, start);
    };
    // A 45-minute reset at minute 30 does not push the probe to minute 75.
    let mut s = State::default();
    window(&mut s, &p);
    let at = start + secs(30 * MIN);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(45 * MIN)), &p, at);
    assert_eq!(s.wait(&c, "m", start), Some(secs(H)));
    // A 30-minute reset at minute 1 moves it up to minute 31.
    let mut s = State::default();
    window(&mut s, &p);
    let at = start + secs(MIN);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(30 * MIN)), &p, at);
    assert_eq!(s.wait(&c, "m", start), Some(secs(31 * MIN)));
    assert_eq!(entry(&s, &c, "m").trust.window, Some(0), "not a new window");
    // Setting off: the later deadline stays.
    let off = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(H)), &off, start);
    let at = start + secs(30 * MIN);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(45 * MIN)), &off, at);
    assert_eq!(s.wait(&c, "m", start), Some(secs(75 * MIN)));
}

/// A success dispatched before a live
/// cooldown was recorded leaves it, model-keyed or credential-level, and across a
/// restore while serving; one dispatched after it, or one without a stamp, clears it.
#[test]
fn a_success_dispatched_before_a_cooldown_keeps_it() {
    let c = cred("a");
    let p = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let (now, wall) = (Instant::now(), SystemTime::now());
    let g = 0;
    let quota = || hinted(FailureScope::Model, secs(H));
    // Here a credential-level 429 is the credential's quota, which no success clears;
    // the credential-level case uses a 503 with a retry hint.
    let unavailable = || {
        let mut e = ExecError::local(503, FailureScope::Model, "unavailable");
        e.retry_after = Some(secs(H));
        Outcome::Failure(e)
    };
    for (model, failure) in [("m", quota()), ("", unavailable())] {
        let mut s = State::default();
        let stale = s.dispatch();
        let failed = s.dispatch();
        s.record_dispatched_t(&c, model, &failure, &p, g, failed, now);
        s.record_dispatched_t(&c, model, &Outcome::Success, &p, g, stale, now);
        s.record_dispatched_t(&c, model, &Outcome::Success, &p, g, failed, now);
        assert!(s.cooling(&c, model, now), "{model:?}: the stale successes keep it");
        let after = s.dispatch();
        s.record_dispatched_t(&c, model, &Outcome::Success, &p, g, after, now);
        assert!(!s.cooling(&c, model, now), "{model:?}: a later dispatch clears it");

        let again = s.dispatch();
        s.record_dispatched_t(&c, model, &failure, &p, g, again, now);
        s.record_dispatched_t(&c, model, &Outcome::Success, &p, g, 0, now);
        assert!(!s.cooling(&c, model, now), "{model:?}: an unstamped success clears it");
    }
    // A skipped credential-level failure (a connection drop) still moves the
    // credential's watermark past a success dispatched before it.
    let mut s = State::default();
    let first = s.dispatch();
    s.record_dispatched_t(&c, "", &unavailable(), &p, g, first, now);
    let success = s.dispatch();
    let dropped = Outcome::Failure(ExecError::local(0, FailureScope::Model, "http2: client conn is closed"));
    let third = s.dispatch();
    s.record_dispatched_t(&c, "", &dropped, &p, g, third, now);
    s.record_dispatched_t(&c, "", &Outcome::Success, &p, g, success, now);
    assert!(s.cooling(&c, "", now), "the skipped failure stamped the credential");
    // A restore keeps the live watermark; a cooldown
    // restored after a restart has none, and any success clears it.
    let mut s = State::default();
    let stale = s.dispatch();
    let failed = s.dispatch();
    s.record_dispatched_t(&c, "m", &quota(), &p, g, failed, now);
    let saved = s.records(&c, "claude", now, wall);
    assert!(s.restore(&c, &saved[0], Duration::ZERO, now, wall));
    s.record_dispatched_t(&c, "m", &Outcome::Success, &p, g, stale, now);
    assert!(s.cooling(&c, "m", now), "the restore kept the watermark");
    let mut restarted = State::default();
    assert!(restarted.restore(&c, &saved[0], Duration::ZERO, now, wall));
    let first = restarted.dispatch();
    restarted.record_dispatched_t(&c, "m", &Outcome::Success, &p, g, first, now);
    assert!(!restarted.cooling(&c, "m", now), "no watermark after a restart");
    // A credential-wide 429 stamps every sibling it extends.
    let mut s = State::default();
    let other = s.dispatch();
    s.record_dispatched_t(&c, "other", &quota(), &p, g, other, now);
    let stale = s.dispatch();
    let wide = s.dispatch();
    s.record_dispatched_t(&c, "m", &hinted(FailureScope::Credential, secs(H)), &p, g, wide, now);
    s.cooldowns.remove(&(c.id.clone(), String::new()));
    s.record_dispatched_t(&c, "other", &Outcome::Success, &p, g, stale, now);
    assert!(
        s.cooling(&c, "other", now),
        "the sibling carries the credential's watermark"
    );
}

/// A 503 from a request already in flight inside a live bounded window: the window
/// stands, and its saved record keeps the stated reset and count.
#[test]
fn a_503_inside_a_bounded_window_keeps_it() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let days = secs(6 * 24 * H);
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    let at = now + secs(30 * MIN);
    let unavailable = ExecError::local(503, FailureScope::Model, "overloaded");
    s.record(&c, "m", &Outcome::Failure(unavailable), &p, at);
    let saved = &s.records(&c, "claude", at, wall + secs(30 * MIN))[0];
    assert!(saved.quota.exceeded);
    assert_eq!(saved.quota.next_recover_at, Some(wall + days));
    assert_eq!(saved.quota.trust_windows, 1);
    assert_eq!(saved.reason, "quota");
}

/// The cause of an unavailable model is what blocks it now, a held probe included; only
/// when nothing does is it the cooldown that ended last.
#[test]
fn the_cause_is_the_cooldown_that_still_blocks() {
    let c = cred("a");
    let p = Policy::default();
    let overloaded = Outcome::Failure(ExecError::local(503, FailureScope::Model, "overloaded"));
    let cause = |s: &State, at| s.cause(&[&c], at).unwrap().status;
    let start = Instant::now();
    let mut s = State::default();
    s.record(&c, "m", &overloaded, &p, start);
    let lapsed = start + secs(2 * MIN);
    assert_eq!(cause(&s, lapsed), 503, "nothing blocks");
    s.record(
        &c,
        "other",
        &hinted(FailureScope::Credential, secs(6 * 24 * H)),
        &p,
        lapsed,
    );
    assert_eq!(cause(&s, lapsed), 429, "the credential's quota blocks `m` too");
    // The model's next 503 ends after the credential's window, which its probe still holds.
    let end = lapsed + secs(H);
    s.record(&c, "m", &overloaded, &p, end - secs(50));
    let probing = end + secs(20);
    assert_eq!(cause(&s, probing), 503, "both ended, the 503 last");
    s.reserve_probe(&c, "other", probing);
    assert_eq!(cause(&s, probing), 429, "the probe blocks");
}

#[test]
fn paid_success_restores_the_quota_under_a_503_until_its_own_reset() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    for wait in [secs(MIN), secs(2 * H)] {
        let mut s = State::default();
        s.record(&c, "m", &hinted(FailureScope::Model, secs(H)), &p, start);
        let credits = s.outside_selection_generation();
        let mut busy = ExecError::local(503, FailureScope::Model, "overloaded");
        busy.retry_after = Some(wait);
        s.record_picked(&c, "m", &Outcome::Failure(busy), &p, credits, start + secs(1));
        let now = start + secs(2);
        assert!(!s.quota_cooling(&c, "m", now));
        s.record_picked(&c, "m", &Outcome::Success, &p, credits, now);
        assert!(s.quota_cooling(&c, "m", now));
        assert_eq!(s.wait(&c, "m", now), Some(secs(H - 2)));
        let restored = entry(&s, &c, "m");
        assert_eq!((restored.status, restored.error.as_str()), (429, "quota"));
        assert_eq!(restored.quota_under, None);
        assert_eq!(s.wait(&c, "other", now), None);
    }
}

#[test]
fn paid_success_clears_a_challenge_even_when_it_answered_429() {
    let c = cred("a");
    let p = Policy::default();
    let now = Instant::now();
    let mut s = State::default();
    let challenge = ExecError::local(429, FailureScope::Model, "cloudflare challenge");
    s.record(&c, "m", &Outcome::Failure(challenge), &p, now);
    assert!(s.quota_cooling(&c, "m", now));
    let credits = s.outside_selection_generation();
    s.record_picked(&c, "m", &Outcome::Success, &p, credits, now);
    assert_eq!(s.wait(&c, "m", now), None);
}

/// A Cloudflare challenge from a request already in flight inside a live bounded
/// window leaves the window as it is but still raises the level.
#[test]
fn a_cloudflare_challenge_inside_a_bounded_window_raises_the_level() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, start);
    let challenge = Outcome::Failure(ExecError::local(403, FailureScope::Model, "cloudflare challenge"));
    for (n, level) in [(1, 1), (2, 2)] {
        s.record(&c, "m", &challenge, &p, start + secs(n * MIN));
        assert_eq!(entry(&s, &c, "m").level, level);
        assert_eq!(s.wait(&c, "m", start), Some(secs(H)), "the window stands");
        assert!(entry(&s, &c, "m").trust.bounded);
    }
}

/// The backoff level climbs under Cloudflare challenges too, even inside a live window; a
/// stated reset there still gets the first bound.
#[test]
fn a_reset_inside_a_cloudflare_window_gets_the_first_bound() {
    let c = cred("a");
    let p = Policy::default();
    let mut now = Instant::now();
    let mut s = State::default();
    for _ in 0..5 {
        let challenge = ExecError::local(403, FailureScope::Model, "cloudflare challenge");
        s.record(&c, "m", &Outcome::Failure(challenge), &p, now);
        now += secs(1);
    }
    assert!(entry(&s, &c, "m").level >= 5);
    assert!(s.wait(&c, "m", now).is_some(), "inside the challenge window");
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
}

#[test]
fn cooldown_deadlines_floor_backoff_and_sibling_success() {
    let c = cred("a");
    let p = Policy::default();
    let now = Instant::now();
    let mut s = State::default();
    let fail = |status, scope, hint| {
        let mut e = ExecError::local(status, scope, "failure");
        e.retry_after = hint;
        Outcome::Failure(e)
    };
    s.record(&c, "sibling", &fail(404, FailureScope::Model, None), &p, now);
    s.record(
        &c,
        "m",
        &fail(429, FailureScope::Credential, Some(Duration::from_secs(2))),
        &p,
        now,
    );
    assert_eq!(s.wait(&c, "m", now), Some(Duration::from_secs(10)));
    assert_eq!(s.wait(&c, "new", now), Some(Duration::from_secs(10)));
    assert_eq!(
        s.wait(&c, "sibling", now),
        Some(Duration::from_secs(43200)),
        "quota must not shorten sibling"
    );
    s.record(&c, "sibling", &Outcome::Success, &p, now + Duration::from_secs(1));
    assert_eq!(
        s.wait(&c, "sibling", now),
        Some(Duration::from_secs(43200)),
        "inflight success cannot clear live quota"
    );
    assert_eq!(
        s.wait(&c, "new", now + Duration::from_secs(10)),
        None,
        "deadline boundary"
    );
    s.record(&c, "new", &Outcome::Success, &p, now + Duration::from_secs(10));
    assert!(s.wait(&c, "sibling", now + Duration::from_secs(10)).is_some());
    let mut s = State::default();
    s.record(&c, "m", &fail(429, FailureScope::Model, None), &p, now);
    assert_eq!(s.wait(&c, "m(high)", now), Some(Duration::from_secs(1)));
    s.record(&c, "m", &fail(429, FailureScope::Model, None), &p, now);
    assert_eq!(
        s.wait(&c, "m", now),
        Some(Duration::from_secs(1)),
        "active quota reused"
    );
    s.record(
        &c,
        "m",
        &fail(429, FailureScope::Model, None),
        &p,
        now + Duration::from_secs(1),
    );
    assert_eq!(
        s.wait(&c, "m", now + Duration::from_secs(1)),
        Some(Duration::from_secs(2))
    );
    assert_eq!(s.wait(&c, "other", now), None, "model failure stays local");
    for (status, seconds) in [
        (401, 1800),
        (402, 1800),
        (403, 1800),
        (404, 43200),
        (408, 60),
        (500, 60),
        (526, 60),
    ] {
        let mut s = State::default();
        s.record(&c, "m", &fail(status, FailureScope::Model, None), &p, now);
        assert_eq!(
            s.wait(&c, "m", now),
            Some(Duration::from_secs(seconds)),
            "status {status}"
        );
    }
}

/// A forced cooldown (a matched `*-and-cooldown` rule) cools despite the account's
/// `disable_cooling`, with the status's own duration.
#[test]
fn forced_cooldown_overrides_the_account_cooling_switch() {
    let now = Instant::now();
    for (status, seconds) in [(401, 1800), (404, 43200), (429, 1), (503, 60)] {
        let mut failed = go_classify::observed(&ExecError::local(status, FailureScope::Credential, "forced"));
        failed.action = Action {
            matched: true,
            stop: true,
            cooldown: true,
            force_cooldown: true,
        };
        failed.cooling_disabled = true;
        let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
        up.apply(
            "a",
            "m",
            &Observed::Failure(failed.clone()),
            &CoolingRules::default(),
            0,
            0,
            now,
        );
        assert_eq!(
            up.wait("a", "m", now),
            Some(Duration::from_secs(seconds)),
            "status {status}"
        );
        // Without the force, the account's switch leaves it uncooled.
        failed.action.force_cooldown = false;
        let up = Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0));
        up.apply(
            "a",
            "m",
            &Observed::Failure(failed),
            &CoolingRules::default(),
            0,
            0,
            now,
        );
        assert_eq!(up.wait("a", "m", now), None, "status {status} not forced");
    }
}

// A result applies the rules of its own request's configuration, whatever was installed since;
// the installed rules are only for restoring saved cooldowns.
#[test]
fn a_result_applies_the_rules_it_is_given() {
    let upstream = Upstream::new(Policy::default().rules(), fastrand::Rng::with_seed(7));
    let now = Instant::now();
    let failure = Outcome::Failure(ExecError::local(503, FailureScope::Model, "service unavailable")).observed();
    let disabled = CoolingRules {
        transient_error_cooldown_seconds: -1,
        ..Policy::default().rules()
    };
    upstream.set_rules(disabled);
    upstream.apply(
        "a",
        "m",
        &failure,
        &Policy::default().rules(),
        upstream.outside_selection_generation(),
        1,
        now,
    );
    assert!(
        upstream.cooling("a", "m", now),
        "the request's rules cool a transient failure after a publication disabled it"
    );
    upstream.apply(
        "b",
        "m",
        &failure,
        &disabled,
        upstream.outside_selection_generation(),
        2,
        now,
    );
    assert!(
        !upstream.cooling("b", "m", now),
        "a request served under the new rules does not"
    );
}
