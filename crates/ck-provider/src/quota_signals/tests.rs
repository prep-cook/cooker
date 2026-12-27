//! Quota signal tests.

use super::*;
use ck_quota::upstream::{Choice, CoolingRules, Member, Strategy, Upstream};
use std::time::Instant;

// The old test credential, `Ranks` closure and `pick_ranked`, rebuilt over ck-quota's
// public seam: `Upstream::acquire(Choice::Fresh)` with each member's windows snapshot.
// Old `pick_ranked` neither re-checked availability nor reserved a probe; with no
// cooldown recorded in these tests both are no-ops, so the picks are the same.
struct Cred {
    id: String,
    snapshot: Windows,
}

impl Member for Cred {
    fn id(&self) -> &str {
        &self.id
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
        &self.snapshot
    }
    fn tokens(&self) -> &str {
        ""
    }
}

fn cred(id: &str) -> Cred {
    Cred {
        id: id.to_owned(),
        snapshot: Windows::default(),
    }
}

struct Selection;
fn selection(_model: &str) -> Selection {
    Selection
}
struct Policy;
fn soonest() -> Policy {
    Policy
}
fn tag<'a>(creds: &[&'a Cred]) -> Vec<&'a Cred> {
    creds.to_vec()
}

struct Picker(Upstream);
impl Default for Picker {
    fn default() -> Self {
        Self(Upstream::new(CoolingRules::default(), fastrand::Rng::with_seed(0)))
    }
}
impl Picker {
    fn pick_ranked<'a>(
        &mut self,
        candidates: &[&'a Cred],
        _selection: &Selection,
        _policy: &Policy,
        ranks: &dyn Fn(&Cred) -> Windows,
        now: Instant,
    ) -> Option<&'a Cred> {
        let ranked: Vec<Cred> = candidates
            .iter()
            .map(|c| Cred {
                id: c.id.clone(),
                snapshot: ranks(c),
            })
            .collect();
        let tier: Vec<&dyn Member> = ranked.iter().map(|c| c as &dyn Member).collect();
        let providers = ["claude".to_owned()];
        let got = self.0.acquire(
            Choice::Fresh {
                tier: &tier,
                strategy: Strategy::SoonestReset,
                providers: &providers,
                route: "m",
            },
            now,
        )?;
        Some(candidates[got.index])
    }
}

const DAY: u64 = 24 * 3600;

fn epoch(t: SystemTime) -> String {
    t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs().to_string()
}

/// Claude's measured headers observed at `now`: the 7-day reset `weekly` seconds
/// later and the 5-hour window's status and reset.
fn claude(now: SystemTime, weekly: u64, five_hour: &str, five_hour_reset: SystemTime) -> Windows {
    claude_at(now, now, weekly, five_hour, five_hour_reset)
}

/// [`claude`] observed at `observed` and read at `now`.
fn claude_at(
    observed: SystemTime,
    now: SystemTime,
    weekly: u64,
    five_hour: &str,
    five_hour_reset: SystemTime,
) -> Windows {
    let signals: std::collections::BTreeMap<String, String> = [
        ("Anthropic-Ratelimit-Unified-7d-Status", "allowed".to_owned()),
        ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.40".to_owned()),
        (
            "Anthropic-Ratelimit-Unified-7d-Reset",
            epoch(observed + Duration::from_secs(weekly)),
        ),
        ("Anthropic-Ratelimit-Unified-5h-Status", five_hour.to_owned()),
        ("Anthropic-Ratelimit-Unified-5h-Reset", epoch(five_hour_reset)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    super::observed("claude", &signals, observed, now)
}

fn signals(pairs: &[(&str, String)]) -> std::collections::BTreeMap<String, String> {
    pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()
}

#[test]
fn windows_read_claude_and_codex_signals() {
    let now = SystemTime::now();
    let map = |pairs: &[(&str, String)]| -> std::collections::BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()
    };
    // A weekly reset already behind is unknown, not "soonest".
    let stale = map(&[(
        "Anthropic-Ratelimit-Unified-7d-Reset",
        epoch(now - Duration::from_secs(60)),
    )]);
    let w = super::observed("claude", &stale, now, now);
    assert_eq!(
        (
            w.weekly_reset,
            w.rolled_over.map(|r| (r.window, epoch(r.at))),
            w.exhausted
        ),
        (
            None,
            Some((WindowId::Claude7d, epoch(now - Duration::from_secs(60)))),
            false
        )
    );
    // Utilization 1.0 exhausts the 5-hour window until its reset.
    let full = map(&[
        ("Anthropic-Ratelimit-Unified-5h-Utilization", "1.0".into()),
        (
            "Anthropic-Ratelimit-Unified-5h-Reset",
            epoch(now + Duration::from_secs(600)),
        ),
    ]);
    assert!(super::observed("claude", &full, now, now).exhausted);
    assert!(!super::observed("claude", &full, now, now + Duration::from_secs(601)).exhausted);
    // Codex: the longer window is weekly whichever header carries it; reset-after
    // counts from the observation.
    let observed = now - Duration::from_secs(100);
    let codex = map(&[
        ("X-Codex-Primary-Used-Percent", "100".into()),
        ("X-Codex-Primary-Window-Minutes", "300".into()),
        ("X-Codex-Primary-Reset-After-Seconds", "3600".into()),
        ("X-Codex-Secondary-Used-Percent", "40".into()),
        ("X-Codex-Secondary-Window-Minutes", "10080".into()),
        ("X-Codex-Secondary-Reset-At", epoch(now + Duration::from_secs(2 * DAY))),
    ]);
    let w = super::observed("codex", &codex, observed, now);
    assert!(w.exhausted, "the 5-hour primary is used up");
    assert_eq!(
        w.weekly_reset.map(epoch),
        Some(epoch(now + Duration::from_secs(2 * DAY)))
    );
    assert!(!super::observed("codex", &codex, observed, observed + Duration::from_secs(3601)).exhausted);
    let weekly_primary = map(&[
        ("X-Codex-Primary-Used-Percent", "51".into()),
        ("X-Codex-Primary-Window-Minutes", "10080".into()),
        ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(3 * DAY))),
    ]);
    let w = super::observed("codex", &weekly_primary, now, now);
    assert_eq!(
        (w.weekly_reset.map(epoch), w.exhausted),
        (Some(epoch(now + Duration::from_secs(3 * DAY))), false)
    );
    let reached = map(&[("X-Codex-Limit-Reached", "True".into())]);
    assert!(super::observed("codex", &reached, now, now).exhausted);
    // Another provider's headers mean nothing here.
    let w = super::observed("gemini", &codex, now, now);
    assert_eq!((w.weekly_reset, w.exhausted), (None, false));
}

/// An oversized finite window length neither panics nor holds a used-up window
/// past the missing-length policy (five hours).
#[test]
fn windows_survive_unrepresentable_window_lengths() {
    let now = SystemTime::now();
    for (used, exhausted) in [("0", false), ("100", true)] {
        let huge = signals(&[
            ("X-Codex-Primary-Used-Percent", used.into()),
            ("X-Codex-Primary-Window-Minutes", "1e308".into()),
        ]);
        assert_eq!(
            super::observed("codex", &huge, now, now).exhausted,
            exhausted,
            "{used}%"
        );
        let later = now + Duration::from_secs(5 * 3600 + 1);
        assert!(
            !super::observed("codex", &huge, now, later).exhausted,
            "{used}% after five hours"
        );
    }
    // Long but representable lengths still count.
    let long = signals(&[
        ("X-Codex-Primary-Used-Percent", "100".into()),
        ("X-Codex-Primary-Window-Minutes", "1e9".into()),
    ]);
    assert!(super::observed("codex", &long, now, now + Duration::from_secs(DAY)).exhausted);
}

/// `X-Codex-Limit-Reached` ends with the used-up window's own reset; the
/// five-hour fallback applies only when no window reports a reset.
#[test]
fn codex_limit_reached_expires_with_the_window_reset() {
    let now = SystemTime::now();
    let flagged = signals(&[
        ("X-Codex-Limit-Reached", "true".into()),
        ("X-Codex-Primary-Used-Percent", "100".into()),
        ("X-Codex-Primary-Window-Minutes", "300".into()),
        ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(60))),
    ]);
    assert!(super::observed("codex", &flagged, now, now).exhausted);
    assert!(!super::observed("codex", &flagged, now, now + Duration::from_secs(61)).exhausted);
    // No window used up: the flag holds until the soonest reported reset.
    let below = signals(&[
        ("X-Codex-Limit-Reached", "true".into()),
        ("X-Codex-Primary-Used-Percent", "40".into()),
        ("X-Codex-Primary-Reset-At", epoch(now + Duration::from_secs(600))),
    ]);
    assert!(super::observed("codex", &below, now, now + Duration::from_secs(599)).exhausted);
    assert!(!super::observed("codex", &below, now, now + Duration::from_secs(601)).exhausted);
    // No reset anywhere: five hours.
    let bare = signals(&[("X-Codex-Limit-Reached", "true".into())]);
    assert!(super::observed("codex", &bare, now, now + Duration::from_secs(5 * 3600 - 1)).exhausted);
    assert!(!super::observed("codex", &bare, now, now + Duration::from_secs(5 * 3600 + 1)).exhausted);
}

/// Codex usage, reset and length are parsed independently, so a window whose
/// usage is missing still reports its reset.
#[test]
fn codex_windows_parse_usage_reset_and_length_independently() {
    let now = SystemTime::now();
    let weekly = now + Duration::from_secs(3 * DAY);
    let no_usage = signals(&[
        ("X-Codex-Secondary-Window-Minutes", "10080".into()),
        ("X-Codex-Secondary-Reset-At", epoch(weekly)),
    ]);
    let w = super::observed("codex", &no_usage, now, now);
    assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), false));
    // Reset only, no usage or length: secondary is weekly.
    let reset_only = signals(&[("X-Codex-Secondary-Reset-After-Seconds", "7200".into())]);
    let w = super::observed("codex", &reset_only, now, now);
    assert_eq!(w.weekly_reset.map(epoch), Some(epoch(now + Duration::from_secs(7200))));
}

/// Both Codex windows, the primary the longer one: the primary is weekly.
#[test]
fn codex_primary_longer_than_secondary_is_the_weekly_window() {
    let now = SystemTime::now();
    let weekly = now + Duration::from_secs(3 * DAY);
    let both = signals(&[
        ("X-Codex-Primary-Used-Percent", "51".into()),
        ("X-Codex-Primary-Window-Minutes", "10080".into()),
        ("X-Codex-Primary-Reset-At", epoch(weekly)),
        ("X-Codex-Secondary-Used-Percent", "100".into()),
        ("X-Codex-Secondary-Window-Minutes", "300".into()),
        ("X-Codex-Secondary-Reset-After-Seconds", "3600".into()),
    ]);
    let w = super::observed("codex", &both, now, now);
    assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), true));
    let w = super::observed("codex", &both, now, now + Duration::from_secs(3601));
    assert_eq!((w.weekly_reset.map(epoch), w.exhausted), (Some(epoch(weekly)), false));
}

/// An account answering with quota signals but no weekly reset is probed once;
/// each new answer (a newer observation) must not re-arm the probe, or it would take
/// every request ahead of an account with a known reset.
#[test]
fn soonest_reset_answers_without_a_reset_do_not_re_arm_the_probe() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let policy = soonest();
    let mut s = Picker::default();
    let now = Instant::now();
    let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
    let mut picks = Vec::new();
    for i in 0..5u64 {
        // `a` has answered `i` times, each time with a fresh 5-hour status only.
        let a_seen = (i > 0).then(|| {
            let seen = wall + Duration::from_secs(i);
            super::observed(
                "claude",
                &signals(&[("Anthropic-Ratelimit-Unified-5h-Status", "allowed".into())]),
                seen,
                seen,
            )
        });
        let ranks = |x: &Cred| {
            if x.id == "a" {
                a_seen.unwrap_or_default()
            } else {
                b_known
            }
        };
        picks.push(
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &policy, &ranks, now)
                .unwrap()
                .id
                .clone(),
        );
    }
    assert_eq!(picks, ["a", "b", "b", "b", "b"]);
}

/// The probe is reserved when picked: one that fails before any header arrives (no
/// new observation) is spent, so the next picks go to the known reset.
#[test]
fn soonest_reset_a_probe_that_fails_before_headers_is_spent() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
    let ranks = |x: &Cred| if x.id == "a" { Windows::default() } else { b_known };
    let mut s = Picker::default();
    let now = Instant::now();
    let mut pick = || {
        s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
            .unwrap()
            .id
            .clone()
    };
    assert_eq!(pick(), "a", "the probe");
    assert_eq!([pick(), pick()], ["b", "b"]);
}

/// A known reset that passes rolls the window over and re-arms exactly one probe.
#[test]
fn soonest_reset_re_arms_only_on_a_rollover() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
    let a_reset = wall + Duration::from_secs(60);
    // `a` reported a weekly reset in 60 s; read 61 s later it has rolled over.
    let a_rolled = |seen: SystemTime| {
        super::observed(
            "claude",
            &signals(&[("Anthropic-Ratelimit-Unified-7d-Reset", epoch(a_reset))]),
            seen,
            wall + Duration::from_secs(61),
        )
    };
    let mut s = Picker::default();
    let now = Instant::now();
    let mut picks = Vec::new();
    for i in 0..3u64 {
        let a_now = a_rolled(wall + Duration::from_secs(i));
        let ranks = |x: &Cred| if x.id == "a" { a_now } else { b_known };
        picks.push(
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone(),
        );
    }
    assert_eq!(picks, ["a", "b", "b"], "one probe per rollover");
    // The next weekly rollover re-arms it once more.
    let next = a_reset + Duration::from_secs(7 * DAY);
    let later = super::observed(
        "claude",
        &signals(&[("Anthropic-Ratelimit-Unified-7d-Reset", epoch(next))]),
        wall,
        next + Duration::from_secs(1),
    );
    let ranks = |x: &Cred| if x.id == "a" { later } else { b_known };
    let mut pick = || {
        s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
            .unwrap()
            .id
            .clone()
    };
    assert_eq!([pick(), pick()], ["a", "b"]);
}

/// Codex answers with `Reset-After-Seconds: 0` and no `Reset-At`: the reset is the
/// observation time itself, which must not count as a new rollover on every answer.
#[test]
fn soonest_reset_zero_relative_resets_do_not_re_arm_the_probe() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
    let zero = signals(&[
        ("X-Codex-Secondary-Used-Percent", "0".into()),
        ("X-Codex-Secondary-Window-Minutes", "10080".into()),
        ("X-Codex-Secondary-Reset-After-Seconds", "0".into()),
    ]);
    let mut s = Picker::default();
    let now = Instant::now();
    let mut picks = Vec::new();
    for i in 0..4u64 {
        // `a` has answered `i` times, each identical answer observed a second later
        // and read a second after that.
        let a_now = (i > 0).then(|| {
            let seen = wall + Duration::from_secs(2 * i);
            super::observed("codex", &zero, seen, seen + Duration::from_secs(1))
        });
        let ranks = |x: &Cred| {
            if x.id == "a" {
                a_now.unwrap_or_default()
            } else {
                b_known
            }
        };
        picks.push(
            s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
                .unwrap()
                .id
                .clone(),
        );
    }
    assert_eq!(picks, ["a", "b", "b", "b"]);
    // The zero delay still ends a used-up window now.
    let used_up = signals(&[
        ("X-Codex-Primary-Used-Percent", "100".into()),
        ("X-Codex-Primary-Reset-After-Seconds", "0".into()),
    ]);
    assert!(!super::observed("codex", &used_up, wall, wall).exhausted);
}

/// Relative resets read around a boundary differ by rounding; rollovers less than
/// half a window apart are the same one, so they never re-arm the probe twice.
#[test]
fn soonest_reset_rollovers_within_half_a_window_are_one_rollover() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let b_known = claude(wall, 2 * DAY, "allowed", wall + Duration::from_secs(3600));
    // `a` reports its weekly reset `after` seconds from an observation at `seen`.
    let codex = |seen: SystemTime, after: u64, read: SystemTime| {
        super::observed(
            "codex",
            &signals(&[
                ("X-Codex-Secondary-Window-Minutes", "10080".into()),
                ("X-Codex-Secondary-Reset-After-Seconds", after.to_string()),
            ]),
            seen,
            read,
        )
    };
    let mut s = Picker::default();
    let now = Instant::now();
    let mut pick = |a_now: Windows| {
        let ranks = |x: &Cred| if x.id == "a" { a_now } else { b_known };
        s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
            .unwrap()
            .id
            .clone()
    };
    let boundary = wall + Duration::from_secs(600);
    // Reset reached: probed once.
    assert_eq!(pick(codex(wall, 600, boundary + Duration::from_secs(1))), "a");
    // Lagging answers keep reporting one second left, each from a later observation.
    for i in 1..4u64 {
        let seen = boundary + Duration::from_secs(i);
        assert_eq!(pick(codex(seen, 1, seen + Duration::from_secs(2))), "b", "answer {i}");
    }
    // A week later the window really rolls over again: one more probe.
    let next = boundary + Duration::from_secs(7 * DAY);
    assert_eq!(
        pick(codex(next - Duration::from_secs(5), 5, next + Duration::from_secs(1))),
        "a"
    );
    assert_eq!(
        pick(codex(next - Duration::from_secs(5), 5, next + Duration::from_secs(1))),
        "b"
    );
}

/// The oracle's sequence: a probe made for one window's rollover must not suppress a
/// later rollover of another window.
#[test]
fn soonest_reset_probe_markers_are_kept_per_window() {
    let wall = SystemTime::now();
    let (a, b) = (cred("a"), cred("b"));
    let b_known = claude(wall, 5 * DAY, "allowed", wall + Duration::from_secs(3600));
    let r = wall + Duration::from_secs(600);
    let after = |t: SystemTime, secs: u64| t + Duration::from_secs(secs);
    // 1. Only `Secondary-Reset-At: R` and no lengths: secondary is taken as weekly.
    let partial = signals(&[("X-Codex-Secondary-Reset-At", epoch(r))]);
    // 2. The probe's answer is complete: the weekly window is primary, resetting at
    //    R + 1 day; secondary is the 5-hour window.
    let complete = signals(&[
        ("X-Codex-Primary-Used-Percent", "10".into()),
        ("X-Codex-Primary-Window-Minutes", "10080".into()),
        ("X-Codex-Primary-Reset-At", epoch(after(r, DAY))),
        ("X-Codex-Secondary-Used-Percent", "10".into()),
        ("X-Codex-Secondary-Window-Minutes", "300".into()),
        ("X-Codex-Secondary-Reset-At", epoch(after(r, 5 * 3600))),
    ]);
    let mut s = Picker::default();
    let now = Instant::now();
    let mut pick = |a_now: Windows| {
        let ranks = |x: &Cred| if x.id == "a" { a_now } else { b_known };
        s.pick_ranked(&tag(&[&a, &b]), &selection("m"), &soonest(), &ranks, now)
            .unwrap()
            .id
            .clone()
    };
    // Just after R, `a`'s secondary rolled over: its probe.
    let w = super::observed("codex", &partial, wall, after(r, 1));
    assert_eq!(w.rolled_over.map(|r| r.window), Some(WindowId::CodexSecondary));
    assert_eq!(pick(w), "a");
    // The answer reports primary resetting in a day, sooner than `b`: `a` keeps it.
    assert_eq!(pick(super::observed("codex", &complete, after(r, 1), after(r, 2))), "a");
    // 3. Just after R + 1 day, primary rolls over: one probe, not suppressed by the
    //    secondary's marker R (R + 1 day is within half of primary's week of R).
    let w = super::observed("codex", &complete, after(r, 1), after(r, DAY + 1));
    assert_eq!(w.rolled_over.map(|r| r.window), Some(WindowId::CodexPrimary));
    assert_eq!(pick(w), "a");
    assert_eq!(pick(w), "b", "probed for that rollover");
}

/// What [`left`] reads at `now`, with the resets in seconds from then.
fn left_at(provider: &str, pairs: &[(&str, String)], observed: SystemTime, now: SystemTime) -> Vec<(u64, u8, u64)> {
    let epoch = now.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
    left(provider, &signals(pairs), observed, now)
        .into_iter()
        .map(|w| {
            (
                w.seconds,
                w.percent.round() as u8,
                w.resets_at.timestamp() as u64 - epoch,
            )
        })
        .collect()
}

#[test]
fn what_is_left_is_read_from_the_windows_that_still_run() {
    let now = SystemTime::now();
    let at = |secs: u64| epoch(now + Duration::from_secs(secs));
    let claude = [
        ("Anthropic-Ratelimit-Unified-5h-Utilization", "0.38".to_owned()),
        ("Anthropic-Ratelimit-Unified-5h-Reset", at(600)),
        ("Anthropic-Ratelimit-Unified-7d-Utilization", "0.97".to_owned()),
        ("Anthropic-Ratelimit-Unified-7d-Status", "rejected".to_owned()),
        ("Anthropic-Ratelimit-Unified-7d-Reset", at(DAY)),
        // A model's own window.
        ("Anthropic-Ratelimit-Unified-7d_oi-Utilization", "0.10".to_owned()),
        ("Anthropic-Ratelimit-Unified-7d_oi-Reset", at(DAY)),
    ];
    let week: (u64, u8, u64) = (7 * DAY, 0, DAY);
    assert_eq!(left_at("claude", &claude, now, now), [week, (18_000, 62, 600)]);
    let later = now + Duration::from_secs(601);
    assert_eq!(left_at("claude", &claude, now, later), [(7 * DAY, 0, DAY - 601)]);
    // No usage, and no reset.
    assert!(left_at("claude", &claude[1..2], now, now).is_empty());
    assert!(left_at("claude", &claude[..1], now, now).is_empty());

    let codex = [
        ("X-Codex-Primary-Used-Percent", "25".to_owned()),
        ("X-Codex-Primary-Window-Minutes", "300".to_owned()),
        ("X-Codex-Primary-Reset-After-Seconds", "600".to_owned()),
        ("X-Codex-Secondary-Used-Percent", "104".to_owned()),
        ("X-Codex-Secondary-Window-Minutes", "10080".to_owned()),
        ("X-Codex-Secondary-Reset-At", at(DAY)),
        ("X-Codex-Code-Review-Primary-Used-Percent", "50".to_owned()),
    ];
    let observed = now - Duration::from_secs(100);
    assert_eq!(left_at("codex", &codex, observed, now), [week, (18_000, 75, 500)]);
    assert!(left_at("codex", &codex[..1], observed, now).is_empty());

    let reset = chrono::DateTime::<chrono::Utc>::from(now + Duration::from_secs(600));
    let devin = [
        ("daily_quota_remaining_percent", "40%".to_owned()),
        ("daily_quota_reset_at", reset.to_rfc3339()),
        ("weekly_quota_remaining_percent", "0%".to_owned()),
    ];
    assert_eq!(left_at("devin", &devin, now, now), [(DAY, 40, 600)]);
    assert!(left_at("gemini", &codex, observed, now).is_empty());
}
