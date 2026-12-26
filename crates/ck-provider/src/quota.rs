//! Anthropic shared-window vs model/entitlement rejection (helps/claude_ratelimit.go).

use ck_config::gostr::GoStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::exec::{ExecError, FailureScope};
use http::HeaderMap;

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .trim()
        .to_owned()
}
fn status(headers: &HeaderMap, window: &str) -> String {
    header(headers, &format!("anthropic-ratelimit-unified-{window}status")).to_ascii_lowercase()
}
fn allowed(status: &str) -> bool {
    matches!(status, "allowed" | "allowed_warning")
}
fn healthy(headers: &HeaderMap, window: &str) -> bool {
    header(headers, &format!("anthropic-ratelimit-unified-{window}-utilization"))
        .parse::<f64>()
        .is_ok_and(|n| n.is_finite() && (0.0..1.0).contains(&n))
}
fn overage_claim(headers: &HeaderMap) -> bool {
    header(headers, "anthropic-ratelimit-unified-representative-claim")
        .to_ascii_lowercase()
        .contains("overage")
}
fn overage_only(headers: &HeaderMap) -> bool {
    let five = status(headers, "5h-");
    let seven = status(headers, "7d-");
    if five == "rejected" || seven == "rejected" {
        return false;
    }
    let overage = status(headers, "7d_oi-") == "rejected"
        || status(headers, "overage-") == "rejected"
        || !header(headers, "anthropic-ratelimit-unified-overage-disabled-reason").is_empty()
        || overage_claim(headers);
    if !overage {
        return false;
    }
    if (allowed(&five) && allowed(&seven))
        || (allowed(&seven)
            && five.is_empty()
            && (healthy(headers, "5h")
                // Fable's weekly rejection may carry no 5h header at all.
                || status(headers, "7d_oi-") == "rejected"
                    && status(headers, "") == "rejected"
                    && !headers.contains_key("anthropic-ratelimit-unified-5h-utilization")))
        || (allowed(&five) && seven.is_empty() && healthy(headers, "7d"))
    {
        return true;
    }
    // v8.0.27 (8080967): Anthropic omits both shared-window statuses when it did not
    // evaluate them; only a rejected overage claim relies on that absence.
    let absent_or_healthy = |window: &str| {
        header(headers, &format!("anthropic-ratelimit-unified-{window}-utilization")).is_empty()
            || healthy(headers, window)
    };
    status(headers, "") == "rejected"
        && five.is_empty()
        && seven.is_empty()
        && overage_claim(headers)
        && absent_or_healthy("5h")
        && absent_or_healthy("7d")
}
/// `ClaudeHeadersIndicateUnifiedRateLimitRejection`.
pub(crate) fn shared_rejection(headers: &HeaderMap) -> bool {
    status(headers, "5h-") == "rejected"
        || status(headers, "7d-") == "rejected"
        || (status(headers, "") == "rejected" && !overage_only(headers))
}

/// `classifyClaudeUpstreamErrorWithCooling`. With `model_level_cooling` a shared-window
/// rejection cools only the model, like any other 429.
pub(crate) fn classify(mut error: ExecError, model_level_cooling: bool) -> ExecError {
    if (400..600).contains(&error.status) {
        error.retry_after = rate_limit_reset_for_error(&error.headers, &error.body);
    }
    if error.status == 429 {
        let value: serde_json::Value = serde_json::from_slice(&error.body).unwrap_or_default();
        let message = value["error"]["message"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| String::from_utf8_lossy(&error.body).into_owned())
            .go_lower();
        error.scope = if !model_level_cooling && shared_rejection(&error.headers) {
            FailureScope::Credential
        } else if message.contains("fast request rejected")
            || (message.contains("fast")
                && (message.contains("usage credits") || message.contains("credits are required")))
        {
            FailureScope::Request
        } else {
            FailureScope::Model
        };
    }
    error
}

/// `ParseClaudeRateLimitResetForError` now, with Go's 1–30 s fuzz.
pub(crate) fn rate_limit_reset_for_error(headers: &HeaderMap, body: &[u8]) -> Option<Duration> {
    reset_for_error(headers, body, SystemTime::now(), fuzz())
}

/// [`reset`] with one exception: an explicit per-minute rate-limit error carries no
/// quota window, so an unclassified unified reset must not stretch its short
/// `Retry-After` into an hours-long cooldown. It applies only when the body is exactly
/// one per-minute message, no status header declares a quota window, and `Retry-After`
/// is one value inside the deadline filter's range.
pub(crate) fn reset_for_error(headers: &HeaderMap, body: &[u8], now: SystemTime, fuzz: Duration) -> Option<Duration> {
    let declares_window = QUOTA_STATUS.iter().any(|name| {
        headers
            .get_all(*name)
            .iter()
            .any(|v| !v.as_bytes().trim_ascii().is_empty())
    });
    let mut values = headers.get_all("retry-after").iter();
    let single = match (values.next(), values.next()) {
        (Some(value), None) => value.to_str().ok(),
        _ => None,
    };
    let short = single
        .and_then(|raw| retry_after(raw, now))
        .and_then(|t| t.duration_since(now).ok())
        .is_some_and(|d| !d.is_zero() && d <= MAX_WINDOW);
    if declares_window || !short || !per_minute_body(body) {
        return reset(headers, now, fuzz);
    }
    // Only the unclassified unified reset can stretch the cooldown here: each window's
    // own reset counts only when that window is rejected.
    let mut headers = headers.clone();
    headers.remove("anthropic-ratelimit-unified-reset");
    reset(&headers, now, fuzz)
}

/// `claudeQuotaStatusHeaders`: a non-empty value declares a quota window.
const QUOTA_STATUS: [&str; 5] = [
    "anthropic-ratelimit-unified-status",
    "anthropic-ratelimit-unified-5h-status",
    "anthropic-ratelimit-unified-7d-status",
    "anthropic-ratelimit-unified-7d_oi-status",
    "anthropic-ratelimit-unified-overage-status",
];

/// `claudeBodyIsExplicitPerMinuteRateLimit`: the body decodes as Go's
/// `{"error":{"type","message"}}` envelope with type `rate_limit_error` and exactly one
/// of the per-minute messages (case and surrounding whitespace aside).
fn per_minute_body(body: &[u8]) -> bool {
    const MESSAGES: [&str; 3] = [
        "this request would exceed the requests per minute rate limit. please try again later.",
        "this request would exceed the input tokens per minute rate limit. please try again later.",
        "this request would exceed the output tokens per minute rate limit. please try again later.",
    ];
    let Ok(serde_json::Value::Object(root)) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    // encoding/json decodes every key that folds to a field name in order, merging
    // nested objects; null leaves a field unchanged and any other type fails the decode.
    // serde_json keeps only the last of two byte-identical keys, so `"error":{..},
    // "error":null` reads as null where Go keeps the object.
    let (mut kind, mut message) = ("", "");
    for error in go_fields(&root, "error") {
        let serde_json::Value::Object(error) = error else {
            if error.is_null() {
                continue;
            }
            return false;
        };
        for (slot, name) in [(&mut kind, "type"), (&mut message, "message")] {
            for value in go_fields(error, name) {
                match value {
                    serde_json::Value::String(s) => *slot = s,
                    serde_json::Value::Null => {}
                    _ => return false,
                }
            }
        }
    }
    kind == "rate_limit_error" && MESSAGES.contains(&message.trim().go_lower().as_str())
}

/// The values encoding/json decodes into the struct field `name`, in key order: keys
/// equal to it under Go's case folding (ASCII case, plus U+017F for `s` and U+212A for
/// `k`).
fn go_fields<'a>(
    object: &'a serde_json::Map<String, serde_json::Value>,
    name: &'a str,
) -> impl Iterator<Item = &'a serde_json::Value> + 'a {
    let fold = |c: char| match c {
        '\u{17F}' => 's',
        '\u{212A}' => 'k',
        c => c.to_ascii_lowercase(),
    };
    object
        .iter()
        .filter(move |(key, _)| key.chars().map(fold).eq(name.chars()))
        .map(|(_, v)| v)
}

fn fuzz() -> Duration {
    // Rejection sampling avoids modulo bias, matching crypto/rand.Int(30).
    loop {
        let mut byte = [0];
        if getrandom::fill(&mut byte).is_err() {
            return Duration::from_secs(1);
        }
        if byte[0] < 240 {
            return Duration::from_secs(u64::from(byte[0] % 30) + 1);
        }
    }
}

/// `maxClaudeRateLimitWindow` (v8.0.27, 8080967): the longest quota window, 7 days,
/// plus an hour of clock skew. A later reset is a billing boundary, not a rate limit.
pub(crate) const MAX_WINDOW: Duration = Duration::from_secs(7 * 24 * 3600 + 3600);

/// `claudeUnifiedResetIsOverageBillingBoundary`: with an overage claim, a unified reset
/// equal to the overage reset is the billing period's end.
fn overage_billing_boundary(headers: &HeaderMap, unified_reset: &str) -> bool {
    overage_claim(headers)
        && timestamp(unified_reset).is_some_and(|unified| {
            timestamp(&header(headers, "anthropic-ratelimit-unified-overage-reset")) == Some(unified)
        })
}

pub(crate) fn reset(headers: &HeaderMap, now: SystemTime, fuzz: Duration) -> Option<Duration> {
    let overage = overage_only(headers);
    let five = status(headers, "5h-");
    let seven = status(headers, "7d-");
    let oi = status(headers, "7d_oi-");
    let unified = status(headers, "");
    let mut deadlines = Vec::new();
    if !overage && let Some(deadline) = retry_after(&header(headers, "retry-after"), now) {
        deadlines.push(deadline);
    }
    for (window, rejected) in [
        ("5h-", five == "rejected"),
        ("7d-", seven == "rejected"),
        ("7d_oi-", oi == "rejected" && !overage),
        (
            "",
            !overage
                && (unified == "rejected"
                    || five == "rejected"
                    || seven == "rejected"
                    || oi == "rejected"
                    || (unified.is_empty() && !allowed(&five) && !allowed(&seven))),
        ),
    ] {
        let raw = header(headers, &format!("anthropic-ratelimit-unified-{window}reset"));
        if rejected
            && !(window.is_empty() && overage_billing_boundary(headers, &raw))
            && let Some(deadline) = timestamp(&raw)
        {
            deadlines.push(deadline);
        }
    }
    deadlines
        .into_iter()
        .filter_map(|t| t.duration_since(now).ok())
        .filter(|d| !d.is_zero() && *d <= MAX_WINDOW)
        .max()
        .and_then(|d| d.checked_add(fuzz))
}

pub(crate) fn retry_after(raw: &str, now: SystemTime) -> Option<SystemTime> {
    if let Ok(seconds) = raw.trim().parse::<f64>()
        && seconds.is_finite()
        && seconds > 0.0
    {
        return Duration::try_from_secs_f64(seconds)
            .ok()
            .and_then(|d| now.checked_add(d));
    }
    timestamp_date(raw)
}
fn timestamp(raw: &str) -> Option<SystemTime> {
    if let Ok(seconds) = raw.trim().parse::<f64>()
        && seconds.is_finite()
        && seconds > 0.0
    {
        return Duration::try_from_secs_f64(seconds)
            .ok()
            .and_then(|d| UNIX_EPOCH.checked_add(d));
    }
    timestamp_date(raw)
}
fn timestamp_date(raw: &str) -> Option<SystemTime> {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(SystemTime::from)
        .or_else(|| httpdate::parse_http_date(raw.trim()).ok())
}

/// Go `collectQuotaSignals("claude", headers)`: `Retry-After` and every
/// `Anthropic-Ratelimit-Unified-*` header under its canonical name with its last value,
/// trimmed; empty, oversized (over 512 bytes) and control-character values are dropped.
/// Both kinds rank first, so at most 64 are kept in name order.
pub fn claude_signals(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
    const MAX_SIGNALS: usize = 64;
    const MAX_VALUE: usize = 512;
    let mut signals = std::collections::BTreeMap::new();
    for name in headers.keys() {
        let lower = name.as_str();
        if lower != "retry-after" && !lower.starts_with("anthropic-ratelimit-unified-") {
            continue;
        }
        let Some(value) = headers.get_all(name).iter().next_back() else {
            continue;
        };
        let value = String::from_utf8_lossy(value.as_bytes());
        let value = value.trim();
        if value.is_empty() || value.len() > MAX_VALUE || value.chars().any(|c| c < '\u{20}' || c == '\u{7f}') {
            continue;
        }
        signals.insert(crate::proxy::canonical_header(lower), value.to_owned());
    }
    signals.into_iter().take(MAX_SIGNALS).collect()
}

/// The latest passive quota snapshots per Claude credential and per model (Go
/// `QuotaState.ObserveResponseHeadersForProvider` for provider `claude` on `Auth.Quota`
/// and the result model's `ModelState.Quota`): each upstream Messages response that
/// carries a signal replaces both snapshots; one without leaves them untouched. The
/// store is Codex's; only the header rules differ.
// ponytail: snapshots stay until the process restarts, one per Claude credential ever
// used; Go drops them with the auth. Add a retain pass if credential churn ever matters.
#[derive(Default)]
pub struct Observations(crate::codex_quota::QuotaSignals);

impl Observations {
    /// The credential's snapshot only.
    pub fn observe(&self, credential_id: &str, headers: &HeaderMap) {
        self.observe_model(credential_id, "", headers);
    }

    /// The credential's and `model`'s snapshots (keyed by the model without its
    /// thinking suffix).
    pub fn observe_model(&self, credential_id: &str, model: &str, headers: &HeaderMap) {
        self.observe_at(credential_id, model, headers, SystemTime::now());
    }

    fn observe_at(&self, credential_id: &str, model: &str, headers: &HeaderMap, observed_at: SystemTime) {
        self.0
            .record(credential_id, model, claude_signals(headers), observed_at);
    }

    pub fn snapshot(&self, credential_id: &str) -> Option<crate::codex_quota::Snapshot> {
        self.0.snapshot(credential_id)
    }

    /// The latest snapshot per model (Go `model_quotas`), empty when none was observed.
    pub fn model_snapshots(
        &self,
        credential_id: &str,
    ) -> std::collections::BTreeMap<String, crate::codex_quota::Snapshot> {
        self.0.model_snapshots(credential_id)
    }
}

#[cfg(test)]
mod tests;
