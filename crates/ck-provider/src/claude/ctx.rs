//! One request's facts and the prepared upstream request.

use super::*;

/// The request facts the pipeline reads: the contract's encoded Messages body
/// (`execute.rs`), or the `ExecRequest` that Kimi delegates ([`Input::of`]).
pub(super) struct Input<'a> {
    pub(super) headers: &'a http::HeaderMap,
    /// The client body, or the encoded Messages body; detection and session identity read it.
    pub(super) original_body: &'a [u8],
    /// The body in `source_format`, before translation.
    pub(super) body: &'a [u8],
    pub(super) source_format: Format,
    /// The client's protocol, which payload rules match.
    pub(super) client_format: Format,
    /// A request translation into Messages exists (`ApplyRequestThinking`).
    pub(super) transformed: bool,
    pub(super) model: &'a str,
    pub(super) requested_model: &'a str,
    pub(super) request_path: &'a str,
    pub(super) principal: &'a str,
    pub(super) session: Option<&'a str>,
    pub(super) derived_session: Option<&'a str>,
    pub(super) execution_session: Option<&'a str>,
    pub(super) stream: bool,
    /// The fence found an Anthropic compaction block ([`betas::with_compaction`]).
    pub(super) compaction: bool,
}

/// The attempt facts [`Ctx::new`] reads: the upstream model, the bound model capabilities and
/// the execution session.
type AttemptFacts<'a> = (&'a str, Option<&'a crate::exec::ResolvedModel>, Option<&'a str>);

/// Request facts shared by every stage.
pub(super) struct Ctx<'a> {
    pub(super) credential: &'a Credential,
    pub(super) settings: Settings,
    pub(super) api_key: String,
    pub(super) base_url: String,
    pub(super) first_party: bool,
    pub(super) proxy: Proxy,
    /// `requests.tls-handshake-timeout-seconds` for the native transport.
    pub(super) handshake: Option<std::time::Duration>,
    pub(super) base_model: String,
    /// The model sent upstream (`upstreamModel`): the base model unless a delegating
    /// executor normalizes it.
    pub(super) upstream_model: String,
    /// `isKimiMessagesUpstream`.
    pub(super) kimi: bool,
    /// `upstreamRequestLogProvider`: the provider request logs name.
    pub(super) log_provider: &'static str,
    /// An execution contract request the cloak and the Claude Code identity leave alone
    /// (`execute.rs`): the fence refuses what the `execute` path rewrites. A request they
    /// shape is prepared as on the `execute` path.
    pub(super) contract: bool,
    /// The contract request's fence before a second send ([`crate::types::Request::with_resend_fence`]).
    pub(super) resend: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Normalized execution-session ID (websocket executions), or empty.
    pub(super) execution: String,
    /// `cliproxyauth.ResolvedModelInfo`: the capabilities dispatch bound to this attempt.
    pub(super) resolved: Option<crate::thinking::ModelCaps>,
    /// `helps.APIKeyModelIsCompat`.
    pub(super) is_compat: bool,
    /// The Codex client rewrite settings of this config snapshot (Go `e.cfg`).
    pub(super) codex: crate::wire_codex_client::Settings,
    /// `requests.payload` rules of this config snapshot (parsed once per snapshot).
    pub(super) payload_rules: std::sync::Arc<crate::payload::Rules>,
    /// Real Claude OAuth token (`sk-ant-oat`).
    pub(super) oauth_token: bool,
    /// `fp.ProfileClaudeCodeCLI`: OAuth token or `fingerprint-profile: claude-code-cli`.
    pub(super) cli_profile: bool,
    /// Bearer vs x-api-key on first-party (`claudeCredentialUsesOAuth`).
    pub(super) bearer: bool,
    /// Local date for the currentDate reminder, unless the session pinned one.
    // ponytail: only UTC and the process zone are resolvable without a tz database;
    // other IANA names fall back to local time, as Go does for unknown zones.
    pub(super) today: String,
    /// The thread continuation aliases of the executor serving the request.
    pub(super) thread_aliases: Arc<thread::Aliases>,
    /// The snapshot's `model-catalog`: a request without `max_tokens` gets its default, else
    /// the registered completion limit, as on the contract path.
    pub(super) catalog: Arc<ck_config::model_catalog::ModelCatalog>,
}

pub(super) struct Prepared {
    pub(super) body: String,
    pub(super) headers: Vec<(String, String)>,
    pub(super) order: Vec<String>,
    /// Proxy-owned drop_block permits one client-side recovery, never a caller-owned one.
    pub(super) thinking_recovery: bool,
    /// The second attempt finished; body and headers hold its final wire data.
    pub(super) recovered: bool,
    /// The first attempt signed CCH, so recovery must re-sign it.
    pub(super) cch: bool,
    /// The tool aliases of the request, shared with the response relay and, for a
    /// thread turn, with the thread alias store.
    pub(super) reverse: Arc<alias::Reverse>,
    pub(super) continuity: session::Continuity,
    /// Set for a thread turn whose aliases its continuation may need.
    pub(super) thread: Option<thread::Thread>,
    pub(super) fast: bool,
    /// The body asks the upstream to stream.
    pub(super) stream: bool,
}

/// `config.NormalizeClaudeFingerprintProfile`: unknown values are the default ("").
fn normalize_fingerprint_profile(raw: &str) -> &'static str {
    match raw.trim().go_lower().as_str() {
        "claude-code-cli" | "oauth-cli" => "claude-code-cli",
        _ => "",
    }
}

/// `isKimiMessagesUpstream`: a Kimi credential, or Kimi's API host.
fn kimi_upstream(provider: &str, base_url: &str) -> bool {
    let provider = provider.trim().go_lower();
    if matches!(provider.as_str(), "kimi" | "kimi-ai" | "kimi.ai" | "kimi.com") {
        return true;
    }
    url::Url::parse(base_url.trim()).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.kimi.com") || h.eq_ignore_ascii_case("api.kimi.ai"))
    })
}

/// `thinking.ParseSuffix`: `model(level)` → `model`.
pub(super) fn base_model(model: &str) -> String {
    crate::thinking::parse_suffix(model).model_name
}

impl<'a> Ctx<'a> {
    pub(super) fn new(
        exec: &ClaudeExecutor,
        credential: &'a Credential,
        (model, resolved_model, execution_session): AttemptFacts<'_>,
        cfg: &Config,
        delegation: Delegation,
    ) -> Self {
        let settings = Settings::from_config(cfg);
        let attr = |k: &str| credential.attributes.get(k).map(String::as_str).unwrap_or_default();
        let api_key = if attr("api_key").is_empty() {
            credential.str("access_token").unwrap_or_default().to_owned()
        } else {
            attr("api_key").to_owned()
        };
        let base_url = if attr("base_url").is_empty() {
            exec.base_url.clone()
        } else {
            attr("base_url").trim_end_matches('/').to_owned()
        };
        let oauth_token = api_key.contains("sk-ant-oat");
        // claudeFingerprintProfileFromConfig: the credential's own value, else the key's.
        let own = Some(attr("fingerprint_profile"))
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                ["fingerprint_profile", "fingerprint-profile"]
                    .iter()
                    .filter_map(|k| credential.str(k))
                    .find(|s| !s.trim().is_empty())
            })
            .map(normalize_fingerprint_profile)
            .unwrap_or_default();
        let profile = if own.is_empty() {
            settings
                .key_for(&api_key, attr("base_url"))
                .map(|k| normalize_fingerprint_profile(&k.fingerprint_profile))
                .unwrap_or_default()
        } else {
            own
        };
        let api_key_kind = attr("auth_kind") == "apikey";
        let bearer = oauth_token || (!api_key_kind && attr("api_key").trim().is_empty());
        let base = base_model(model);
        // Go `cliproxyauth.ResolvedModelInfo(req)`, bound by dispatch per attempt.
        let resolved = resolved_model.map(|r| crate::thinking::ModelCaps::from(&r.info));
        Self {
            credential,
            first_party: tokens::first_party(&base_url),
            proxy: Proxy::effective(credential, cfg),
            handshake: crate::tls::handshake_timeout(cfg),
            upstream_model: delegation.upstream_model.map_or_else(|| base.clone(), |f| f(&base)),
            kimi: kimi_upstream(&credential.provider, &base_url),
            log_provider: delegation.request_log_provider.unwrap_or("claude"),
            contract: false,
            resend: None,
            execution: session::normalize(execution_session.unwrap_or_default()),
            is_compat: resolved_model.is_some_and(|r| r.is_compat()),
            codex: crate::wire_codex_client::Settings::from_config(cfg),
            payload_rules: crate::payload::Rules::of(cfg),
            resolved,
            base_model: base,
            cli_profile: oauth_token || profile == "claude-code-cli",
            oauth_token,
            bearer,
            settings,
            api_key,
            base_url,
            today: String::new(),
            thread_aliases: if delegation.request_log_provider.is_some() {
                exec.delegated_thread_aliases.clone()
            } else {
                exec.thread_aliases.clone()
            },
            catalog: ck_config::model_catalog::catalog(cfg),
        }
        .with_today(credential, chrono::Utc::now())
    }

    /// What a completed response of `prepared` records.
    pub(super) fn completion(&self, prepared: &mut Prepared) -> Completion {
        Completion {
            continuity: prepared.continuity.clone(),
            thread: prepared
                .thread
                .take()
                .map(|thread| (thread, prepared.reverse.clone(), self.thread_aliases.clone())),
        }
    }

    /// `claudeCodeTimezone`: credential `timezone`, then header defaults, else local.
    fn with_today(mut self, credential: &Credential, now: chrono::DateTime<chrono::Utc>) -> Self {
        // Go's tests swap the clock (`claudeCodeCurrentTimeFunc`); so do these.
        #[cfg(test)]
        let now = tests::clock().unwrap_or(now);
        let own = credential
            .attributes
            .get("timezone")
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let zone = own
            .or_else(|| {
                credential
                    .str("timezone")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| self.settings.header_defaults.timezone.trim().to_owned());
        self.today = if matches!(zone.as_str(), "UTC" | "Etc/UTC") {
            now.format("%Y-%m-%d").to_string()
        } else {
            now.with_timezone(&chrono::Local).format("%Y-%m-%d").to_string()
        };
        #[cfg(test)]
        if let Some(today) = tests::pinned_today() {
            self.today = today;
        }
        self
    }

    /// `helps.ApplyRequestThinking` with provider `claude`.
    pub(super) fn apply_thinking(&self, req: &Input<'_>, body: String) -> Result<String, ExecError> {
        use crate::thinking::{RequestThinking, apply_request_thinking};
        apply_request_thinking(
            &RequestThinking {
                payload: Some(req.body),
                original: Some(req.original_body),
                model: req.model,
                from: req.source_format.as_str(),
                to: Format::Claude.as_str(),
                provider: "claude",
                resolved: self.resolved.as_ref().map(Some),
                has_request_transformer: req.transformed,
                updates_changed: false,
            },
            body.as_bytes().to_vec(),
        )
        .map(text)
        .map_err(|e| {
            if e.code.is_some() {
                ExecError::local(e.status(), FailureScope::Request, e.message)
            } else {
                plain_error(e.message)
            }
        })
    }

    /// Whether the content normalizers run: on the `execute` path, and on the contract path
    /// for a request the cloak or the Claude Code identity shapes, which is prepared as
    /// the `execute` path prepares it. Any other contract request goes upstream as the fence
    /// accepted it, and the official API judges the rest: no forced-tool or sampling rewrite,
    /// no signature sanitizing, no proxy-owned prefix recovery and no Kimi attribution
    /// stripping. The cache rewrites, which change only the caller's cost, run on both.
    pub(crate) fn legacy_body(&self) -> bool {
        !self.contract
    }

    /// Native GLM API-key Messages keeps its own effort precedence. Cloaked requests keep
    /// the `execute` path's normalizer; other contract requests run it only for a model suffix.
    pub(crate) fn legacy_thinking(&self, req: &Input<'_>) -> bool {
        let (model, suffix) = crate::thinking::split_suffix(req.model);
        if suffix.is_none()
            && req.source_format == Format::Claude
            && !self.bearer
            && !self.first_party
            && crate::thinking::glm::is_model(model)
            && !self.may_cloak()
            && !detect::detect(req.headers, &utf8(req.original_body), false, &self.settings).confirmed
        {
            return false;
        }
        !self.contract || suffix.is_some()
    }

    /// Whether the cloak may shape this credential's requests (one the detection does not
    /// confirm as Claude Code), or the Claude Code identity applies. Such a request is
    /// prepared from the client's own body on the execution contract too.
    pub(crate) fn may_cloak(&self) -> bool {
        self.cli_profile || self.wire_policy(false).0
    }

    /// `resolveClaudeWirePolicy`: (cloak, strict, sensitive words, cache user id).
    pub(super) fn wire_policy(&self, confirmed: bool) -> (bool, bool, Vec<String>, bool) {
        let attr = |k: &str| {
            let a = self.credential.attributes.get(k).map(|s| s.trim()).unwrap_or_default();
            if a.is_empty() {
                self.credential.str(k).unwrap_or_default().trim().to_owned()
            } else {
                a.to_owned()
            }
        };
        let attr_mode = attr("cloak_mode");
        let attr_strict = attr("cloak_strict_mode").eq_ignore_ascii_case("true");
        let attr_words: Vec<String> = Some(attr("cloak_sensitive_words"))
            .filter(|s| !s.is_empty())
            .map(|s| s.split(',').map(|w| w.trim().to_owned()).collect())
            .unwrap_or_default();
        let attr_cache = attr("cloak_cache_user_id").eq_ignore_ascii_case("true");
        let mut mode = if self.settings.disable_cloak_mode {
            "never".to_owned()
        } else {
            "auto".to_owned()
        };
        let (mut strict, mut words, mut cache) = (attr_strict, attr_words.clone(), attr_cache);
        if !attr_mode.is_empty() {
            mode = attr_mode.clone();
        }
        let base = self
            .credential
            .attributes
            .get("base_url")
            .map(String::as_str)
            .unwrap_or_default();
        let key_cloak = self.settings.key_for(&self.api_key, base).and_then(|k| k.cloak.clone());
        if let Some(c) = &key_cloak {
            if !c.mode.trim().is_empty() {
                mode = c.mode.trim().to_owned();
            }
            strict |= c.strict_mode;
            if !c.sensitive_words.is_empty() {
                words = c.sensitive_words.clone();
            }
            if let Some(v) = c.cache_user_id {
                cache = v;
            }
        }
        let configured =
            key_cloak.is_some() || !attr_mode.is_empty() || attr_strict || !attr_words.is_empty() || attr_cache;
        let mut cloak = (self.cli_profile || configured) && !confirmed;
        if !confirmed {
            match mode.trim().go_lower().as_str() {
                "always" => cloak = true,
                "never" => cloak = false,
                _ => {}
            }
        }
        (cloak, strict, words, cache)
    }

    /// Go `derived_session_id` metadata, as the server's `session.Enrich` set it.
    pub(super) fn derived_session(&self, req: &Input<'_>) -> String {
        req.derived_session.unwrap_or_default().to_owned()
    }

    pub(super) fn rebuild_mid_system(&self) -> bool {
        self.credential
            .attributes
            .get("rebuild_mid_system_message")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
            || self
                .settings
                .key_for(
                    &self.api_key,
                    self.credential
                        .attributes
                        .get("base_url")
                        .map(String::as_str)
                        .unwrap_or_default(),
                )
                .is_some_and(|k| k.rebuild_mid_system_message)
    }

    /// `upstream.claude.tool-search` of this run's config snapshot: Go pins it in the
    /// request context, so the fallback and both translations agree across a reload.
    pub(super) fn tool_search(&self) -> bool {
        self.settings.tool_search
    }

    pub(super) fn supports_native_tool_search(&self) -> bool {
        supports_native_tool_search(&self.settings, self.credential, &self.upstream_model)
    }

    /// `applyNativeToolSearchFallback`: a Responses request with tool_search whose
    /// credential cannot use native tool search loses it before translation, so it
    /// translates as it did before tool_search support.
    pub(super) fn tool_search_fallback(&self, req: &mut ExecRequest) {
        if req.source_format != Format::OpenAIResponse
            || !self.tool_search()
            || !(tool_search::has(&req.body) || tool_search::has(&req.original_body))
            || self.supports_native_tool_search()
        {
            return;
        }
        if let Some(body) = tool_search::stripped(&req.body) {
            req.body = body;
        }
        if let Some(body) = tool_search::stripped(&req.original_body) {
            req.original_body = body;
        }
        tracing::debug!(
            "claude executor: native tool search unavailable, removed tool_search from request (model={})",
            self.upstream_model
        );
    }

    /// `ensureModelMaxTokens` without its 1024 fallback: no guessed limit is sent.
    pub(super) fn ensure_max_tokens(&self, body: String) -> String {
        default_max_tokens(body, || execute::max_tokens_for(&self.catalog, &self.base_model))
    }
}
