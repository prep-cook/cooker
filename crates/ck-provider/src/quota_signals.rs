//! Passive quota signals (Claude `anthropic-ratelimit-unified-*`, Codex `x-codex-*`) read
//! into ck-quota's `Windows` for `soonest-reset`. [`observed`] is a free function (a
//! foreign type takes no inherent impl); the window helpers live with it because
//! `reset_time` needs chrono, which ck-quota does not take.

use std::time::{Duration, SystemTime};

use ck_quota::upstream::{Rollover, WindowId, Windows};

/// How long a used-up window without a usable reset or length is assumed to hold.
const FALLBACK_WINDOW: Duration = Duration::from_secs(5 * 3600);

/// One usage window read from quota signals; each part may be missing.
#[derive(Debug, Clone, Copy)]
struct Window {
    id: WindowId,
    /// Percent used, when reported.
    used: Option<f64>,
    used_up: bool,
    reset: Option<SystemTime>,
    /// `reset` when it can identify a rollover (not synthesized from a zero delay).
    stated_reset: Option<SystemTime>,
    /// The window length, when one was reported and can be represented.
    length: Option<Duration>,
}

impl Window {
    /// Until when a used-up window holds: its reset, else its length (or five hours)
    /// after the observation. `None` when it is not used up.
    fn exhausted_until(&self, observed_at: SystemTime) -> Option<SystemTime> {
        if !self.used_up {
            return None;
        }
        self.reset.or_else(|| {
            self.length
                .and_then(|l| observed_at.checked_add(l))
                .or_else(|| observed_at.checked_add(FALLBACK_WINDOW))
        })
    }

    fn left(&self, now: SystemTime) -> Option<Left> {
        let percent = if self.used_up { 0.0 } else { 100.0 - self.used? };
        Left::new(self.length?, percent, self.reset?, now)
    }
}

/// What is left of a usage window that has not reset yet.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Left {
    /// The window's length.
    pub seconds: u64,
    pub percent: f64,
    pub resets_at: chrono::DateTime<chrono::Utc>,
}

impl Left {
    /// `None` once `reset` has passed: what was reported before it says nothing any more.
    fn new(length: Duration, percent: f64, reset: SystemTime, now: SystemTime) -> Option<Self> {
        let at = reset.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs();
        let resets_at = chrono::DateTime::from_timestamp(i64::try_from(at).ok()?, 0)?;
        (reset > now).then_some(Self {
            seconds: length.as_secs(),
            percent: percent.clamp(0.0, 100.0),
            resets_at,
        })
    }
}

/// A window length in minutes, when positive and representable as a deadline from
/// `observed_at`; otherwise the missing-length policy applies.
fn window_length(minutes: f64, observed_at: SystemTime) -> Option<Duration> {
    if !minutes.is_finite() || minutes <= 0.0 {
        return None;
    }
    let length = Duration::try_from_secs_f64(minutes * 60.0).ok()?;
    observed_at.checked_add(length).map(|_| length)
}

/// A reset signal: epoch seconds (fractions allowed) or an RFC 3339 time.
fn reset_time(raw: &str) -> Option<SystemTime> {
    let raw = raw.trim();
    if let Ok(seconds) = raw.parse::<f64>() {
        return (seconds.is_finite() && seconds > 0.0)
            .then(|| Duration::try_from_secs_f64(seconds).ok())
            .flatten()
            .and_then(|d| SystemTime::UNIX_EPOCH.checked_add(d));
    }
    chrono::DateTime::parse_from_rfc3339(raw).ok().map(SystemTime::from)
}

type Signals = std::collections::BTreeMap<String, String>;

fn signal<'a>(signals: &'a Signals, name: &str) -> Option<&'a str> {
    signals
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
}

fn number(signals: &Signals, name: &str) -> Option<f64> {
    signal(signals, name)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|n| n.is_finite())
}

/// Claude's weekly and five-hour windows.
fn claude_windows(signals: &Signals, observed_at: SystemTime) -> (Option<Window>, Option<Window>) {
    let window = |id: WindowId, label: &str, minutes: f64| {
        let get = |part: &str| signal(signals, &format!("anthropic-ratelimit-unified-{label}-{part}"));
        let utilization = number(signals, &format!("anthropic-ratelimit-unified-{label}-utilization"));
        Window {
            id,
            used: utilization.map(|u| u * 100.0),
            used_up: get("status").is_some_and(|s| s.eq_ignore_ascii_case("rejected"))
                || utilization.is_some_and(|u| u >= 1.0),
            reset: get("reset").and_then(reset_time),
            stated_reset: get("reset").and_then(reset_time),
            length: window_length(minutes, observed_at),
        }
    };
    (
        Some(window(WindowId::Claude7d, "7d", 7.0 * 24.0 * 60.0)),
        Some(window(WindowId::Claude5h, "5h", 300.0)),
    )
}

/// One Codex window. Usage, reset and length are read independently; a window exists when
/// any of them was reported.
fn codex_window(signals: &Signals, id: WindowId, label: &str, observed_at: SystemTime) -> Option<Window> {
    let p = format!("x-codex-{label}-");
    let used = number(signals, &format!("{p}used-percent"));
    let absolute = signal(signals, &format!("{p}reset-at")).and_then(reset_time);
    let after = number(signals, &format!("{p}reset-after-seconds")).filter(|s| *s >= 0.0);
    let relative = after.and_then(|a| observed_at.checked_add(Duration::try_from_secs_f64(a).ok()?));
    let reset = absolute.or(relative);
    // A zero delay still ends an exhausted window now, but its time is
    // just the observation's, so it names no rollover.
    let stated_reset = absolute.or(relative.filter(|_| after.is_some_and(|a| a > 0.0)));
    let length = number(signals, &format!("{p}window-minutes")).and_then(|m| window_length(m, observed_at));
    (used.is_some() || reset.is_some() || length.is_some()).then_some(Window {
        id,
        used,
        used_up: used.is_some_and(|u| u >= 100.0),
        reset,
        stated_reset,
        length,
    })
}

/// Codex's windows as (weekly, short).
fn codex_windows(signals: &Signals, observed_at: SystemTime) -> (Option<Window>, Option<Window>) {
    let day = Duration::from_secs(24 * 3600);
    match (
        codex_window(signals, WindowId::CodexPrimary, "primary", observed_at),
        codex_window(signals, WindowId::CodexSecondary, "secondary", observed_at),
    ) {
        // The longer window is the weekly one, whichever header carries it;
        // without lengths, secondary is weekly.
        (Some(p), Some(s)) if p.length.unwrap_or(Duration::ZERO) > s.length.unwrap_or(Duration::MAX) => {
            (Some(p), Some(s))
        }
        (Some(p), Some(s)) => (Some(s), Some(p)),
        (Some(p), None) if p.length.is_some_and(|l| l >= day) => (Some(p), None),
        (None, Some(s)) if s.length.is_none_or(|l| l >= day) => (Some(s), None),
        (only, None) | (None, only) => (None, only),
    }
}

/// Devin's status names what is left instead of what is used.
fn devin_left(signals: &Signals, now: SystemTime) -> Vec<Left> {
    let window = |label: &str, days: u64| {
        let percent = signal(signals, &format!("{label}_quota_remaining_percent"))?;
        let percent = percent.trim_end_matches('%').parse().ok()?;
        let reset = signal(signals, &format!("{label}_quota_reset_at")).and_then(reset_time)?;
        Left::new(Duration::from_secs(days * 24 * 3600), percent, reset, now)
    };
    [window("daily", 1), window("weekly", 7)]
        .into_iter()
        .flatten()
        .collect()
}

/// What a snapshot's `signals`, observed at `observed_at`, say is left of the windows of a
/// `provider` account. A window whose usage, length or reset is not stated, or whose reset has
/// passed, is left out. The windows of a single model have names of their own, not read here.
pub fn left(provider: &str, signals: &Signals, observed_at: SystemTime, now: SystemTime) -> Vec<Left> {
    let (long, short) = match provider {
        "claude" => claude_windows(signals, observed_at),
        "codex" => codex_windows(signals, observed_at),
        crate::devin::PROVIDER => return devin_left(signals, now),
        _ => return Vec::new(),
    };
    [long, short]
        .into_iter()
        .flatten()
        .filter_map(|window| window.left(now))
        .collect()
}

/// Reads a snapshot's `signals` (header name to value), observed at `observed_at`,
/// for `provider` (`claude` or `codex`; anything else knows nothing).
pub fn observed(provider: &str, signals: &Signals, observed_at: SystemTime, now: SystemTime) -> Windows {
    let codex = provider.trim().eq_ignore_ascii_case("codex");
    let (long, short) = match provider.trim().to_ascii_lowercase().as_str() {
        "claude" => claude_windows(signals, observed_at),
        "codex" => codex_windows(signals, observed_at),
        _ => (None, None),
    };
    let windows = [long, short];
    let until = windows
        .iter()
        .flatten()
        .filter_map(|w| w.exhausted_until(observed_at))
        .max();
    // `X-Codex-Limit-Reached` lasts as long as the used-up windows do; when none is
    // used up, until the soonest reset any window reports; with no reset at all,
    // five hours from the observation.
    let limit_reached =
        codex && signal(signals, "x-codex-limit-reached").is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let flag_until = limit_reached
        .then(|| {
            until
                .or_else(|| windows.iter().flatten().filter_map(|w| w.reset).min())
                .or_else(|| observed_at.checked_add(FALLBACK_WINDOW))
        })
        .flatten();
    let long_reset = long.and_then(|w| w.reset);
    Windows {
        weekly_reset: long_reset.filter(|r| *r > now),
        rolled_over: long.and_then(|w| {
            let at = w.stated_reset.filter(|r| *r <= now)?;
            Some(Rollover {
                window: w.id,
                at,
                gap: w.length.unwrap_or(FALLBACK_WINDOW) / 2,
            })
        }),
        exhausted: until.max(flag_until).is_some_and(|u| u > now),
    }
}

#[cfg(test)]
mod tests;
