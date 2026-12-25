//! Claude executor: Anthropic Messages and count_tokens with OAuth tokens or API keys.
//!
//! The request pipeline follows claude_executor_execute.go / _stream.go / _tokens.go
//! in order: client detection, session identity, translation, cloaking, diagnostics,
//! cache policy, betas, MCP aliases, credential identity, CCH signing, headers, and
//! the native transport. Responses restore aliases and record billing continuity.
//!
//! First-party Anthropic gets the native Claude Code transport (tls.rs); every other
//! origin gets Go's standard transport (proxy.rs), exactly as Go's fallback round
//! tripper does. Delegating executors (Kimi) pass a [`Delegation`].
//!
//! Thinking (`crate::thinking`), signature sanitizing (`crate::signature`)
//! and request translation (`crate::xlate::translate_request`) are the shared modules.
//!
//! Final content cleanup and cache ordering run after payload rules and before
//! beta extraction, CCH signing and read-only checks.
//!
//! Usage reports go through `ExecRequest::usage` with Go's reporter calls: the body
//! sent, the upstream body and lines, the TTFT marks, `Publish` on native Execute,
//! required usage on translated Execute and ExecuteStream (no `EnsurePublished`), and
//! tokenless failures where Go's `TrackFailure` or apply_patch hooks publish them. Go 6fecc6e has no Vertex delegation to
//! this executor: `claudeCCHUpstreamVertex` has no caller, so CCH signing stays
//! Anthropic-only.

mod alias;
mod betas;
mod cloak;
mod detect;
mod execute;
mod headers;
mod identity;
mod profile;
mod replay;
mod session;
mod settings;
mod signals;
mod signing;
mod stream;
mod telemetry;
mod thread;
mod tool_search;

use ck_config::gostr::GoStr;
use std::sync::Arc;

use crate::credential::{Credential, MetadataPatch};
use crate::exec::{
    CaptureEvent, CaptureSink, ExecError, ExecRequest, ExecResponse, FailureScope, Operation, ResponseBody,
    UpstreamRequest,
};
use crate::format::Format;
use bytes::{Bytes, BytesMut};
use ck_config::Config;
use futures_util::StreamExt;

use crate::oauth::{self, OAuth};
use crate::proxy::{GoClients, GoHeaders, Proxy, Route};
use crate::rawjson;
use crate::tls::Transport;
use crate::upstream::{Decoded, decode_upstream};
use crate::{quota, tokens, translate};
#[cfg(test)]
pub(crate) use settings::ClaudeKey;
use settings::Settings;

mod exchange;
mod legacy;
pub(crate) use exchange::plain_error;
use exchange::{Completion, RawResponse, capture_error, collect, fast_request_error, header_value};
#[cfg(test)]
use exchange::{finish, upstream_error};
mod ctx;
use ctx::{Ctx, Input, Prepared, base_model};
mod body;
mod continuity;
mod prepare;
use body::{
    cloak_thinking_display, default_max_tokens, disable_thinking_if_tool_choice_forced, drop_completed_thinking,
    enable_prefix_drop, extract_betas, history_rejection, inject_diagnostics, needs_fake_user_id, normalize_sampling,
    rebuild_mid_system, sanitize_for_upstream, set_string_if_different, strip_attribution_system, text, utf8,
    validate_mid_system,
};

pub const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
pub(crate) use execute::capability as contract_capability;
/// The message of the executor's own 404 for a thread continuation whose state is gone.
pub use execute::{ClaudeIngress, DESTINATION};
pub use thread::NOT_FOUND as THREAD_NOT_FOUND;
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Advertised in `CLIProxyAPI/<version>` when a caller-owned request has no User-Agent.
pub(crate) const PROXY_VERSION: &str = env!("CARGO_PKG_VERSION");

pub use crate::proxy::Hooks;

/// The fields of a `"type": "claude"` credential this executor needs.
pub struct ClaudeView<'a> {
    pub access_token: &'a str,
    pub email: &'a str,
}

impl<'a> ClaudeView<'a> {
    pub fn new(credential: &'a Credential) -> Result<Self, ExecError> {
        let access_token = credential
            .attributes
            .get("api_key")
            .map(String::as_str)
            .filter(|t| !t.is_empty())
            .or_else(|| credential.str("access_token"))
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ExecError::local(401, FailureScope::Credential, "claude credential has no access_token"))?;
        Ok(Self {
            access_token,
            email: credential.str("email").unwrap_or_default(),
        })
    }
}

/// The first-party Anthropic transport.
enum Native {
    /// Production or harness: native and OAuth profiles per effective proxy.
    Transport(Arc<Transport>),
    /// Unit tests against plain HTTP mocks.
    Fixed(wreq::Client),
}

/// What a delegating executor changes in the Claude pipeline. Go embeds a
/// `ClaudeExecutor` configured this way (`NewKimiExecutor`).
#[derive(Clone, Copy, Default)]
pub struct Delegation {
    /// `upstreamModelNormalizer`: the model sent upstream, given the base model.
    pub upstream_model: Option<fn(&str) -> String>,
    /// `countTokensUpstream`: count on the upstream for every origin and credential.
    pub count_upstream: bool,
    /// `requestLogProvider`: the provider request logs name (Kimi logs `kimi`); `None`
    /// is the executor's identifier, `claude`.
    pub request_log_provider: Option<&'static str>,
}

pub struct ClaudeExecutor {
    native: Native,
    /// Go standard-transport clients for every other origin.
    go: Arc<GoClients>,
    base_url: String,
    oauth: OAuth,
    replay: Arc<replay::ReplayCache>,
    /// Passive quota snapshots per credential, for the management credential entry.
    quota: Arc<crate::quota::Observations>,
    /// Tool aliases thread continuations restore (thread.rs): this executor's, and a
    /// delegating executor's (Kimi), which Go keeps in an executor of its own.
    thread_aliases: Arc<thread::Aliases>,
    delegated_thread_aliases: Arc<thread::Aliases>,
}

impl ClaudeExecutor {
    /// Production executor: native wire profile with the process-global transport.
    pub fn new(base_url: impl Into<String>) -> wreq::Result<Self> {
        Ok(Self::with_transport(
            Arc::new(Transport::new(Hooks::default())),
            Hooks::default(),
            base_url,
        ))
    }

    /// The production profile with test trust roots and dial overrides (harness).
    /// OAuth refresh uses the same transport, so it cannot escape the hooks.
    pub fn with_hooks(hooks: Hooks, base_url: impl Into<String>) -> Self {
        Self::with_transport(Arc::new(Transport::new(hooks.clone())), hooks, base_url)
    }

    fn with_transport(transport: Arc<Transport>, hooks: Hooks, base_url: impl Into<String>) -> Self {
        Self {
            oauth: OAuth::with_transport(transport.clone()),
            replay: replay::shared(),
            quota: Arc::default(),
            thread_aliases: Arc::default(),
            delegated_thread_aliases: Arc::default(),
            native: Native::Transport(transport),
            go: Arc::new(GoClients::new(hooks).timed()),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// A caller-built client for every unproxied request (plain mocks). First-party
    /// requests keep the native header order on it, but not the native TLS profile.
    pub fn with_client(client: wreq::Client, base_url: impl Into<String>) -> Self {
        Self {
            oauth: OAuth::new(client.clone()),
            replay: replay::shared(),
            quota: Arc::default(),
            thread_aliases: Arc::default(),
            delegated_thread_aliases: Arc::default(),
            go: Arc::new(GoClients::with_default(client.clone())),
            native: Native::Fixed(client),
            base_url: base_url.into().trim_end_matches('/').to_owned(),
        }
    }

    /// The latest quota signals each Claude credential's responses carried (Go
    /// `QuotaState.ObserveResponseHeadersForProvider`).
    pub fn quota(&self) -> &crate::quota::Observations {
        &self.quota
    }

    /// Overrides the OAuth service (local token/profile mocks).
    pub fn with_oauth(mut self, oauth: OAuth) -> Self {
        self.oauth = oauth;
        self
    }

    pub fn needs_prepare(&self, credential: &Credential, cfg: &Config) -> bool {
        self.needs_prepare_at(credential, cfg, chrono::Utc::now())
    }

    pub fn needs_prepare_at(&self, credential: &Credential, _cfg: &Config, now: chrono::DateTime<chrono::Utc>) -> bool {
        oauth::needs_prepare(credential, now)
    }

    pub async fn prepare(&self, credential: &Credential, cfg: &Config) -> Result<MetadataPatch, ExecError> {
        self.oauth.prepare(credential, &Proxy::effective(credential, cfg)).await
    }

    fn native_client(&self, proxy: &Proxy, handshake: Option<std::time::Duration>) -> Result<wreq::Client, ExecError> {
        match &self.native {
            Native::Fixed(client) => Ok(client.clone()),
            Native::Transport(t) => t
                .clients(proxy, handshake)
                .map(|clients| clients.native.clone())
                .map_err(|_| ExecError::local(502, FailureScope::Transport, "upstream request failed")),
        }
    }
}

impl<'a> Input<'a> {
    /// Kimi's delegated `ExecRequest`.
    fn of(req: &'a ExecRequest) -> Self {
        Self {
            headers: &req.headers,
            original_body: &req.original_body,
            body: &req.body,
            source_format: req.source_format,
            client_format: req.source_format,
            transformed: crate::xlate::pair(req.source_format, Format::Claude).is_some(),
            model: &req.model,
            requested_model: &req.requested_model,
            request_path: &req.request_path,
            principal: &req.caller.principal,
            session: req.session.as_deref(),
            derived_session: req.derived_session.as_deref(),
            execution_session: req.execution_session.as_deref(),
            stream: req.stream,
            compaction: false,
        }
    }
}

impl<'a> Ctx<'a> {
    /// The payload rules on a finished count_tokens body (868e137), against the client's
    /// original request translated as the working one ([`translate::count_original`]).
    fn count_rules(&self, req: &Input<'_>, body: String, original: &[u8]) -> String {
        let edited = crate::payload::apply(
            &self.payload_rules,
            &crate::payload::Request {
                target_executor: "claude",
                model: &self.base_model,
                requested_model: req.requested_model,
                protocol: Format::Claude.as_str(),
                from_protocol: req.client_format.as_str(),
                root: "",
                original,
                request_path: req.request_path,
                headers: Some(req.headers),
            },
            body.into_bytes(),
        );
        text(edited)
    }

    fn count_fields(&self, mut body: String) -> String {
        body = self.prepare_history(body).0;
        body = cloak::strip_prompt_cache_options(body);
        if self.first_party || self.cli_profile {
            // count_tokens takes no metadata or diagnostics. It does take context_management
            // and counts the edited context, so the contract path keeps the caller's.
            let fields: &[&str] = if self.legacy_body() {
                &["metadata", "context_management", "diagnostics"]
            } else {
                &["metadata", "diagnostics"]
            };
            for field in fields {
                body = rawjson::delete(&body, field);
            }
        }
        if self.cli_profile {
            body = strip_attribution_system(&body);
        }
        body
    }

    fn count_body(&self, req: &Input<'_>, translated: &[u8], baseline: &[u8]) -> Result<(String, bool), ExecError> {
        let original = utf8(req.original_body);
        let mut body = self.upstream_form(req, utf8(translated).into_owned())?;
        let (cloak, strict, words, _) = self.wire_policy(false);
        let explicit = cloak::explicit_cache_mode(&[&original, &utf8(req.body), &body]);
        if cloak {
            if !strict && let Some(message) = cloak::invalid_system_block(&body) {
                return Err(ExecError::local(400, FailureScope::Request, message));
            }
            body = cloak::relocate_system_for_count(&body, strict, explicit);
            if !words.is_empty()
                && let Some(m) = cloak::SensitiveWords::new(&words)
            {
                body = m.obfuscate(&body);
            }
        }
        body = cloak::finish_cache(body);
        if self.cli_profile && cloak {
            let secret = Some(req.principal.trim())
                .filter(|s| !s.is_empty())
                .unwrap_or(alias::DEFAULT_SECRET);
            body = alias::remap(&body, secret).0;
        }
        body = self.count_fields(body);
        body = cloak::strip_prompt_cache_options(self.count_rules(req, body, baseline));
        Ok((body::prepare_content(body, self.first_party, translated, false), cloak))
    }

    async fn prepare_count(&self, req: &Input<'_>, translated: &[u8], baseline: &[u8]) -> Result<Prepared, ExecError> {
        let original = utf8(req.original_body);
        let detection = detect::detect(req.headers, &original, true, &self.settings);
        let confirmed = detection.confirmed;
        let session_id = if self.cli_profile {
            let derived = self.derived_session(req);
            session::agent_session_uuid(
                &session::Inputs {
                    headers: req.headers,
                    original: &original,
                    translated: &utf8(req.body),
                    derived: &derived,
                    execution: &self.execution,
                },
                confirmed,
            )
        } else {
            String::new()
        };
        // A confirmed count uses the client's bytes even on the legacy preparation path.
        let (body, cloak) = if confirmed {
            (utf8(translated).into_owned(), false)
        } else {
            self.count_body(req, translated, baseline)?
        };
        let (mut extra_betas, body) = extract_betas(body, confirmed);
        // count_tokens is generally available: a caller-preserving contract request adds no
        // beta for it.
        if !(self.contract && !self.cli_profile && !cloak && !confirmed) {
            extra_betas.push(betas::TOKEN_COUNTING.into());
        }
        validate_mid_system(&body, confirmed, self.first_party)?;
        let (headers, order) = self
            .headers(
                req,
                &body,
                &extra_betas,
                false,
                true,
                confirmed && !cloak,
                false,
                &session_id,
                cloak,
            )
            .await?;
        Ok(Prepared {
            body,
            headers,
            order,
            thinking_recovery: false,
            recovered: false,
            cch: false,
            reverse: Default::default(),
            continuity: Default::default(),
            thread: None,
            fast: false,
            stream: false,
        })
    }
}

/// `helps.ClaudeCLIAuthIdentitySeed`.
// ponytail: Go falls back to the auth index and file name when the ID is empty; every
// loaded or synthesized credential here has an ID.
fn identity_seed(credential: &Credential) -> String {
    let id = credential.id.trim();
    if id.is_empty() {
        String::new()
    } else {
        format!("auth-id|{id}")
    }
}

/// `upstream.claude.tool-search` (Go `ClientToolSearchEnabled`), for translations outside
/// this executor that Go reads it in.
pub fn tool_search_enabled(cfg: &Config) -> bool {
    Settings::from_config(cfg).tool_search
}

/// `ClaudeExecutor.SupportsNativeToolSearch` under `cfg` (the Codex catalog's
/// per-credential check): whether a credential takes Codex tool_search natively for an
/// upstream model.
pub fn native_tool_search(cfg: &Config) -> impl Fn(&Credential, &str) -> bool + use<> {
    let settings = Settings::from_config(cfg);
    move |credential, upstream_model| supports_native_tool_search(&settings, credential, upstream_model)
}

/// `supportsNativeToolSearch`: Anthropic's origin (or no base URL), else a key or
/// credential trusted with `native-tool-search`, for a model that has tool search, while
/// `upstream.claude.tool-search` is on.
fn supports_native_tool_search(settings: &Settings, credential: &Credential, upstream_model: &str) -> bool {
    if !settings.tool_search || tool_search::model_lacks(upstream_model) {
        return false;
    }
    let attr = |k: &str| credential.attributes.get(k).map(String::as_str).unwrap_or_default();
    let base = attr("base_url").trim();
    if base.is_empty() || tokens::first_party(base) || attr("native_tool_search").trim().go_eq_fold("true") {
        return true;
    }
    // claudeCreds: the configured key, else the OAuth access token.
    let api_key = match attr("api_key") {
        "" => credential.str("access_token").unwrap_or_default(),
        key => key,
    };
    settings
        .key_for(api_key, attr("base_url"))
        .is_some_and(|k| k.native_tool_search)
}

impl<'a> Ctx<'a> {}

#[cfg(test)]
pub(crate) mod go_exec;
#[cfg(test)]
mod go_unit;
#[cfg(test)]
mod tests;
