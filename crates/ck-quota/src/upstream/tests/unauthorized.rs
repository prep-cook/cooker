//! A 401 beside a quota: kinds, clearing and recovery.

use super::*;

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
    assert!(s.restore(&c, &restored, Duration::ZERO, answered, wall));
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

/// Which cooldowns the SIWC recovery clears: model keys match a 401 or
/// "unauthorized" in the error, the credential-wide key only the status itself; other
/// causes and other credentials stay.
#[test]
fn clear_unauthorized_matches_per_key_kind() {
    let now = Instant::now();
    let cooldown = |status: u16, error: &str| Cooldown {
        deadline: now + Duration::from_secs(600),
        level: 0,
        status,
        forced: false,
        quota: false,
        model_unsupported: false,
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

/// A 401 on a model under a live quota leaves the quota block under it, and
/// the SIWC recovery keeps that block (with its quota reason) while it lasts: the
/// model is not freed early. A quota that ended before the recovery goes with the 401.
#[test]
fn a_401_over_a_live_quota_keeps_the_quota_through_recovery() {
    let c = cred("a");
    let start = Instant::now();
    let unauthorized = Outcome::Failure(ExecError::local(401, FailureScope::Credential, "unauthorized"));
    // An unbounded cooldown (the 401 replaces the entry) and a bounded window (the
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
