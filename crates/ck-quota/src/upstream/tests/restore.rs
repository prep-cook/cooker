//! Cooldowns restored from records.

use super::records::{Quota, Record};
use super::*;

/// A restore into a scheduler that already holds a later deadline keeps that
/// entry's provenance and classification, merging the counts.
#[test]
fn a_restore_keeps_the_winner_trust() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut s = State::default();
    s.record(&c, "m", &hinted(FailureScope::Model, secs(6 * 24 * H)), &p, now);
    let live = entry(&s, &c, "m").trust;
    let shorter = quota_record(wall, secs(10 * MIN), secs(10 * MIN), 3, 0);
    assert!(s.restore(&c, &shorter, secs(H), now, wall));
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
    assert!(s.restore(&c, &saved[0], secs(H), now, wall));
    assert!(entry(&s, &c, "m").trust.bounded);
    let at = now + secs(MIN);
    s.record_picked(&c, "m", &Outcome::Success, &p, stream, at);
    assert_eq!(s.wait(&c, "m", at), Some(secs(H - MIN)), "the window stands");
}

/// A stored quota record of credential `a`, model `m`, stating its reset `reset` ahead.
fn quota_record(wall: SystemTime, retry: Duration, reset: Duration, trust_windows: u32, backoff_level: u32) -> Record {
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
        },
        ..Default::default()
    }
}

/// Stored records: the probe time is the retry, the stated reset the recovery time,
/// and the count is its own field. Restores never escalate.
#[test]
fn restored_quota_resets_are_bounded_too() {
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
    assert_eq!((saved[0].quota.trust_windows, saved[0].quota.backoff_level), (1, 0));
    // The record restores as it was: one hour, the same window.
    let mut back = State::default();
    assert!(back.restore(&c, &saved[0], cap, now, wall));
    assert_eq!(back.wait(&c, "m", now), Some(secs(H)));
    assert_eq!(back.records(&c, "claude", now, wall), saved);
    // A record in its third window (4 h, count 2): restored as it is, and the count
    // survives beside the backoff level, so the next cut window is 8 h.
    let mut s = State::default();
    let third = quota_record(wall, secs(4 * H), days, 3, 2);
    assert!(s.restore(&c, &third, cap, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(secs(4 * H)));
    assert_eq!(entry(&s, &c, "m").level, 2);
    let trust = entry(&s, &c, "m").trust;
    assert!(trust.bounded && trust.window == Some(2));
    assert_eq!(trust.stated, Some(now + days));
    let later = now + secs(4 * H);
    s.record(&c, "m", &hinted(FailureScope::Model, days - secs(4 * H)), &p, later);
    assert_eq!(s.wait(&c, "m", later), Some(secs(8 * H)));
    // A reset trusted as stated restores as it was, unbounded, keeping the count.
    let ninety = secs(90 * MIN);
    let trusted = quota_record(wall, ninety, ninety, 1, 0);
    let mut s = State::default();
    assert!(s.restore(&c, &trusted, cap, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(ninety));
    let back = &s.records(&c, "claude", now, wall)[0];
    assert_eq!(
        (
            back.next_retry_after,
            back.quota.next_recover_at,
            back.quota.trust_windows
        ),
        (trusted.next_retry_after, trusted.quota.next_recover_at, 1)
    );
    assert!(!entry(&s, &c, "m").trust.bounded);
    // An absurd saved count is clamped, not overflowed.
    let mut s = State::default();
    assert!(s.restore(&c, &quota_record(wall, secs(H), days, u32::MAX, 0), cap, now, wall));
    assert_eq!(entry(&s, &c, "m").trust.window, Some(MAX_TRUST_WINDOW));
    // Setting off: the stated six days.
    let mut s = State::default();
    assert!(s.restore(&c, &third, Duration::ZERO, now, wall));
    assert_eq!(s.wait(&c, "m", now), Some(days));
}

/// A longer cooldown of another cause that a credential-wide quota marked as quota
/// (model B's 12 h model-support cooldown during a six-day 429 on model A) keeps its
/// own deadline through a save and a restore.
#[test]
fn a_marked_sibling_restores_its_own_deadline() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut s = State::default();
    let support = ExecError::local(400, FailureScope::Model, "model is not supported");
    s.record(&c, "b", &Outcome::Failure(support), &p, now);
    assert_eq!(s.wait(&c, "b", now), Some(secs(12 * H)), "the model-support cooldown");
    s.record(&c, "a", &hinted(FailureScope::Credential, secs(6 * 24 * H)), &p, now);
    let records = s.records(&c, "claude", now, wall);
    let b = records.iter().find(|r| r.model == "b").unwrap();
    assert!(b.quota.exceeded, "{b:?}");
    let mut back = State::default();
    for r in &records {
        back.restore(&c, r, secs(H), now, wall);
    }
    assert_eq!(back.wait(&c, "b", now), Some(secs(12 * H)));
    assert!(!entry(&back, &c, "b").trust.bounded, "not cut, so not a bounded window");
}

/// A 401 on a call without a model cools the whole credential, also after a restart that
/// restores a model's cooldown beside it.
#[test]
fn a_credential_wide_failure_restores_beside_a_model_cooldown() {
    let c = cred("a");
    let p = Policy::default();
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut s = State::default();
    let refused = ExecError::local(401, FailureScope::Credential, "status 401");
    s.record(&c, "", &Outcome::Failure(refused), &p, now);
    s.record(&c, "x", &hinted(FailureScope::Model, secs(10 * MIN)), &p, now);
    let records = s.records(&c, "claude", now, wall);
    assert_eq!(records.iter().map(|r| r.model.as_str()).collect::<Vec<_>>(), ["", "x"]);
    let mut back = State::default();
    for r in &records {
        assert!(back.restore(&c, r, secs(H), now, wall), "{r:?}");
    }
    for model in ["x", "another"] {
        assert_eq!(back.wait(&c, model, now), Some(secs(30 * MIN)), "{model}");
    }
}

#[test]
fn model_only_hold_keeps_its_reason_on_restore() {
    let c = cred("a");
    let (now, wall) = (Instant::now(), SystemTime::now());
    let mut state = State::default();
    let p = Policy::default();
    let decline = |message| Outcome::Failure(ExecError::local(404, FailureScope::Model, message));
    state.record(&c, "m", &decline("Not found"), &p, now);
    assert!(!state.held_for_only(&c, now, HoldReason::ModelNotFound));
    state.record(&c, "m", &decline("model not supported"), &p, now);
    assert!(state.held_for_only(&c, now, HoldReason::ModelNotFound));

    let saved = state.records(&c, "gemini", now, wall);
    state = State::default();
    assert!(state.restore(&c, &saved[0], secs(H), now, wall));
    assert!(state.held_for_only(&c, now, HoldReason::ModelNotFound));

    let deadline = now + secs(12 * H);
    assert!(!state.held_for_only(&c, deadline, HoldReason::ModelNotFound));
    let mut quota = quota_record(wall, secs(H), secs(6 * H), 1, 0);
    quota.model.clear();
    assert!(state.restore(&c, &quota, secs(H), now, wall));
    assert!(!state.held_for_only(&c, now, HoldReason::ModelNotFound));
    let probe = now + secs(H);
    assert!(state.held_for_only(&c, probe, HoldReason::ModelNotFound));
    state.reserve_probe(&c, "m", probe);
    assert!(!state.held_for_only(&c, probe, HoldReason::ModelNotFound));
    let later = probe + secs(60);
    assert!(state.held_for_only(&c, later, HoldReason::ModelNotFound));
    state.reject_tokens(&c, c.tokens(), "invalid_grant");
    assert!(!state.held_for_only(&c, later, HoldReason::ModelNotFound));
}
