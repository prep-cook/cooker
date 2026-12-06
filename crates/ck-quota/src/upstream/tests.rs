// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/scheduler.rs (tests,
// :2045-4723). 31 of the 39 ck-quota tests of slice-2-plan §2.1 (the other eight need
// ck-provider inputs and moved with a recorded reason, see verification.md). Each test body
// is the baseline's; only the harness below changed: a credential is a test `Member` that
// derefs to its id, `Outcome`/`ExecError`/`Policy` are test stand-ins, and an outcome becomes
// `Observed` through `go_classify`, the baseline classifier's non-JSON subset.

use super::cooldown::{Cooldown, MAX_TRUST_WINDOW, PROBE_HOLD, Trust};
use super::state::State;
use super::*;
use std::time::{Duration, Instant, SystemTime};

/// Test stand-in for `ck_core::exec::FailureScope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum FailureScope {
    Model,
    Credential,
    Request,
    Transport,
}

/// Test stand-in for `ck_core::exec::ExecError` (the fields the cooldown tests set).
#[derive(Debug, Clone)]
struct ExecError {
    status: u16,
    scope: FailureScope,
    body: String,
    retry_after: Option<Duration>,
}

impl ExecError {
    fn local(status: u16, scope: FailureScope, text: &str) -> Self {
        Self {
            status,
            scope,
            body: text.to_owned(),
            retry_after: None,
        }
    }
}

/// Test stand-in for the old `runtime::state::Outcome`.
#[derive(Debug, Clone)]
enum Outcome {
    Success,
    Cancelled,
    Failure(ExecError),
}

/// The cooldown half of the old `Policy` the tests set, with the old defaults.
#[derive(Debug, Clone, Copy)]
struct Policy {
    max_trusted_cooldown: Duration,
    transient_error_cooldown_seconds: i64,
    strategy: Strategy,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            max_trusted_cooldown: CoolingRules::default().max_trusted_cooldown,
            transient_error_cooldown_seconds: 0,
            strategy: Strategy::RoundRobin,
        }
    }
}

impl Policy {
    fn rules(&self) -> CoolingRules {
        CoolingRules {
            transient_error_cooldown_seconds: self.transient_error_cooldown_seconds,
            max_trusted_cooldown: self.max_trusted_cooldown,
        }
    }
}

/// The baseline classifier (546ca49d scheduling/classify.rs) for the plain-text errors of
/// these tests, with no request-scoped rules and cooling enabled (old `Policy::default`).
/// JSON bodies need the full classifier and are refused here; ck-provider owns it.
mod go_classify {
    use super::{ExecError, FailureScope};

    fn lower(s: &str) -> String {
        // The test texts are ASCII, where Go `strings.ToLower` is ASCII lowering.
        s.to_ascii_lowercase()
    }
    fn text(e: &ExecError) -> String {
        if e.body.is_empty() {
            format!("status {}", e.status)
        } else {
            e.body.clone()
        }
    }
    fn go_status(e: &ExecError) -> u16 {
        if e.scope == FailureScope::Transport {
            0
        } else {
            e.status
        }
    }
    // classify.rs:202-205 (explicit_model_not_found needs JSON: false here).
    pub fn model_support(status: u16, text: &str) -> bool {
        let lower = lower(text.trim());
        matches!(status, 400 | 404 | 422)
            && !lower.is_empty()
            && [
                "model_not_supported",
                "requested model is not supported",
                "requested model is unsupported",
                "requested model is unavailable",
                "model is not supported",
                "model not supported",
                "unsupported model",
                "model unavailable",
                "not available for your plan",
                "not available for your account",
            ]
            .iter()
            .any(|p| lower.contains(p))
    }
    // classify.rs:207-210.
    pub fn invalid_grant(status: u16, text: &str) -> bool {
        lower(text).contains("invalid_grant") && matches!(status, 0 | 400 | 401)
    }
    // classify.rs:212-220.
    pub fn cloudflare(status: u16, text: &str) -> bool {
        let lower = lower(text.trim());
        status < 500
            && (lower.contains("challenge-platform")
                || lower.contains("cf-mitigated")
                || lower.contains("cloudflare challenge")
                || (lower.contains("just a moment") && lower.contains("cloudflare")))
    }
    // classify.rs:146-178, non-JSON path (the Claude thread check needs "thread state").
    fn request_fault(status: u16, text: &str) -> bool {
        if status == 402 || status == 429 {
            return false;
        }
        let lower = lower(text);
        if status == 404 && lower.contains("thread state") && lower.contains("previous_message_id") {
            return true;
        }
        if lower.contains("item with id")
            && lower.contains("not found")
            && lower.contains("items are not persisted when `store` is set to false")
        {
            return true;
        }
        matches!(status, 400 | 409 | 413 | 422)
    }
    // classify.rs:222-233 (tests carry no headers: Request scope is explicit).
    fn request_invalid(e: &ExecError) -> bool {
        if e.scope == FailureScope::Request {
            return true;
        }
        let (status, text) = (go_status(e), text(e));
        if cloudflare(status, &text) || invalid_grant(status, &text) || model_support(status, &text) {
            return false;
        }
        request_fault(status, &text)
    }
    // classify.rs:313-351.
    fn http2_closed(lower: &str) -> bool {
        lower.contains("http2: client connection force closed via clientconn.close")
            || lower.contains("http2: client conn is closed")
    }
    fn lifecycle(lower: &str) -> bool {
        matches!(
            lower,
            "context canceled" | "context deadline exceeded" | "eof" | "unexpected eof"
        ) || [
            "websocket: close 1000",
            "websocket: close 1001",
            "websocket: close 1006",
            "unexpected eof",
        ]
        .iter()
        .any(|n| lower.contains(n))
            || http2_closed(lower)
    }
    fn transient(lower: &str) -> bool {
        [
            "tls: tls handshake",
            "tls handshake timeout",
            "wsarecv",
            "wsasend",
            "a connection attempt failed",
            "connection refused",
            "connection reset",
            "i/o timeout",
            "no such host",
            "server misbehaving",
            "network is unreachable",
            "no route to host",
            "broken pipe",
            "connection aborted",
            "use of closed network connection",
            "unexpected eof",
        ]
        .iter()
        .any(|n| lower.contains(n))
            || http2_closed(lower)
    }
    // classify.rs:296-311 and :352-360 (explicit_model_not_found needs JSON: false here).
    fn skips_cooldown(e: &ExecError) -> bool {
        let t = text(e);
        let transport = e.scope == FailureScope::Transport || lower(t.trim()).starts_with("upstream request failed");
        if request_invalid(e) || transport {
            return true;
        }
        if !(e.status == 0 && e.scope == FailureScope::Model) {
            return false;
        }
        let l = lower(t.trim());
        lifecycle(&l) || transient(&l)
    }

    pub fn observed(e: &ExecError) -> super::Failed {
        let t = text(e);
        assert!(
            !t.trim_start().starts_with(['{', '[']),
            "JSON needs ck-provider's classifier"
        );
        let status = go_status(e);
        super::Failed {
            status: e.status,
            go_status: status,
            retry_after: e.retry_after,
            model_support: model_support(status, &t),
            cloudflare: cloudflare(status, &t),
            invalid_grant: invalid_grant(status, &t),
            credential_scoped: e.scope == FailureScope::Credential && e.status == 429,
            action: super::Action {
                matched: false,
                stop: request_invalid(e),
                cooldown: !skips_cooldown(e),
                force_cooldown: false,
            },
            cooling_disabled: false,
            text: t,
        }
    }
}

impl Outcome {
    fn observed(&self) -> Observed {
        match self {
            Outcome::Success => Observed::Success,
            Outcome::Cancelled => Observed::Neutral,
            Outcome::Failure(e) => Observed::Failure(go_classify::observed(e)),
        }
    }
}

/// A test credential: a `Member` that derefs to its id, so `&c` reads as the id the
/// state is keyed by.
struct Cred {
    id: String,
    weight: i64,
    windows: Windows,
}

impl std::ops::Deref for Cred {
    type Target = str;
    fn deref(&self) -> &str {
        &self.id
    }
}

impl Member for Cred {
    fn id(&self) -> &str {
        &self.id
    }
    fn provider(&self) -> &str {
        "claude"
    }
    fn weight(&self) -> i64 {
        self.weight
    }
    fn model(&self) -> &str {
        "m"
    }
    fn windows(&self) -> &Windows {
        &self.windows
    }
    fn tokens(&self) -> &str {
        ""
    }
}

fn cred(id: &str) -> Cred {
    cred_w(id, 1)
}

fn cred_w(id: &str, weight: i64) -> Cred {
    Cred {
        id: id.to_owned(),
        weight,
        windows: Windows::default(),
    }
}

fn tag<'a>(creds: &[&'a Cred]) -> Vec<&'a Cred> {
    creds.to_vec()
}

/// The old test `Selection` fields the picks read.
struct Selection {
    provider: String,
    model: String,
}

fn selection(model: &str) -> Selection {
    Selection {
        provider: "claude".into(),
        model: model.into(),
    }
}

impl State {
    /// Old test-only `record` (scheduler.rs:1313-1315).
    fn record(&mut self, c: &str, model: &str, outcome: &Outcome, policy: &Policy, now: Instant) {
        self.record_picked(c, model, outcome, policy, self.generation, now);
    }

    /// Old test-only `record_picked` (scheduler.rs:1318-1329).
    fn record_picked(&mut self, c: &str, model: &str, outcome: &Outcome, policy: &Policy, picked: u32, now: Instant) {
        self.record_dispatched_t(c, model, outcome, policy, picked, 0, now);
    }

    /// `record_dispatched` with the test stand-ins.
    #[allow(clippy::too_many_arguments)]
    fn record_dispatched_t(
        &mut self,
        c: &str,
        model: &str,
        outcome: &Outcome,
        policy: &Policy,
        picked: u32,
        seq: u64,
        now: Instant,
    ) {
        self.record_dispatched(c, model, &outcome.observed(), &policy.rules(), picked, seq, now);
    }

    /// Old test-only `pick` (scheduler.rs:987-995) for one provider and no session: the
    /// unbound pick over one tier.
    fn pick<'a>(
        &mut self,
        candidates: &[&'a Cred],
        selection: &Selection,
        policy: &Policy,
        _now: Instant,
    ) -> Option<&'a Cred> {
        let members: Vec<&dyn Member> = candidates.iter().map(|c| *c as &dyn Member).collect();
        let mut rng = fastrand::Rng::with_seed(0);
        let providers = [selection.provider.clone()];
        let picked = self.distribute(&members, &providers, &selection.model, policy.strategy, &mut rng);
        candidates.iter().copied().find(|c| c.id == picked.id())
    }
}

const H: u64 = 3600;
const MIN: u64 = 60;

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// A 429 whose stated reset is `stated` from `at`.
fn hinted(scope: FailureScope, stated: Duration) -> Outcome {
    let mut e = ExecError::local(429, scope, "usage_limit_reached");
    e.retry_after = Some(stated);
    Outcome::Failure(e)
}

fn unhinted(scope: FailureScope) -> Outcome {
    Outcome::Failure(ExecError::local(429, scope, "rate limited"))
}

fn entry<'a>(s: &'a State, c: &str, model: &str) -> &'a Cooldown {
    &s.cooldowns[&(c.to_owned(), model.to_owned())]
}

// Source: scheduler.rs:2054
/// The quota a recovery keeps under a 401 survives a restore while serving (a saved
/// record is the 401's alone) and keeps its own kind: a Cloudflare challenge that
/// answered 429 stays one, and a credential-wide quota that reached a model's 401
/// keeps the quota's status. Error text that does not name the 401 stays.
#[test]
fn a_quota_under_a_401_keeps_its_kind_through_restore_and_recovery() {
    let (c, d) = (cred("a"), cred("b"));
    let p = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let (start, wall) = (Instant::now(), SystemTime::now());
    let unauthorized = |text: &str| Outcome::Failure(ExecError::local(401, FailureScope::Credential, text));
    let mut challenge = ExecError::local(429, FailureScope::Model, "<title>Just a moment...</title> cloudflare");
    challenge.retry_after = Some(secs(2 * H));
    let mut s = State::default();
    s.record(&c, "restored", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
    s.record(&c, "cloudflare", &Outcome::Failure(challenge), &p, start);
    s.record(&c, "plain", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
    s.record(&d, "sibling", &unauthorized("unauthorized"), &p, start);
    // Inside the challenge's 10s cooldown.
    let answered = start + secs(2);
    for model in ["restored", "cloudflare"] {
        s.record(&c, model, &unauthorized("unauthorized"), &p, answered);
    }
    s.record(&c, "plain", &unauthorized("status 401"), &p, answered);
    s.record(
        &d,
        "other",
        &hinted(FailureScope::Credential, secs(2 * H)),
        &p,
        answered,
    );
    assert!(
        entry(&s, &d, "sibling").quota,
        "the credential-wide quota reached the 401"
    );
    let restored = s
        .records(&c, "claude", answered, wall)
        .into_iter()
        .find(|r| r.model == "restored")
        .unwrap();
    assert!(!restored.quota.exceeded, "the saved record is the 401's");
    assert!(s.restore(&c, &restored, true, Duration::ZERO, answered, wall));
    let cases = [
        (&c, "restored", "quota"),
        (&c, "cloudflare", "cloudflare challenge"),
        (&c, "plain", "status 401"),
        (&d, "sibling", "credential_quota"),
    ];
    let blocked: Vec<_> = cases.iter().map(|(x, m, _)| s.wait(x, m, answered)).collect();
    assert!(s.clear_unauthorized("a", answered));
    assert!(s.clear_unauthorized("b", answered));
    for (x, model, error) in cases {
        let e = entry(&s, x, model);
        assert_eq!((e.quota, e.status, e.error.as_str()), (true, 429, error), "{model}");
    }
    let after: Vec<_> = cases.iter().map(|(x, m, _)| s.wait(x, m, answered)).collect();
    assert_eq!(after, blocked, "each stays blocked until the same time");
    assert!(after.iter().all(Option::is_some));
}

// Source: scheduler.rs:2115
/// Which cooldowns the SIWC recovery clears: model keys match a 401 or
/// "unauthorized" in the error (Go's status-message check), the credential-wide key
/// only Go's `isUnauthorizedError`; other causes and other credentials stay.
#[test]
fn clear_unauthorized_matches_go_per_key_kind() {
    let now = Instant::now();
    let cooldown = |status: u16, error: &str| Cooldown {
        deadline: now + Duration::from_secs(600),
        level: 0,
        status,
        quota: false,
        error: error.into(),
        since: SystemTime::now(),
        credential: false,
        trust: Trust::default(),
        quota_kind: None,
        quota_under: None,
        recorded: 0,
    };
    let mut s = State::default();
    for (id, model, c) in [
        ("a", "401", cooldown(401, "upstream said no")),
        ("a", "403-text", cooldown(403, "unauthorized operation")),
        ("a", "403", cooldown(403, "forbidden")),
        ("a", "", cooldown(403, "unauthorized operation")),
        ("b", "401", cooldown(401, "upstream said no")),
    ] {
        s.cooldowns.insert((id.into(), model.into()), c);
    }
    assert!(s.clear_unauthorized("a", now));
    let mut left: Vec<_> = s.cooldowns.keys().map(|(id, m)| (id.as_str(), m.as_str())).collect();
    left.sort();
    assert_eq!(left, [("a", ""), ("a", "403"), ("b", "401")]);
    for (status, error) in [(401, "x"), (403, "Status 401: revoked"), (403, "HTTP 401 Unauthorized")] {
        s.cooldowns.insert(("a".into(), String::new()), cooldown(status, error));
        assert!(s.clear_unauthorized("a", now), "{status} {error}");
        assert!(
            !s.cooldowns.contains_key(&("a".into(), String::new())),
            "{status} {error}"
        );
    }
    assert!(!s.clear_unauthorized("a", now), "nothing left to clear");
}

// Source: scheduler.rs:2159
/// Go keeps `ModelState.Quota` when a 401 lands on a model under a live quota, and
/// the SIWC recovery keeps that block (with its quota reason) while it lasts: the
/// model is not freed early. A quota that ended before the recovery goes with the 401.
#[test]
fn a_401_over_a_live_quota_keeps_the_quota_through_recovery() {
    let c = cred("a");
    let start = Instant::now();
    let unauthorized = Outcome::Failure(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    // Go's own cooldowns (the 401 replaces the entry) and a bounded window (the
    // window stands and takes the 401's error).
    for (cap, replaced) in [(Duration::ZERO, 401), (Policy::default().max_trusted_cooldown, 429)] {
        let p = Policy {
            max_trusted_cooldown: cap,
            ..Policy::default()
        };
        let mut s = State::default();
        s.record(&c, "long", &hinted(FailureScope::Model, secs(2 * H)), &p, start);
        s.record(&c, "short", &hinted(FailureScope::Model, secs(MIN)), &p, start);
        let answered = start + secs(MIN / 2);
        s.record(&c, "long", &unauthorized, &p, answered);
        s.record(&c, "short", &unauthorized, &p, answered);
        assert_eq!(entry(&s, &c, "long").status, replaced, "{cap:?}");
        let blocked = s.wait(&c, "long", answered);
        let bind = start + secs(5 * MIN);
        assert!(s.clear_unauthorized("a", bind), "{cap:?}");
        let long = entry(&s, &c, "long");
        assert_eq!(
            (long.quota, long.status, long.error.as_str()),
            (true, 429, "quota"),
            "{cap:?}"
        );
        assert_eq!(
            s.wait(&c, "long", bind),
            blocked.map(|b| b - (bind - answered)),
            "{cap:?}: still blocked until the same time"
        );
        assert!(s.wait(&c, "long", bind).is_some_and(|w| w > secs(30 * MIN)), "{cap:?}");
        assert_eq!(s.wait(&c, "short", bind), None, "{cap:?}: its quota had ended");
    }
}

// Source: scheduler.rs:2319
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

// Source: scheduler.rs:2334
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

// Source: scheduler.rs:2492
/// A stated reset six days away is trusted for one hour, then for doubling windows
/// while the account keeps answering 429, and never past the stated reset. Success
/// clears the escalation; `0` trusts the stated reset as Go does.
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
            assert_eq!(entry(&s, &c, key).level, 0, "{scope:?}: Go's level untouched");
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
    // `0` is Go: the whole stated reset.
    let go = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, reset - start), &go, start);
    assert_eq!(s.wait(&c, "m", start), Some(reset - start));
}

// Source: scheduler.rs:2548
/// The trust count is its own: Go's no-hint backoff level neither raises the first
/// bound nor is changed by a cut window.
#[test]
fn trust_count_and_go_backoff_level_are_separate() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    // No-hint 429s first: Go's level climbs (1 s, 2 s, 4 s, ...).
    let mut s = State::default();
    let mut now = Instant::now();
    for _ in 0..9 {
        s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
        now += secs(600);
    }
    assert_eq!(entry(&s, &c, "m").level, 9);
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(H)), "the first bound, not 2^9 hours");
    assert_eq!(entry(&s, &c, "m").level, 9, "Go's level keeps its meaning");
    // Hinted first, then no-hint 429s after the window: Go's backoff runs from its
    // own level, and the next cut window still doubles.
    let mut s = State::default();
    let mut now = Instant::now();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    now += secs(H);
    s.record(&c, "m", &unhinted(FailureScope::Model), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(1)), "Go's first backoff step");
    now += secs(1);
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    assert_eq!(s.wait(&c, "m", now), Some(secs(2 * H)), "the trust count survived");
}

// Source: scheduler.rs:2579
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

// Source: scheduler.rs:2625
/// Inside a live bounded window, a concurrent stated reset keeps the probe deadline
/// unless it is earlier; with the setting off Go's merge applies.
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
    // Setting off: Go keeps the later deadline.
    let go = Policy {
        max_trusted_cooldown: Duration::ZERO,
        ..Policy::default()
    };
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(H)), &go, start);
    let at = start + secs(30 * MIN);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(45 * MIN)), &go, at);
    assert_eq!(s.wait(&c, "m", start), Some(secs(75 * MIN)));
}

// Source: scheduler.rs:2660
/// The first pick after a bounded window reserves the probe: the window keeps
/// cooling until the probe's answer, and is never waited for by retries.
#[test]
fn one_probe_per_ended_window() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    for (scope, key) in [(FailureScope::Model, "m"), (FailureScope::Credential, "")] {
        let mut s = State::default();
        s.record(&c, "m", &hinted(scope, secs(6 * 24 * H)), &p, start);
        let near = start + secs(H) - secs(5);
        assert!(
            !s.retry_eligible(&c, "m", near),
            "{scope:?}: a bounded window is not waited for"
        );
        let end = start + secs(H);
        assert_eq!(s.wait(&c, "m", end), None, "{scope:?}: the probe is due");
        s.reserve_probe(&c, "m", end);
        assert_eq!(s.wait(&c, "m", end), Some(PROBE_HOLD), "{scope:?}: reserved");
        assert!(s.quota_cooling(&c, "m", end), "{scope:?}");
        assert!(!s.retry_eligible(&c, "m", end), "{scope:?}");
        // An unrelated model of the same credential waits too when the window is the
        // credential's.
        assert_eq!(s.wait(&c, "other", end).is_some(), key.is_empty(), "{scope:?}");
        // The probe's 429 opens the next window; its success would clear all.
        s.record(&c, "m", &hinted(scope, secs(5 * 24 * H)), &p, end + secs(2));
        assert_eq!(s.wait(&c, "m", end + secs(2)), Some(secs(2 * H)), "{scope:?}");
        assert_eq!(entry(&s, &c, key).trust.probe, None);
        // A cancelled probe frees the window at once; a lost one after PROBE_HOLD.
        let next = end + secs(2) + secs(2 * H);
        s.reserve_probe(&c, "m", next);
        s.record(&c, "m", &Outcome::Cancelled, &p, next + secs(1));
        assert_eq!(s.wait(&c, "m", next + secs(1)), None, "{scope:?}");
        s.reserve_probe(&c, "m", next + secs(1));
        assert_eq!(s.wait(&c, "m", next + secs(1) + PROBE_HOLD), None, "{scope:?}");
    }
    // Only bounded windows reserve: an ended Go backoff does not.
    let mut s = State::default();
    s.record(&c, "m", &unhinted(FailureScope::Model), &p, start);
    s.reserve_probe(&c, "m", start + secs(2));
    assert_eq!(s.wait(&c, "m", start + secs(2)), None);
}

// Source: scheduler.rs:2703
/// A credential-wide window escalates the model keys too; when the credential
/// recovers through a success on another model, they forget the count.
#[test]
fn a_success_on_another_model_clears_the_escalation() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let days = secs(6 * 24 * H);
    let mut s = State::default();
    s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
    assert_eq!(entry(&s, &c, "a").trust.window, Some(0));
    let end = start + secs(H);
    s.record(&c, "b", &Outcome::Success, &p, end);
    s.record(&c, "a", &hinted(FailureScope::Model, days), &p, end);
    assert_eq!(s.wait(&c, "a", end), Some(secs(H)), "the first bound again");
}

// Source: scheduler.rs:2722
/// A probe the upstream accepted (a stream started) ends the window's question at
/// once: the next pick goes through while the stream runs, and a later hinted 429
/// still doubles. A credential-wide window's copies on model keys are disarmed too;
/// a newer live window is left alone.
#[test]
fn an_accepted_probe_frees_the_account_and_keeps_the_count() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    let end = start + secs(H);
    // Model scope.
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
    s.reserve_probe(&c, "m", end);
    assert!(s.wait(&c, "m", end).is_some(), "reserved");
    s.accept_probe(&c, "m", end);
    assert_eq!(s.wait(&c, "m", end), None, "the next pick goes through");
    s.reserve_probe(&c, "m", end + secs(1));
    assert_eq!(s.wait(&c, "m", end + secs(1)), None, "no second reservation");
    let later = end + secs(60);
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, later);
    assert_eq!(s.wait(&c, "m", later), Some(secs(2 * H)), "the count survived");
    // A live window (another model's newer one) is untouched.
    s.accept_probe(&c, "m", later + secs(1));
    assert!(entry(&s, &c, "m").trust.bounded);
    // Credential scope: B's accepted probe disarms A's copy as well.
    let mut s = State::default();
    s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
    s.reserve_probe(&c, "b", end);
    s.accept_probe(&c, "b", end);
    assert_eq!(s.wait(&c, "b", end), None);
    s.reserve_probe(&c, "a", end);
    assert_eq!(s.wait(&c, "a", end), None, "A's copy does not reserve again");
    assert_eq!(entry(&s, &c, "a").trust.window, Some(0), "count kept");
}

// Source: scheduler.rs:2759
/// The credential's probe answers its window and the window's copies on model keys,
/// not a model's own window that ended unprobed before it: that model still gets a
/// probe of its own, after a streamed probe and after a plain success alike, and the
/// credential probe's later success leaves that model's newer probe state alone.
#[test]
fn a_credential_probe_leaves_a_models_own_ended_window() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    for streamed in [true, false] {
        let mut s = State::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
        let opened = start + secs(H) + secs(MIN);
        s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, opened);
        let end = opened + secs(H);
        s.reserve_probe(&c, "b", end);
        if streamed {
            s.accept_probe(&c, "b", end);
        } else {
            s.record(&c, "b", &Outcome::Success, &p, end);
        }
        s.reserve_probe(&c, "a", end);
        assert_eq!(s.wait(&c, "a", end), None, "streamed {streamed}: A's copy is answered");
        s.reserve_probe(&c, "m", end);
        assert_eq!(
            s.wait(&c, "m", end),
            Some(PROBE_HOLD),
            "streamed {streamed}: m reserves its own probe"
        );
    }
    // The credential's stream started, then m's probe was taken over by a later one
    // that was accepted too. The credential stream's success comes from an older
    // lease: it leaves m's accepted window alone, so the superseded m probe's late
    // 429 is still ignored and the later probe's success frees m.
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
    let opened = start + secs(H) + secs(MIN);
    s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, opened);
    let end = opened + secs(H);
    let credential_probe = s.reserve_probe(&c, "b", end);
    s.accept_probe_picked(&c, "b", credential_probe, end);
    let first = s.reserve_probe(&c, "m", end);
    let lapsed = end + PROBE_HOLD + secs(1);
    let second = s.reserve_probe(&c, "m", lapsed);
    assert!(credential_probe != first && first != second, "real generations");
    s.accept_probe_picked(&c, "m", second, lapsed);
    let done = lapsed + secs(1);
    s.record_picked(&c, "b", &Outcome::Success, &p, credential_probe, done);
    s.record_picked(&c, "m", &hinted(FailureScope::Model, days), &p, first, done);
    assert_eq!(s.wait(&c, "m", done), None, "no window from the superseded probe");
    s.record_picked(&c, "m", &Outcome::Success, &p, second, done + secs(1));
    assert!(
        !s.cooldowns.contains_key(&(c.id.clone(), "m".to_owned())),
        "m recovered"
    );
}

// Source: scheduler.rs:2816
/// A probe whose hold lapsed was taken over by a later probe: its late 429 neither
/// opens the next window nor touches the later probe's reservation, also once the
/// later probe was accepted, so the later probe's success frees the account.
#[test]
fn a_superseded_probes_429_leaves_the_window_to_the_current_probe() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    for scope in [FailureScope::Model, FailureScope::Credential] {
        // The second probe is still unanswered, or already accepted (its stream's
        // first event arrived) when the first one's 429 comes back.
        for accepted in [false, true] {
            let mut s = State::default();
            s.record(&c, "m", &hinted(scope, days), &p, start);
            let end = start + secs(H);
            let first = s.reserve_probe(&c, "m", end);
            let lapsed = end + PROBE_HOLD + secs(1);
            let second = s.reserve_probe(&c, "m", lapsed);
            if accepted {
                s.accept_probe_picked(&c, "m", second, lapsed);
            }
            let late = lapsed + secs(1);
            s.record_picked(&c, "m", &hinted(scope, days - secs(H)), &p, first, late);
            assert_eq!(
                s.wait(&c, "m", late),
                (!accepted).then(|| PROBE_HOLD - secs(1)),
                "{scope:?}, accepted {accepted}: still the second probe's"
            );
            s.record_picked(&c, "m", &Outcome::Success, &p, second, late + secs(1));
            assert_eq!(
                s.wait(&c, "m", late + secs(1)),
                None,
                "{scope:?}, accepted {accepted}: recovered"
            );
        }
    }
}

// Source: scheduler.rs:2855
/// A credential-wide window that its probe's 429 renews carries its copies on model
/// keys along, ended ones included: when the next probe recovers the account, no copy
/// is left to ask for a probe of its own or to keep the count.
#[test]
fn a_renewed_credential_window_carries_its_ended_copies() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    for streamed in [true, false] {
        let mut s = State::default();
        s.record(&c, "a", &hinted(FailureScope::Credential, days), &p, start);
        let first_end = start + secs(H);
        s.reserve_probe(&c, "b", first_end);
        let renewed = first_end + secs(1);
        s.record(&c, "b", &hinted(FailureScope::Credential, days - secs(H)), &p, renewed);
        let second_end = renewed + secs(2 * H);
        s.reserve_probe(&c, "c", second_end);
        if streamed {
            s.accept_probe(&c, "c", second_end);
        } else {
            s.record(&c, "c", &Outcome::Success, &p, second_end);
        }
        s.reserve_probe(&c, "a", second_end);
        assert_eq!(s.wait(&c, "a", second_end), None, "streamed {streamed}: no probe for A");
        if !streamed {
            s.record(&c, "a", &hinted(FailureScope::Model, days), &p, second_end);
            assert_eq!(s.wait(&c, "a", second_end), Some(secs(H)), "the count is cleared");
        }
    }
}

// Source: scheduler.rs:2887
/// A lease picked outside selection (the credits fallback) on a credential whose
/// ended window has a probe in flight neither frees that probe nor ends the window,
/// whatever its outcome; nor does it answer a window opened after it.
#[test]
fn outside_selection_leases_answer_no_bounded_window() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, start);
    let ended = start + secs(H);
    let probe = s.reserve_probe(&c, "m", ended);
    let credits = s.outside_selection_generation();
    for outcome in [Outcome::Cancelled, Outcome::Success] {
        s.record_picked(&c, "m", &outcome, &p, credits, ended);
        assert!(s.wait(&c, "m", ended).is_some(), "the reserved probe holds the window");
    }
    s.accept_probe_picked(&c, "m", credits, ended);
    assert!(s.wait(&c, "m", ended).is_some(), "a credits stream accepts nothing");
    s.record_picked(&c, "m", &Outcome::Success, &p, probe, ended);
    assert_eq!(s.wait(&c, "m", ended), None, "the probe's own success ends it");
    // A window opened after the credits lease was picked is newer than it too.
    let credits = s.outside_selection_generation();
    let later = ended + secs(MIN);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, later);
    let reopened = later + secs(H);
    s.reserve_probe(&c, "m", reopened);
    s.record_picked(&c, "m", &Outcome::Cancelled, &p, credits, reopened);
    assert!(s.wait(&c, "m", reopened).is_some(), "the later probe still holds");
}

// Source: scheduler.rs:2917
/// Generations compare in serial-number order: a window opened just after the counter
/// wraps is newer than a lease picked just before, and older than one picked after.
#[test]
fn generations_compare_across_the_wrap() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let mut s = State {
        generation: u32::MAX,
        ..State::default()
    };
    let before = s.reserve_probe(&c, "m", start);
    assert_eq!(before, u32::MAX);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, start);
    assert_eq!(entry(&s, &c, "m").trust.generation, 0, "wrapped");
    let at = start + secs(MIN);
    s.record_picked(&c, "m", &Outcome::Success, &p, before, at);
    assert_eq!(s.wait(&c, "m", at), Some(secs(H - MIN)), "an older success leaves it");
    s.record_picked(&c, "m", &Outcome::Success, &p, 0, at);
    assert_eq!(s.wait(&c, "m", at), None, "a newer success ends it");
}

// Source: scheduler.rs:2939
/// An earlier credential-wide reset moves up the model keys that inherited the
/// window; an independent longer cooldown stands.
#[test]
fn an_earlier_credential_reset_shortens_inherited_model_windows() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let mut s = State::default();
    let support = ExecError::local(400, FailureScope::Model, "model is not supported");
    s.record(&c, "support", &Outcome::Failure(support), &p, start);
    s.record(&c, "sibling", &unhinted(FailureScope::Model), &p, start);
    s.record(&c, "a", &hinted(FailureScope::Credential, secs(6 * 24 * H)), &p, start);
    let at = start + secs(MIN);
    s.record(&c, "a", &hinted(FailureScope::Credential, secs(30 * MIN)), &p, at);
    for model in ["a", "sibling", "unrelated"] {
        assert_eq!(s.wait(&c, model, start), Some(secs(31 * MIN)), "{model}");
    }
    assert_eq!(s.wait(&c, "support", start), Some(secs(12 * H)));
}

// Source: scheduler.rs:2961
/// A model's own bounded window that a credential-wide window covers keeps its own
/// probe time: an earlier credential reset moves the credential's probe up, never
/// the model's before its own bound, whether the credential's 429 came from another
/// model or from that one.
#[test]
fn an_earlier_credential_reset_never_moves_a_models_own_probe_earlier() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    let own_end = start + secs(H);
    for failing in ["a", "m"] {
        let mut s = State::default();
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
        let opened = start + secs(30 * MIN);
        s.record(&c, failing, &hinted(FailureScope::Credential, days), &p, opened);
        let at = opened + secs(MIN);
        s.record(&c, failing, &hinted(FailureScope::Credential, secs(10 * MIN)), &p, at);
        let moved = at + secs(10 * MIN);
        assert_eq!(
            s.wait(&c, "other", moved),
            None,
            "{failing}: the credential's probe is due"
        );
        assert_eq!(
            s.wait(&c, "m", moved),
            Some(own_end - moved),
            "{failing}: m waits for its own bound"
        );
    }
}

// Source: scheduler.rs:2994
/// A model's own cooldown of another cause (a 401's 30 minutes) under a bounded
/// credential window keeps its own deadline, as Go keeps the later one: an earlier
/// credential reset brings the credential's probe forward, never the model back
/// before its own deadline, whether the credential's 429 came from another model or
/// from that one.
#[test]
fn an_earlier_credential_reset_never_shortens_a_models_own_cooldown() {
    let c = cred("a");
    let p = Policy::default();
    let start = Instant::now();
    let unauthorized = Outcome::Failure(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    for failing in ["a", "m"] {
        let mut s = State::default();
        s.record(&c, "m", &unauthorized, &p, start);
        assert_eq!(s.wait(&c, "m", start), Some(secs(30 * MIN)));
        let opened = start + secs(MIN);
        s.record(
            &c,
            failing,
            &hinted(FailureScope::Credential, secs(6 * 24 * H)),
            &p,
            opened,
        );
        let at = start + secs(2 * MIN);
        s.record(&c, failing, &hinted(FailureScope::Credential, secs(MIN)), &p, at);
        let moved = start + secs(3 * MIN);
        assert_eq!(
            s.wait(&c, "other", moved),
            None,
            "{failing}: the credential's probe is due"
        );
        assert_eq!(
            s.wait(&c, "m", moved),
            Some(secs(27 * MIN)),
            "{failing}: m keeps its own 30 minutes"
        );
    }
}

// Source: scheduler.rs:3030
/// Provenance follows the winning deadline: the failing model's own longer bounded
/// window keeps its flag and stated reset through a credential-wide merge.
#[test]
fn the_own_key_keeps_its_window_through_a_credential_merge() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    let start = Instant::now();
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, start);
    s.record(
        &c,
        "m",
        &hinted(FailureScope::Model, days - secs(H)),
        &p,
        start + secs(H),
    );
    let own_end = start + secs(3 * H);
    let at = start + secs(H) + secs(MIN);
    s.record(&c, "m", &hinted(FailureScope::Credential, days), &p, at);
    let own = entry(&s, &c, "m");
    assert_eq!(own.deadline, own_end);
    assert!(own.trust.bounded && own.trust.stated == Some(start + days));
    s.reserve_probe(&c, "m", own_end);
    assert!(
        entry(&s, &c, "m").trust.probe.is_some(),
        "it reserves a probe at its end"
    );
}

// Source: scheduler.rs:3060
/// A restore into a scheduler that already holds a later deadline keeps that
/// entry's provenance and classification, merging the counts.
#[test]
fn a_restore_keeps_the_winner_trust() {
    use super::records::{Quota, Record};
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let days = secs(6 * 24 * H);
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    let live = entry(&s, &c, "m").trust;
    let shorter = Record {
        auth_id: "a".into(),
        model: "m".into(),
        next_retry_after: Some(wall + secs(10 * MIN)),
        quota: Quota {
            exceeded: true,
            reason: "quota".into(),
            next_recover_at: Some(wall + secs(10 * MIN)),
            trust_windows: Some(3),
            ..Default::default()
        },
        ..Default::default()
    };
    assert!(s.restore(&c, &shorter, true, secs(H), now, wall));
    let merged = entry(&s, &c, "m");
    assert_eq!(merged.deadline, now + secs(H));
    assert!(merged.trust.bounded && merged.trust.stated == live.stated);
    assert_eq!(merged.trust.window, Some(2), "counts merge");
    assert_eq!(merged.trust.generation, live.generation, "the live window's generation");
}

// Source: scheduler.rs:3094
/// Go 35af74f9 (conductor_issue6643_test.go): a success dispatched before a live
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
    // Go `mergeModelState` keeps the live watermark through a restore; a cooldown
    // restored after a restart has none, and any success clears it.
    let mut s = State::default();
    let stale = s.dispatch();
    let failed = s.dispatch();
    s.record_dispatched_t(&c, "m", &quota(), &p, g, failed, now);
    let saved = s.records(&c, "claude", now, wall);
    assert!(s.restore(&c, &saved[0], true, Duration::ZERO, now, wall));
    s.record_dispatched_t(&c, "m", &Outcome::Success, &p, g, stale, now);
    assert!(s.cooling(&c, "m", now), "the restore kept the watermark");
    let mut restarted = State::default();
    assert!(restarted.restore(&c, &saved[0], true, Duration::ZERO, now, wall));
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

// Source: scheduler.rs:3172
/// A restore while serving (`save-cooldown-status` turned on) that reinstalls a
/// bounded window gives it a fresh generation: a stream picked before the window
/// opened still cannot end it.
#[test]
fn a_restore_while_serving_keeps_the_window_newer_than_older_leases() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut s = State::default();
    let stream = s.reserve_probe(&c, "m", now);
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, now);
    let saved = s.records(&c, "claude", now, wall);
    assert!(s.restore(&c, &saved[0], true, secs(H), now, wall));
    assert!(entry(&s, &c, "m").trust.bounded);
    let at = now + secs(MIN);
    s.record_picked(&c, "m", &Outcome::Success, &p, stream, at);
    assert_eq!(s.wait(&c, "m", at), Some(secs(H - MIN)), "the window stands");
}

// Source: scheduler.rs:3190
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
    assert_eq!(saved.quota.trust_windows, Some(1));
    assert_eq!(saved.reason, "quota");
}

// Source: scheduler.rs:3210
/// A Cloudflare challenge from a request already in flight inside a live bounded
/// window leaves the window as it is but still raises Go's level, as Go does.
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

// Source: scheduler.rs:3229
/// Stored records: the probe time is the retry, the stated reset Go's recovery time,
/// and the count is its own field. Restores never escalate, and Go's records get
/// the first bound whatever their backoff level.
#[test]
fn restored_quota_resets_are_bounded_too() {
    use super::records::{Quota, Record};
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let cap = secs(H);
    let days = secs(6 * 24 * H);
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
    let saved = s.records(&c, "claude", now, wall);
    assert_eq!(saved[0].next_retry_after, Some(wall + secs(H)));
    assert_eq!(saved[0].quota.next_recover_at, Some(wall + days));
    assert_eq!(
        (saved[0].quota.trust_windows, saved[0].quota.backoff_level),
        (Some(1), 0)
    );
    // Our own record restores as it was: one hour, the same window.
    let mut back = State::default();
    assert!(back.restore(&c, &saved[0], true, cap, now, wall));
    assert_eq!(back.wait(&c, "m", now), Some(secs(H)));
    assert_eq!(back.records(&c, "claude", now, wall), saved);
    let record_at = |retry: Duration, trust_windows, backoff_level| Record {
        auth_id: "a".into(),
        model: "m".into(),
        next_retry_after: Some(wall + retry),
        quota: Quota {
            exceeded: true,
            reason: "quota".into(),
            next_recover_at: Some(wall + days),
            backoff_level,
            trust_windows,
            ..Default::default()
        },
        ..Default::default()
    };
    // Go's record with backoff level 2: the first bound; the level stays Go's.
    let mut s = State::default();
    assert!(s.restore(&c, &record_at(days, None, 2), true, cap, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(secs(H)));
    assert_eq!(entry(&s, &c, "m").level, 2);
    // Our record in its third window (4 h, count 2): restored as it is, and the
    // count survives, so the next cut window is 8 h.
    let mut s = State::default();
    assert!(s.restore(&c, &record_at(secs(4 * H), Some(3), 0), true, cap, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(secs(4 * H)));
    let trust = entry(&s, &c, "m").trust;
    assert!(trust.bounded && trust.window == Some(2));
    assert_eq!(trust.stated, Some(now + days));
    let later = now + secs(4 * H);
    s.record(&c, "m", &hinted(FailureScope::Model, days - secs(4 * H)), &p, later);
    assert_eq!(s.wait(&c, "m", later), Some(secs(8 * H)));
    // A reset trusted as stated restores as it was, unbounded, keeping the count.
    let ninety = secs(90 * MIN);
    let trusted = Record {
        quota: Quota {
            next_recover_at: Some(wall + ninety),
            ..record_at(ninety, Some(1), 0).quota
        },
        ..record_at(ninety, Some(1), 0)
    };
    let mut s = State::default();
    assert!(s.restore(&c, &trusted, true, cap, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(ninety));
    let back = &s.records(&c, "claude", now, wall)[0];
    assert_eq!(
        (
            back.next_retry_after,
            back.quota.next_recover_at,
            back.quota.trust_windows
        ),
        (trusted.next_retry_after, trusted.quota.next_recover_at, Some(1))
    );
    assert!(!entry(&s, &c, "m").trust.bounded);
    // An absurd saved count is clamped, not overflowed.
    let mut s = State::default();
    assert!(s.restore(&c, &record_at(secs(H), Some(u32::MAX), 0), true, cap, now, wall));
    assert_eq!(entry(&s, &c, "m").trust.window, Some(MAX_TRUST_WINDOW));
    // Setting off: Go's six days.
    let mut s = State::default();
    assert!(s.restore(&c, &record_at(days, Some(3), 0), true, Duration::ZERO, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(days));
}

// Source: scheduler.rs:3316
/// A longer cooldown of another cause that a credential-wide quota marked as quota
/// (model B's 12 h model-support cooldown during a six-day 429 on model A) keeps its
/// own deadline through a save and a restore: it is cooker's record, not Go's.
#[test]
fn a_marked_sibling_restores_its_own_deadline() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut s = State::default();
    let support = ExecError::local(400, FailureScope::Model, "model is not supported");
    s.record(&c, "b", &Outcome::Failure(support), &p, now);
    assert_eq!(s.wait(&c, "b", now), Some(secs(12 * H)), "Go's model-support cooldown");
    s.record(&c, "a", &hinted(FailureScope::Credential, secs(6 * 24 * H)), &p, now);
    let records = s.records(&c, "claude", now, wall);
    let b = records.iter().find(|r| r.model == "b").unwrap();
    assert!(b.quota.exceeded && b.quota.trust_windows.is_some(), "{b:?}");
    let mut back = State::default();
    for r in &records {
        back.restore(&c, r, true, secs(H), now, wall);
    }
    assert_eq!(back.wait(&c, "b", now), Some(secs(12 * H)));
    assert!(!entry(&back, &c, "b").trust.bounded, "not cut, so not a bounded window");
}

// Source: scheduler.rs:3341
/// A credential-wide window does not lower a model's own count: a model already in
/// its fourth window (8 h) keeps it when a credential-wide 1 h window outlasts its
/// own, so its next cut window is 16 h, not 2 h. Both the sibling and the failing
/// model's own key.
#[test]
fn credential_wide_windows_keep_the_larger_model_count() {
    let c = cred("a");
    let p = Policy::default();
    let days = secs(6 * 24 * H);
    for failing in ["other", "m"] {
        let mut now = Instant::now();
        let mut s = State::default();
        for window in [1, 2, 4, 8] {
            s.record(&c, "m", &hinted(FailureScope::Model, days), &p, now);
            assert_eq!(s.wait(&c, "m", now), Some(secs(window * H)));
            if window < 8 {
                now += secs(window * H);
            }
        }
        // Ten minutes before m's 8 h window ends, a credential-wide hint whose 1 h
        // window outlasts it.
        let late = now + secs(8 * H) - secs(10 * MIN);
        s.record(&c, failing, &hinted(FailureScope::Credential, days), &p, late);
        assert_eq!(entry(&s, &c, "m").trust.window, Some(3), "{failing}: count kept");
        let end = late + secs(H);
        s.record(&c, "m", &hinted(FailureScope::Model, days), &p, end);
        assert_eq!(s.wait(&c, "m", end), Some(secs(16 * H)), "{failing}");
    }
}

// Source: scheduler.rs:3369
/// Go's level climbs under Cloudflare challenges too, even inside a live window; a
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

// Source: scheduler.rs:3386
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

// New: 546ca49d has no direct test of canonical_model; the values follow its body.
#[test]
fn canonical_model_drops_only_a_terminal_thinking_suffix() {
    assert_eq!(canonical_model(" m(high) "), "m");
    assert_eq!(canonical_model("m (8192)"), "m");
    assert_eq!(canonical_model("team/m(high)"), "team/m");
    assert_eq!(canonical_model("(high)"), "(high)");
    assert_eq!(canonical_model("m(a)(b)"), "m(a)");
    assert_eq!(canonical_model("m(high)x"), "m(high)x");
    assert_eq!(canonical_model("m"), "m");
}

// New (slice 2, §6.3): the single-lock acquire transaction and `Strategy::Random`.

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
    up.reject_tokens("a", "old");
    assert_eq!(up.ready(&[&T("old"), &T("new")], now), [false, true]);
    assert_eq!(up.acquire(Choice::Sticky { member: &T("old") }, now), None);
    assert!(up.acquire(Choice::Sticky { member: &T("new") }, now).is_some());
}

/// §6.4 items 65 and 68 at the ck-quota seam: availability and the probe follow each
/// member's own model key, never the route.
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

/// §6.4 item 56: the first acquire after a bounded window ends reserves its probe, on the
/// fresh path as on the sticky one (old runtime/state.rs:2476-2477 for every pick).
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

/// The first loop of 3752 at the transition seam: a forced cooldown (a matched
/// `*-and-cooldown` rule) cools despite the account's `disable_cooling`, with the
/// status's own duration (old `disabled = cooling_disabled && !force_cooldown`, :1454).
/// The classifier and credential half of 3752 moves to ck-provider.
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

// New (L2f fix): a result applies the rules of its own request's configuration (old
// `Lease::policy` passed to `record_dispatched`), whatever was installed since; the
// installed rules are only for restoring saved cooldowns.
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
