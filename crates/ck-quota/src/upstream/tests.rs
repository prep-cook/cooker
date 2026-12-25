// A credential is a test `Member` that derefs to its id, `Outcome`/`ExecError`/`Policy` are test
// stand-ins, and an outcome becomes `Observed` through `go_classify`, the classifier's non-JSON
// subset.

use super::cooldown::{Cooldown, MAX_TRUST_WINDOW, PROBE_HOLD, Trust};
use super::state::State;
use super::*;
use std::time::{Duration, Instant, SystemTime};

/// Test stand-in for `ck_provider::exec::FailureScope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
enum FailureScope {
    Model,
    Credential,
    Request,
    Transport,
}

/// Test stand-in for `ck_provider::exec::ExecError` (the fields the cooldown tests set).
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

/// The classifier for the plain-text errors of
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
    // explicit_model_not_found needs JSON: false here.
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
    pub fn invalid_grant(status: u16, text: &str) -> bool {
        lower(text).contains("invalid_grant") && matches!(status, 0 | 400 | 401)
    }
    pub fn cloudflare(status: u16, text: &str) -> bool {
        let lower = lower(text.trim());
        status < 500
            && (lower.contains("challenge-platform")
                || lower.contains("cf-mitigated")
                || lower.contains("cloudflare challenge")
                || (lower.contains("just a moment") && lower.contains("cloudflare")))
    }
    // Non-JSON path (the Claude thread check needs "thread state").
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
    // Tests carry no headers: Request scope is explicit.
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
    // explicit_model_not_found needs JSON: false here.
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
    /// Old test-only `record`.
    fn record(&mut self, c: &str, model: &str, outcome: &Outcome, policy: &Policy, now: Instant) {
        self.record_picked(c, model, outcome, policy, self.generation, now);
    }

    /// Old test-only `record_picked`.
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

    /// Old test-only `pick` for one provider and no session: the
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

mod cooldown_windows;
mod picking;
mod probes;
mod restore;
mod siblings;
mod unauthorized;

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
