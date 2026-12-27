//! Devin executor (internal/runtime/executor/devin_executor.go).
//!
//! Every client format is translated to Gemini Interactions, parsed into Devin's chat
//! model (system prompt, history prompts, tools), and sent as one Connect-RPC
//! `GetChatMessage` protobuf to the Codeium server. The streamed Connect frames
//! (text, thinking, signatures, tool-call deltas, usage, an EOS trailer) become
//! Interactions events, which the registered Interactions translator turns into the
//! client's format; non-streaming clients get one Interactions response built from
//! all frames.
//!
//! Credentials are permanent session tokens; "refresh" only re-reads seat, plan and
//! quota from `GetUserStatus` (and only when `refresh_interval` asks for it, as Go's
//! nil refresh lead implies).
//!
//! Request logging records Go's readable log bodies instead of the protobuf
//! (`devin_wire::request_log_body`, `response_log_body` and the stream summary).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::credential::{AccountId, Credential, MetadataPatch};
use crate::exec::{ExecError, ExecRequest, ExecResponse, ExecStream, FailureScope, Operation, ResponseBody};
use crate::format::Format;
use crate::json::{self as gj};
use crate::thinking::parse_suffix;
use crate::xlate::{ResponseCtx, StreamTranslator};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;
use serde_json::Value;

use crate::codex_quota::Snapshot;
use crate::devin_auth::DevinAuth;
use crate::devin_models::resolve_chat_model_uid;
use crate::devin_request::parse_interactions;
use crate::devin_wire::{
    CHAT_PATH, ChatRequest, DEFAULT_BASE_URL, FLAG_END_STREAM, FrameError, FrameReader, ResponseLog, SensitiveWords,
    ToolCall, ToolCallDelta, Usage, Utf8Split, build_chat_request, parse_dimension_groups, parse_frame,
    parse_trailer_error, response_log_body, sentry_trace, wrap_envelope,
};
use crate::gemini_stream::ClaudeInputTokens;
use crate::kimi_http::{capture_chunk, capture_error, capture_metadata, capture_request};
use crate::openai_compat_payload::ensure_responses_usage_details;
use crate::proxy::{GoClients, GoHeaders, Proxy, default_client, read_all, send};

mod execute;
mod usage;
use usage::*;
mod frames;
use frames::*;
mod stream;
use stream::*;
mod emit;

/// Provider string served by this executor.
pub const PROVIDER: &str = "devin";
/// `maxDevinToolCalls`.
const MAX_TOOL_CALLS: usize = 128;
/// Upstream error bodies are read up to 1 MiB.
const ERROR_BODY_LIMIT: usize = 1 << 20;

pub struct DevinExecutor {
    clients: GoClients,
    matcher: Mutex<Option<(String, Option<Arc<SensitiveWords>>)>>,
    /// Go's runtime-only `Quota.Signals` and `LastRefreshedAt`, per credential.
    runtime: Mutex<HashMap<String, Runtime>>,
}

#[derive(Default)]
struct Runtime {
    /// The last quota report, with the account that it is of.
    report: Option<(AccountId, Snapshot)>,
    refreshed_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl Default for DevinExecutor {
    fn default() -> Self {
        Self::with_client(default_client())
    }
}

/// `devinAuthCredentials`: session token, base URL and device seed. Attributes win
/// over metadata; a metadata base URL applies only while the base is still the default.
fn creds(c: &Credential) -> (String, String, String) {
    let attr = |k: &str| c.attributes.get(k).map(|v| v.trim().to_owned()).unwrap_or_default();
    let meta = |k: &str| c.str(k).map(|v| v.trim().to_owned()).unwrap_or_default();
    let mut key = String::new();
    for k in ["api_key", "session_token", "token"] {
        if key.is_empty() {
            key = attr(k);
        }
    }
    let mut base = DEFAULT_BASE_URL.to_owned();
    if !attr("base_url").is_empty() {
        base = attr("base_url");
    }
    let mut seed = attr("device_seed");
    for k in ["api_key", "session_token"] {
        if key.is_empty() {
            key = meta(k);
        }
    }
    if base == DEFAULT_BASE_URL && !meta("base_url").is_empty() {
        base = meta("base_url");
    }
    if seed.is_empty() {
        seed = meta("device_seed");
    }
    (key, base, seed)
}

/// `normalizeDevinUUID`: a UUID passes through, anything else becomes its UUIDv5 in
/// the OID namespace, and nothing becomes a random UUID.
pub(crate) fn normalize_uuid(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return uuid::Uuid::new_v4().to_string();
    }
    if go_uuid_parses(raw) {
        return raw.to_owned();
    }
    uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, raw.as_bytes()).to_string()
}

/// Go `uuid.Parse` acceptance: 36-character hyphenated, `{...}`, `urn:uuid:...`
/// (case-insensitive prefix) or 32 hex digits.
fn go_uuid_parses(s: &str) -> bool {
    let b = s.as_bytes();
    let hyphenated = |b: &[u8]| {
        b.len() == 36
            && b.iter().enumerate().all(|(i, c)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    *c == b'-'
                } else {
                    c.is_ascii_hexdigit()
                }
            })
    };
    match b.len() {
        36 => hyphenated(b),
        38 => b[0] == b'{' && b[37] == b'}' && hyphenated(&b[1..37]),
        45 => b[..9].eq_ignore_ascii_case(b"urn:uuid:") && hyphenated(&b[9..]),
        32 => b.iter().all(u8::is_ascii_hexdigit),
        _ => false,
    }
}

/// Go's statusErr scope conventions: a 429 cools the model, auth and server faults the
/// credential, anything else is the request's.
fn scope(status: u16) -> FailureScope {
    match status {
        429 => FailureScope::Model,
        401 | 402 | 403 | 408 | 500.. => FailureScope::Credential,
        _ => FailureScope::Request,
    }
}

fn status_error(status: u16, message: impl Into<String>) -> ExecError {
    ExecError::local(status, scope(status), message)
}

/// A plain Go error (no status): the handler answers 500.
fn plain_error(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Transport, message)
}

fn apply_patch_error() -> ExecError {
    ExecError::local(502, FailureScope::Request, crate::xlate::APPLY_PATCH_UPSTREAM_ERROR)
}

/// `newDevinStatusError`: the upstream body, with a 429's `Retry-After` (seconds or an
/// HTTP date) as the cooldown hint.
fn upstream_error(status: u16, headers: http::HeaderMap, body: Bytes) -> ExecError {
    let mut retry_after = None;
    if status == 429
        && let Some(raw) = headers
            .get(http::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
    {
        if let Ok(seconds) = raw.parse::<i64>() {
            if seconds >= 0 {
                retry_after = Some(Duration::from_secs(seconds as u64));
            }
        } else if let Ok(at) = httpdate::parse_http_date(raw) {
            retry_after = at
                .duration_since(std::time::SystemTime::now())
                .ok()
                .filter(|d| !d.is_zero());
        }
    }
    ExecError {
        status,
        scope: scope(status),
        body,
        headers: Box::new(headers),
        retry_after,
        direct: false,
        addon: None,
        upstream: true,
        stream_failure: None,
    }
}

/// `opts.OriginalRequest`, falling back to the payload (`ApplyPatchOriginalRequest`).
fn original(req: &ExecRequest) -> &Bytes {
    if req.original_body.is_empty() {
        &req.body
    } else {
        &req.original_body
    }
}

/// ponytail: adapter for `helps.ApplyPatchRequested` / `IsApplyPatchUpstreamTool`
/// (owner: translators; ck-translate's `reverse_identity_map` is crate-private).
/// Minimal: a top-level custom `apply_patch` tool in the original Responses request (or
/// its `request` wrapper); Go's full resolver also maps namespaced and sanitized names.
fn apply_patch_tool_names(original: &[u8]) -> Vec<Vec<u8>> {
    if original.is_empty() || !gj::valid(original) {
        return Vec::new();
    }
    let mut root = gj::parse(original);
    let req = root.get("request");
    if req.exists() && (req.get("model").exists() || req.get("input").exists() || req.get("tools").exists()) {
        root = req;
    }
    let tools = root.get("tools");
    if !tools.is_array() {
        return Vec::new();
    }
    tools
        .array()
        .iter()
        .filter(|t| {
            *t.get("type").bytes() == *b"custom" && crate::gostr::trim_space(&t.get("name").bytes()) == b"apply_patch"
        })
        .map(|_| b"apply_patch".to_vec())
        .collect()
}

fn apply_patch_requested(original: &[u8]) -> bool {
    !apply_patch_tool_names(original).is_empty()
}

fn is_apply_patch_upstream_tool(original: &[u8], name: &[u8]) -> bool {
    apply_patch_tool_names(original).iter().any(|n| n == name)
}

struct Prepared {
    url: String,
    headers: GoHeaders,
    body: Bytes,
    /// The chat model UID (Go `SetUpstreamModel` when non-empty).
    model_uid: String,
    /// The payload rules' JSON view of the protobuf, which request logging records
    /// instead of it (`FinalizeDevinPayload`).
    log_body: Vec<u8>,
    /// `devinAuthLogFields`' value: the key's first and last four bytes.
    auth_value: String,
}

/// `devinAuthLogFields`' value for a session key: its first and last four bytes, `***`
/// for a short key, empty without one.
fn auth_log_value(key: &str) -> String {
    match key.len() {
        0 => String::new(),
        1..=8 => "***".into(),
        n => {
            let b = key.as_bytes();
            format!(
                "{}...{}",
                String::from_utf8_lossy(&b[..4]),
                String::from_utf8_lossy(&b[n - 4..])
            )
        }
    }
}

impl DevinExecutor {
    /// Uses a caller-built client (tests point it at local mocks).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: GoClients::with_default(client),
            matcher: Mutex::new(None),
            runtime: Mutex::new(HashMap::new()),
        }
    }

    /// `getSensitiveWordMatcher`: `devin.sensitive-words` (v8
    /// `oauth.providers.devin.sensitive-words`), compiled once per word list.
    fn matcher(&self, cfg: &Config) -> Option<Arc<SensitiveWords>> {
        let words: Vec<String> = cfg
            .document
            .get("oauth")
            .and_then(|o| o.get("providers"))
            .and_then(|p| p.get("devin"))
            .and_then(|d| d.get("sensitive-words"))
            .and_then(|w| w.as_sequence())
            .map(|seq| seq.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default();
        if words.is_empty() {
            return None;
        }
        let key = words.join("\0");
        let mut cached = self.matcher.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((k, m)) = cached.as_ref()
            && *k == key
        {
            return m.clone();
        }
        let built = SensitiveWords::new(&words).map(Arc::new);
        *cached = Some((key, built.clone()));
        built
    }

    /// Go's refresh scheduling for Devin: no SDK lead, so only a `refresh_interval`
    /// (or an expiry inside it) makes the background loop re-read the user status.
    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        // Go's refresh loop never schedules API-key-kind credentials.
        if creds(credential).0.is_empty() || crate::registry::dynamic::is_api_key(credential) {
            return false;
        }
        let Some(interval) = crate::kimi_http::preferred_interval(credential) else {
            return false;
        };
        if let Some(expiry) = crate::kimi_http::expiration(credential)
            && (expiry <= now || expiry - now <= interval)
        {
            return true;
        }
        let refreshed = self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&credential.id)
            .and_then(|r| r.refreshed_at);
        let last = match (crate::kimi_http::last_refresh(credential), refreshed) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        last.is_none_or(|last| now - last >= interval)
    }

    /// `Refresh`: user status, plan and quota from `GetUserStatus`. Returns the account
    /// fields to persist; quota signals stay in memory ([`Self::quota`]).
    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        let (token, base, seed) = creds(credential);
        if token.is_empty() {
            return Ok(MetadataPatch::default());
        }
        let client = self.clients.get(&Proxy::effective(credential, cfg));
        let auth = DevinAuth::new(client).with_devin_transport();
        let auth = if base.is_empty() {
            auth
        } else {
            auth.with_server_base(&base)
        };
        let status = auth.fetch_user_status(&token, &seed).await.map_err(|e| {
            tracing::warn!("devin executor: failed to refresh user status for {}", credential.id);
            ExecError::local(500, FailureScope::Credential, e)
        })?;
        let mut patch = MetadataPatch::default();
        for (key, value) in [
            ("email", &status.email),
            ("user_name", &status.user_name),
            ("user_id", &status.user_id),
            ("team_id", &status.team_id),
            ("plan", &status.plan),
            ("org_id", &status.org_id),
            ("org_name", &status.org_name),
        ] {
            if !value.is_empty() {
                patch.set.insert(key.into(), Value::String(value.clone()));
            }
        }
        let account = AccountId::of(credential);
        // What this status leaves out stays as the account last stated it.
        let mut signals = self.quota(&account).map(|report| report.signals).unwrap_or_default();
        for (key, value) in status.quota_signals() {
            signals.insert(key.into(), value);
        }
        let observed_at = std::time::SystemTime::now();
        let mut runtime = self.runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = runtime.entry(credential.id.clone()).or_default();
        entry.report = Some((account, Snapshot { observed_at, signals }));
        entry.refreshed_at = Some(chrono::Utc::now());
        Ok(patch)
    }

    /// The account's quota observation (plan, daily and weekly remaining, resets) from its
    /// last refresh.
    pub fn quota(&self, account: &AccountId) -> Option<Snapshot> {
        let runtime = self.runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (sender, report) = runtime.get(&account.id)?.report.as_ref()?;
        sender.same(account).then(|| report.clone())
    }

    /// Seeds an account's quota observation with what its sign-in read; nothing read is no
    /// observation.
    pub fn observe_quota(&self, account: &AccountId, signals: BTreeMap<String, String>) {
        if signals.is_empty() {
            return;
        }
        let mut runtime = self.runtime.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let observed_at = std::time::SystemTime::now();
        let report = Some((account.clone(), Snapshot { observed_at, signals }));
        runtime.entry(account.id.clone()).or_default().report = report;
    }
}

#[cfg(test)]
#[path = "devin_tests.rs"]
mod tests;
