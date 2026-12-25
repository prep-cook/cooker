//! The probe of an ended window.

use super::*;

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
