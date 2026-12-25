//! Cooldowns restored from records.

use super::*;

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

/// A stored quota record of credential `a`, model `m`, stating its reset `reset` ahead.
fn quota_record(
    wall: SystemTime,
    retry: Duration,
    reset: Duration,
    trust_windows: Option<u32>,
    backoff_level: u32,
) -> super::records::Record {
    use super::records::{Quota, Record};
    Record {
        auth_id: "a".into(),
        model: "m".into(),
        next_retry_after: Some(wall + retry),
        quota: Quota {
            exceeded: true,
            reason: "quota".into(),
            next_recover_at: Some(wall + reset),
            backoff_level,
            trust_windows,
            ..Default::default()
        },
        ..Default::default()
    }
}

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
    let record_at = |retry, trust_windows, backoff_level| quota_record(wall, retry, days, trust_windows, backoff_level);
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
