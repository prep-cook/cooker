//! Retry waits, probe reservations and quota windows.

use super::*;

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

#[test]
fn retry_selection_uses_the_credential_override_before_the_routing_default() {
    for (global, entry, waits) in [
        (1, "", true),
        (1, "      request-retry: 0\n", false),
        (0, "      request-retry: 1\n", true),
    ] {
        let config = keyed(&format!("routing: {{retry: {{request-retry: {global}}}}}\n"), 1);
        let config = config.replace("      keys:", &format!("{entry}      keys:"));
        let w = World::new(&config);
        let (route, candidates) = w.route("fast");
        assert_eq!(candidates.len(), 1);
        let actual = w
            .selector
            .retry_wait(&w.routing, &route, &[&candidates[0]], 0, &[], Instant::now());
        assert_eq!(actual, waits.then_some(Duration::ZERO), "{global}, {entry}");
    }
}

/// A 429 with a reset six days away (`max-trusted-cooldown` bounds it).
fn weekly_limit(scope: FailureScope) -> ExecError {
    let mut error = ExecError::local(429, scope, "usage_limit_reached");
    error.retry_after = Some(Duration::from_secs(6 * 24 * 3600));
    error
}

const BOUNDED: &str = "routing:\n  cooldown:\n    max-trusted-cooldown: 10\n";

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

// The credits-fallback lease (`lease_credential`, Antigravity) is not part of this assembly.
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
