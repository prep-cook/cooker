//! Credential-wide windows beside a model's own.

use super::*;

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
