//! The Antigravity executor (internal/runtime/executor/antigravity_executor*.go).
//!
//! `antigravity` OAuth credentials call Google's Cloud Code `v1internal` API on the
//! daily endpoint (or the credential's `base_url`) over HTTP/1.1, wrapping Gemini
//! requests in the Antigravity envelope (`antigravity_request`). Gemini-family models
//! answer `generateContent`; Claude, Gemini 3 Pro and Gemini 3.1 Flash Image models are
//! always streamed and merged for non-stream clients. Responses compaction is served
//! locally from a summary turn (`antigravity_compaction`).
//!
//! Credential preparation (`antigravity_auth`) gives requests a project ID and an
//! access token valid for at least five more minutes, so the executor never refreshes
//! inline as Go's `ensureAccessToken` does.
//!
//! Gemini-family requests restore their thought signatures and native calls from the
//! reasoning replay ledger (`antigravity_replay`), and each finished answer updates it.
//! Registered credentials are probed for web-search models (`antigravity_models`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{ExecError, ExecRequest, ExecResponse, Operation, ResponseBody};
use crate::format::Format;
use crate::json as gj;
use crate::thinking::parse_suffix;
use crate::xlate::{RequestCtx, report_buffered_usage};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;
use http::HeaderMap;

use crate::antigravity_auth as auth;
use crate::antigravity_compaction as compaction;
use crate::antigravity_credits as credits;
use crate::antigravity_models as models;
use crate::antigravity_replay as replay;
use crate::antigravity_request as ag;
use crate::devin_wire::SensitiveWords;
use crate::gemini::{self, Output};
use crate::gemini_stream as sse;
use crate::payload_barrier::Barrier;
use crate::proxy::{self, GoClients, GoHeaders, Hooks, Proxy, Upstream};

mod compact_count;
mod execute;
mod stream;

pub const PROVIDER: &str = auth::PROVIDER;

/// `antigravityTransportCacheCapacity`: credential pools kept.
const POOL_CAPACITY: usize = 8192;
/// `antigravityDefaultIdleConnTimeout` and `antigravityMaxAllowedIdleConnTimeout`.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_IDLE_TIMEOUT: Duration = Duration::from_secs(210);
/// `antigravityDefaultMaxIdleConnsPerHost` and `antigravityMaxAllowedMaxIdleConnsPerHost`.
const DEFAULT_MAX_IDLE: usize = 2;
const MAX_MAX_IDLE: usize = 100;

/// `antigravityPoolSettings` from `oauth.providers.antigravity.connection-pool`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PoolSettings {
    /// The default: each connection closes after its response.
    Short,
    /// Per-credential keep-alive pools.
    Pooled {
        idle_timeout: Duration,
        max_idle_per_host: usize,
    },
}

/// `resolveAntigravityPoolSettings`: pooling only when `enabled: true`; a non-positive
/// timeout or a negative idle count falls back to short mode, larger values are capped.
pub(crate) fn pool_settings(cfg: &Config) -> PoolSettings {
    let pool = cfg
        .document
        .get("oauth")
        .and_then(|o| o.get("providers"))
        .and_then(|p| p.get("antigravity"))
        .and_then(|a| a.get("connection-pool"));
    let field = |key: &str| pool.and_then(|p| p.get(key));
    if field("enabled").and_then(serde_yaml_ng::Value::as_bool) != Some(true) {
        return PoolSettings::Short;
    }
    let mut idle_timeout = DEFAULT_IDLE_TIMEOUT;
    let raw = match field("idle-conn-timeout") {
        Some(serde_yaml_ng::Value::String(s)) => s.trim().to_owned(),
        Some(serde_yaml_ng::Value::Number(n)) => n.to_string(),
        Some(serde_yaml_ng::Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    };
    if !raw.is_empty() {
        match ck_config::parse_duration(&raw) {
            None => tracing::warn!(
                "antigravity executor: invalid idle-conn-timeout {raw:?}, using default {}",
                go_duration(DEFAULT_IDLE_TIMEOUT)
            ),
            Some(nanos) if nanos <= 0 => return PoolSettings::Short,
            Some(nanos) => idle_timeout = Duration::from_nanos(nanos as u64).min(MAX_IDLE_TIMEOUT),
        }
    }
    let mut max_idle_per_host = DEFAULT_MAX_IDLE;
    if let Some(value) = field("max-idle-conns-per-host").and_then(serde_yaml_ng::Value::as_i64) {
        if value < 0 {
            return PoolSettings::Short;
        }
        // Go treats 0 as DefaultMaxIdleConnsPerHost (2).
        max_idle_per_host = match value as usize {
            0 => DEFAULT_MAX_IDLE,
            n => n.min(MAX_MAX_IDLE),
        };
    }
    PoolSettings::Pooled {
        idle_timeout,
        max_idle_per_host,
    }
}

/// Executor-side state Go keeps process-wide.
pub struct AntigravityExecutor {
    hooks: Hooks,
    /// HTTP/1.1-only clients by effective proxy that keep no idle connections (Go's
    /// default short mode, where no connection outlives its request).
    clients: Arc<GoClients>,
    /// Pooled mode: one HTTP/1.1 pool per credential and settings, most recently used
    /// first, so OAuth identities never share a connection (`antigravityHTTP11Transport`).
    pools: Mutex<Vec<(String, PoolSettings, Arc<GoClients>)>>,
    /// Go's standard clients for grounding redirects (`NewProxyAwareHTTPClient`).
    plain: GoClients,
    /// Short quota cooldowns by `auth|model|sc` (`antigravityShortCooldownByAuth`).
    cooldowns: Mutex<HashMap<String, Instant>>,
    #[cfg(test)]
    cooldown_now: Option<Instant>,
    /// The sensitive-word matcher for the configured word list.
    matcher: Mutex<Option<(String, Option<Arc<SensitiveWords>>)>>,
    /// Capability probes of registered credentials (`asyncProbeAntigravityCapabilities`).
    probes: Arc<models::Probes>,
}

impl Default for AntigravityExecutor {
    fn default() -> Self {
        Self::with_hooks(Hooks::default())
    }
}

/// Go `time.Duration.String`.
fn go_duration(d: Duration) -> String {
    let nanos = d.as_nanos();
    let trim = |whole: u128, frac: u128, width: usize| {
        let frac = format!("{frac:0width$}");
        let frac = frac.trim_end_matches('0');
        if frac.is_empty() {
            whole.to_string()
        } else {
            format!("{whole}.{frac}")
        }
    };
    match nanos {
        0 => "0s".into(),
        n if n < 1_000 => format!("{n}ns"),
        n if n < 1_000_000 => format!("{}µs", trim(n / 1_000, n % 1_000, 3)),
        n if n < 1_000_000_000 => format!("{}ms", trim(n / 1_000_000, n % 1_000_000, 6)),
        n => {
            let secs = n / 1_000_000_000;
            let seconds = trim(secs % 60, n % 1_000_000_000, 9);
            match (secs / 3600, secs / 60 % 60) {
                (0, 0) => format!("{seconds}s"),
                (0, m) => format!("{m}m{seconds}s"),
                (h, m) => format!("{h}h{m}m{seconds}s"),
            }
        }
    }
}

/// Go `parseBoolAny` on `disable_cooling` / `disable-cooling` metadata.
fn disable_cooling_override(credential: &Credential) -> Option<bool> {
    ["disable_cooling", "disable-cooling"].iter().find_map(|key| {
        let value = credential.metadata.get(*key)?;
        value
            .as_bool()
            .or_else(|| match value.as_str()?.trim() {
                "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
                "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
                _ => None,
            })
            .or_else(|| value.as_f64().map(|n| n != 0.0))
    })
}

/// `antigravityCoolingDisabled` (QuotaCooldownDisabledForAuthWithConfig): the
/// credential's override, then `disable-cooling`.
fn cooling_disabled(credential: &Credential, cfg: &Config) -> bool {
    disable_cooling_override(credential).unwrap_or(cfg.routing.cooldown.disable_cooling)
}

/// `antigravityShortCooldownKey`: empty when the credential or model has no name.
fn cooldown_key(credential: &Credential, model: &str) -> Option<String> {
    let (id, model) = (credential.id.trim(), model.trim());
    (!id.is_empty() && !model.is_empty()).then(|| format!("{id}|{model}|sc"))
}

/// Go `statusErr{code, msg}` with the retry hint of a 429 answer
/// (`newAntigravityStatusErr`).
pub(crate) fn upstream_error(status: u16, headers: &HeaderMap, body: Bytes) -> ExecError {
    let retry = (status == 429)
        .then(|| auth::parse_retry_delay(headers, &body, crate::quota::MAX_WINDOW))
        .flatten();
    let mut error = gemini::status_err(status, body).from_upstream();
    error.retry_after = retry;
    error
}

/// Whether an answer says that the account was suspended for breaking the terms of service.
/// The access token of such an account still refreshes; only a person can lift the suspension.
pub(crate) fn terms_violation(status: u16, body: &[u8]) -> bool {
    if status != 403 {
        return false;
    }
    let Ok(answer) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = &answer["error"];
    error["status"] == "PERMISSION_DENIED"
        && error["details"].as_array().is_some_and(|details| {
            details.iter().any(|detail| {
                detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo" && detail["reason"] == "TOS_VIOLATION"
            })
        })
}

/// The envelope member the payload rules are relative to.
const RULE_ROOT: &str = "request";

/// What the `default` payload rules read of `translated`, taken before anything edits it
/// and handed to [`barrier`]; empty without such rules.
fn rule_original(cfg: &Config, translated: &[u8]) -> Vec<u8> {
    crate::payload::Rules::of(cfg)
        .baseline(RULE_ROOT, translated)
        .unwrap_or_default()
}

/// Whether anything after the send reads the translated request: the Claude and
/// Responses response translators, and grounding resolution for those clients. The
/// other Antigravity response translators read only the client's request.
fn reads_translated(req: &ExecRequest) -> bool {
    [req.source_format, req.response_format]
        .iter()
        .any(|format| matches!(format, Format::Claude | Format::OpenAIResponse))
}

/// Go's Antigravity payload finalizer: rules relative to the `request` envelope.
fn barrier<'a>(model: &'a str, original: &'a [u8]) -> Barrier<'a> {
    Barrier {
        executor: PROVIDER,
        model,
        protocol: Format::Antigravity.as_str(),
        root: RULE_ROOT,
        original,
    }
}

/// One attempt's request.
struct Prepared {
    /// The translated request for the response side; empty when [`reads_translated`]
    /// says nothing there reads it.
    translated: Vec<u8>,
    /// The body to post, before its envelope.
    body: Vec<u8>,
    /// [`rule_original`] of the translated original request.
    rule_original: Vec<u8>,
    /// The replay ledger entry the request read (`antigravityReasoningReplayScope`).
    replay: replay::Scope,
}

/// The buffered answer `data` in the client's format; `reported_usage` as in `execute_with`.
fn buffered(req: &ExecRequest, translated: &[u8], data: &[u8], reported_usage: bool) -> Result<Bytes, ExecError> {
    let out = gemini::translate_non_stream(req, Format::Antigravity, translated, data)?;
    if !reported_usage {
        return Ok(out);
    }
    let mut out = Vec::from(out);
    report_buffered_usage(req.response_format, &mut out, data);
    Ok(Bytes::from(out))
}

impl AntigravityExecutor {
    /// Tests pin Google hosts to local mocks.
    pub fn with_hooks(hooks: Hooks) -> Self {
        Self {
            clients: Arc::new(GoClients::new(hooks.clone()).http1_only().pool(0, None)),
            pools: Mutex::default(),
            plain: GoClients::new(hooks.clone()),
            hooks,
            cooldowns: Mutex::default(),
            #[cfg(test)]
            cooldown_now: None,
            matcher: Mutex::default(),
            probes: Arc::default(),
        }
    }

    /// `asyncProbeAntigravityCapabilities`: starts the web-search capability probe of each
    /// Antigravity credential that is new, or has a new revision or proxy.
    pub fn models_registered(&self, credentials: &[Arc<Credential>], cfg: &Config) {
        self.probes.registered(&self.plain, credentials, cfg);
    }

    /// A project ID missing, or an access token inside the 30-minute refresh lead, as
    /// of `now`.
    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        auth::needs_prepare(credential, now)
    }

    /// Requests wait for a project ID and a token valid five more minutes (Go's
    /// `ShouldPrepareRequestAuth` and `ensureAccessToken`).
    pub fn must_prepare(&self, credential: &Credential) -> bool {
        auth::must_prepare(credential)
    }

    /// Credential preparation, then Go's post-refresh credits lookup
    /// (`queueAntigravityCreditsRefresh` after `refreshToken`).
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        let patch = auth::prepare(&self.clients_for(credential, cfg), credential, cfg).await?;
        if let Some(token) = patch.set.get("access_token").and_then(serde_json::Value::as_str) {
            let mut current = credential.clone();
            for (key, value) in &patch.set {
                current.metadata.insert(key.clone(), value.clone());
            }
            // Go bounds this lookup by the refreshing caller's context; preparation has
            // none here, so it gets the credential acquisition bound.
            self.queue_credits_refresh(&current, cfg, token, auth::ACQUISITION_TIMEOUT);
        }
        Ok(patch)
    }

    /// `maybeRefreshAntigravityCreditsHint`: with credits on and cooldowns active, a
    /// credential whose credits are not yet known gets a lookup (5 s budget).
    fn maybe_refresh_credits(&self, credential: &Credential, cfg: &Config) {
        if !credits::enabled(cfg) || cooling_disabled(credential, cfg) {
            return;
        }
        if credits::hint(&credential.id).is_some_and(|h| h.known) {
            return;
        }
        let token = credential.str("access_token").map(str::trim).unwrap_or_default();
        self.queue_credits_refresh(credential, cfg, token, credits::REQUEST_REFRESH_TIMEOUT);
    }

    /// `queueAntigravityCreditsRefresh` and `updateAntigravityCreditsBalanceForTask`: a
    /// background `loadCodeAssist` whose `paidTier` credits become the hint. Every lookup
    /// ends within `budget`, so a stalled one never blocks the credential's later ones.
    fn queue_credits_refresh(&self, credential: &Credential, cfg: &Config, token: &str, budget: Duration) {
        let id = credential.id.trim().to_owned();
        let token = token.trim().to_owned();
        if id.is_empty() || token.is_empty() || !credits::begin_refresh(&id) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            credits::end_refresh(&id);
            return;
        };
        let client = self.client(credential, cfg);
        let url = format!(
            "{}/v1internal:loadCodeAssist",
            ag::load_code_assist_base_url(credential)
        );
        let user_agent = ag::user_agent(credential);
        runtime.spawn(async move {
            let lookup = async {
                let mut headers = GoHeaders::new();
                headers.set("Authorization", format!("Bearer {token}"));
                headers.set("Accept", "*/*");
                headers.set("Content-Type", "application/json");
                headers.set("User-Agent", user_agent);
                let body = Bytes::from_static(br#"{"metadata":{"ideType":"ANTIGRAVITY"}}"#);
                let upstream = proxy::send(&client, &url, headers, body, None).await.ok()?;
                let ok = (200..300).contains(&upstream.status);
                let data = proxy::read_all(upstream.body, usize::MAX, false).await.ok()?;
                ok.then(|| credits::hint_from_load_code_assist(&data)).flatten()
            };
            let hint = tokio::time::timeout(budget, lookup).await.ok().flatten();
            if let Some(hint) = hint {
                credits::set_hint(&id, hint);
            }
            credits::end_refresh(&id);
        });
    }

    /// `newAntigravityHTTPClient`: the credential's HTTP/1.1 clients for the configured
    /// pool settings.
    fn clients_for(&self, credential: &Credential, cfg: &Config) -> Arc<GoClients> {
        let settings = pool_settings(cfg);
        let PoolSettings::Pooled {
            idle_timeout,
            max_idle_per_host,
        } = settings
        else {
            return self.clients.clone();
        };
        let scope = credential.id.trim().to_owned();
        let mut pools = self.pools.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(i) = pools.iter().position(|(s, p, _)| *s == scope && *p == settings) {
            let entry = pools.remove(i);
            let clients = entry.2.clone();
            pools.insert(0, entry);
            return clients;
        }
        let clients = Arc::new(
            GoClients::new(self.hooks.clone())
                .http1_only()
                .pool(max_idle_per_host, Some(idle_timeout)),
        );
        pools.insert(0, (scope, settings, clients.clone()));
        pools.truncate(POOL_CAPACITY);
        clients
    }

    /// `closeAntigravityAuthIdleTransports`: the credential's pools are dropped, so no
    /// idle connection of theirs is reused.
    fn close_idle(&self, credential: &Credential) {
        let scope = credential.id.trim();
        self.pools
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(s, ..)| s != scope);
    }

    fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients_for(credential, cfg)
            .get(&Proxy::effective(credential, cfg))
    }

    /// `getSensitiveWordMatcher` for `antigravity.sensitive-words` (v8
    /// `oauth.providers.antigravity.sensitive-words`), compiled once per word list.
    fn matcher(&self, cfg: &Config) -> Option<Arc<SensitiveWords>> {
        let words: Vec<String> = cfg
            .document
            .get("oauth")
            .and_then(|o| o.get("providers"))
            .and_then(|p| p.get("antigravity"))
            .and_then(|a| a.get("sensitive-words"))
            .and_then(|w| w.as_sequence())
            .map(|seq| seq.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if words.is_empty() {
            return None;
        }
        let key = words.join("\0");
        let mut cached = self.matcher.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((k, m)) = cached.as_ref()
            && *k == key
        {
            return m.clone();
        }
        let built = SensitiveWords::new(&words).map(Arc::new);
        *cached = Some((key, built.clone()));
        built
    }

    fn cooldown_now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.cooldown_now {
            return now;
        }
        Instant::now()
    }

    /// `antigravityIsInShortCooldownRequired`: the cooldown left for this credential and
    /// model; an expired entry is removed.
    fn cooldown_remaining(&self, credential: &Credential, model: &str) -> Option<Duration> {
        let key = cooldown_key(credential, model)?;
        let mut cooldowns = self.cooldowns.lock().unwrap_or_else(PoisonError::into_inner);
        let until = *cooldowns.get(&key)?;
        let remaining = until
            .checked_duration_since(self.cooldown_now())
            .filter(|d| !d.is_zero());
        if remaining.is_none() {
            cooldowns.remove(&key);
        }
        remaining
    }

    /// The short-cooldown gate in front of every generate attempt: a 429 that tells
    /// the scheduler to switch credentials.
    fn check_cooldown(&self, credential: &Credential, cfg: &Config, model: &str) -> Result<(), ExecError> {
        // A credits attempt ignores the short cooldown (`antigravityShouldBypassShortCooldown`).
        if cooling_disabled(credential, cfg) || credits::requested(credential, cfg) {
            return Ok(());
        }
        match self.cooldown_remaining(credential, model) {
            Some(remaining) => {
                let mut error = gemini::status_err(
                    429,
                    format!("auth in short cooldown, {} remaining", go_duration(remaining)),
                );
                error.retry_after = Some(remaining);
                Err(error)
            }
            None => Ok(()),
        }
    }

    /// The 429 rules after an upstream rejection: a short rate limit cools this
    /// credential down for the model; a credits attempt refused for an empty balance
    /// marks the credential out of credits.
    fn observe_rejection(&self, credential: &Credential, cfg: &Config, model: &str, error: &ExecError) {
        if error.status != 429 {
            return;
        }
        let decision = ag::decide_429(&error.body, error.retry_after);
        if matches!(
            decision,
            ag::RateLimit::ShortCooldownSwitchAuth | ag::RateLimit::FullQuotaExhausted
        ) {
            self.close_idle(credential);
        }
        if decision == ag::RateLimit::FullQuotaExhausted
            && credits::requested(credential, cfg)
            && credits::balance_exhausted(&error.body)
            && !cooling_disabled(credential, cfg)
        {
            credits::mark_exhausted(&credential.id);
        }
        if decision == ag::RateLimit::ShortCooldownSwitchAuth
            && let Some(retry) = error.retry_after.filter(|d| !d.is_zero())
            && !cooling_disabled(credential, cfg)
            && let Some(key) = cooldown_key(credential, model)
        {
            self.cooldowns
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(key, self.cooldown_now() + retry);
        }
    }
}

pub fn handles(provider: &str) -> bool {
    provider == PROVIDER
}

#[cfg(test)]
#[path = "antigravity_tests.rs"]
mod tests;
