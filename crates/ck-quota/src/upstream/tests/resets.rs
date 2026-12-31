// A cooldown reset and the requests still unanswered at that moment.

use super::*;

/// A usage limit that answers a request sent before the reset records nothing, on any of the
/// credential's models; one sent after it, or one without a stamp, cools as ever.
#[test]
fn a_usage_limit_from_before_a_reset_records_nothing() {
    let (a, b) = (cred("a"), cred("b"));
    let p = Policy::default();
    let now = Instant::now();
    for scope in [FailureScope::Model, FailureScope::Credential] {
        let limit = hinted(scope, secs(6 * 24 * H));
        let mut s = State::default();
        let first = s.dispatch();
        let second = s.dispatch();
        let third = s.dispatch();
        s.reset_cooldowns(&a);
        s.record_dispatched_t(&a, "m", &limit, &p, 0, first, now);
        s.record_dispatched_t(&a, "other", &limit, &p, 0, third, now);
        assert!(s.cooldowns.is_empty(), "{scope:?}");
        s.record_dispatched_t(&b, "m", &limit, &p, 0, second, now);
        assert!(s.cooling(&b, "m", now), "{scope:?}: the other credential was not reset");

        let after = s.dispatch();
        s.record_dispatched_t(&a, "m", &limit, &p, 0, after, now);
        assert!(s.cooling(&a, "m", now), "{scope:?}: sent after the reset");

        s.reset_cooldowns(&a);
        s.record_dispatched_t(&a, "m", &limit, &p, 0, 0, now);
        assert!(s.cooling(&a, "m", now), "{scope:?}: no stamp");

        // The mark leaves with the credential.
        s.reset_cooldowns(&a);
        s.reconcile(&[]);
        s.record_dispatched_t(&a, "m", &limit, &p, 0, first, now);
        assert!(s.cooling(&a, "m", now), "{scope:?}: removed");
    }
}

/// The ignored limit leaves the success watermark of a newer cooldown where it was.
#[test]
fn a_usage_limit_from_before_a_reset_moves_no_watermark() {
    let c = cred("a");
    let p = Policy::default();
    let now = Instant::now();
    let mut s = State::default();
    let stale = s.dispatch();
    s.reset_cooldowns(&c);
    let failed = s.dispatch();
    let unavailable = Outcome::Failure(ExecError::local(503, FailureScope::Model, "overloaded"));
    s.record_dispatched_t(&c, "m", &unavailable, &p, 0, failed, now);
    let success = s.dispatch();
    s.record_dispatched_t(&c, "m", &hinted(FailureScope::Model, secs(H)), &p, 0, stale, now);
    s.record_dispatched_t(&c, "m", &Outcome::Success, &p, 0, success, now);
    assert!(!s.cooling(&c, "m", now));
}

/// A reset says nothing about a sign-in or the upstream's health.
#[test]
fn other_failures_from_before_a_reset_still_cool() {
    let c = cred("a");
    let p = Policy::default();
    let now = Instant::now();
    for (status, text) in [
        (401, "unauthorized"),
        (403, "forbidden"),
        (503, "overloaded"),
        (429, "cloudflare challenge"),
    ] {
        let mut s = State::default();
        let stale = s.dispatch();
        s.reset_cooldowns(&c);
        let failure = Outcome::Failure(ExecError::local(status, FailureScope::Model, text));
        s.record_dispatched_t(&c, "m", &failure, &p, 0, stale, now);
        assert!(s.cooling(&c, "m", now), "{status} {text}");
    }
}
