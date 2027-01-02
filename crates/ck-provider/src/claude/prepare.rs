//! Messages and count_tokens request preparation.

use super::*;

impl<'a> Ctx<'a> {
    // ponytail: every rewrite that changes the body still returns a new copy of it, so a
    // cloaked 1.9 MB request allocates 32 buffers of 256 KiB or more and peaks at 5.1x its
    // body (alloc.cloak.* in bench/budgets.txt). Recording the edits from one walk and
    // splicing them into one output, as signals.rs does for cache_control, is the way to
    // the 3x target.
    pub(super) async fn prepare_messages(
        &self,
        req: &Input<'_>,
        translated: &[u8],
        original_translated: &[u8],
        upstream_stream: bool,
    ) -> Result<Prepared, ExecError> {
        let original = utf8(req.original_body);
        let detection = detect::detect(req.headers, &original, false, &self.settings);
        let confirmed = detection.confirmed;
        let session_id = self.messages_session(req, &original, confirmed);
        let mut body = self.upstream_form(req, utf8(translated).into_owned())?;
        let (cloaked, strict, words, cache_user_id) = self.wire_policy(confirmed);
        let cch = signing::enabled(&self.api_key, self.cli_profile, self.first_party);
        // v8.0.27 (eb6a768): the caller owns every breakpoint in explicit cache mode.
        let explicit = cloak::explicit_cache_mode(&[&original, &utf8(req.body), &body]);
        let probe_before = signals::probe_or_helper(&body);
        let mut continuity = session::Continuity::default();
        if cloaked {
            if !strict && let Some(message) = cloak::invalid_system_block(&body) {
                return Err(ExecError::local(400, FailureScope::Request, message));
            }
            (body, continuity) = self.cloak_system(req.headers, body, &session_id, probe_before, strict, explicit);
            body = self.cloak_fields(body, probe_before, cache_user_id);
        }
        let probe = probe_before || signals::probe_or_helper(&body);
        let eligible = cloaked && self.first_party;
        let caller_owned_cm = rawjson::get(&body, "context_management").exists();
        let (body, injected_cm, mut diagnostics) =
            self.inject_eligible(body, eligible, probe, &session_id, &continuity);
        let body = self.limit_request(body, eligible, caller_owned_cm, injected_cm, confirmed);
        let reminder = if cch && !cloaked && !confirmed && !explicit {
            cloak::billing_reminder(&body)
        } else {
            None
        };
        let (body, default_hour) = self.cache_policy(req.headers, body, explicit, confirmed, cloaked, probe);
        let body = set_stream_flag(body, req.stream, detection.helper_profile, upstream_stream);
        let thread = thread::Thread::of(&body);
        let (body, reverse) = self.alias_tools(req.principal, body, cloaked, thread.as_ref())?;
        let (mut body, thinking_recovery) = self.identify(body, &session_id, cloaked, &words)?;
        body = self.attribution(req.headers, body, cch, &detection, &continuity, reminder);
        body = self.payload_rewrites(req, body, original_translated, &mut diagnostics)?;
        // Billing reads the original first text. Clean up payload edits before signing.
        if !confirmed {
            body = body::prepare_content(body, self.first_party, translated, default_hour);
        }
        let (body, history_retry) = self.translated_history(req, self.join_turns(body));
        let (body, extra_betas) = self.seal(body, cch, confirmed)?;
        let fast = betas::uses_fast_mode(&body, &betas::requested("", &[]));
        let (headers, order) = self
            .headers(
                req,
                &body,
                &extra_betas,
                upstream_stream,
                false,
                confirmed && !cloaked,
                detection.helper_profile,
                &session_id,
                cloaked,
            )
            .await?;
        let fast = fast || asks_fast(&headers);
        Ok(Prepared {
            body,
            headers,
            order,
            thinking_recovery: thinking_recovery || history_retry,
            recovered: false,
            cch,
            reverse,
            continuity: diagnostics,
            thread,
            fast,
            stream: upstream_stream,
        })
    }

    /// The CLI profile's session ID, else empty.
    fn messages_session(&self, req: &Input<'_>, original: &str, confirmed: bool) -> String {
        if !self.cli_profile {
            return String::new();
        }
        session::agent_session_uuid(
            &session::Inputs {
                headers: req.headers,
                original,
                translated: &utf8(req.body),
                derived: &self.derived_session(req),
                execution: &self.execution,
            },
            confirmed,
        )
    }

    /// The translated body with the upstream's model, thinking and system placement.
    pub(super) fn upstream_form(&self, req: &Input<'_>, mut body: String) -> Result<String, ExecError> {
        body = set_string_if_different(body, "model", &self.upstream_model);
        if self.legacy_thinking(req) {
            body = self.apply_thinking(req, body)?;
        } else {
            body = text(crate::thinking::normalize_wire_efforts(
                body.into_bytes(),
                &self.base_model,
                "claude",
                "claude",
                self.resolved.as_ref(),
            ));
        }
        if self.rebuild_mid_system() {
            body = rebuild_mid_system(&body);
        }
        Ok(body::sanitize_search_history(body))
    }

    /// The cloak's system blocks and billing continuity.
    fn cloak_system(
        &self,
        headers: &http::HeaderMap,
        body: String,
        session_id: &str,
        probe: bool,
        strict: bool,
        explicit: bool,
    ) -> (String, session::Continuity) {
        let mut continuity = session::Continuity::default();
        let mut subagent = false;
        let (mut prev, mut prompt) = (String::new(), String::new());
        if !probe {
            subagent = signals::subagent(headers, &body);
            let (existing_prev, existing_prompt) = signals::billing_tags(&body);
            (prev, prompt, continuity) =
                self.continuity_tags(headers, &body, session_id, &existing_prev, &existing_prompt);
        }
        let version = profile::default_version(&self.settings);
        // 6d57ac9: a session keeps the date of its first request. Without
        // continuity (probes, helpers, no session) the date is today's.
        let date = session::pin_date(&continuity.key, &self.today);
        let body = cloak::install_system(
            body,
            &cloak::SystemPlan {
                strict,
                billing: cloak::Billing {
                    signed: signing::enabled(&self.api_key, self.cli_profile, self.first_party),
                    version: &version,
                    message: "",
                    entrypoint: "cli",
                    workload: "",
                    subagent,
                    prev_req: &prev,
                    prompt_id: &prompt,
                    human_turn: !probe && !subagent,
                },
                date: &date,
                explicit,
            },
        );
        (body, continuity)
    }

    /// The cloak's fallbacks, thinking display and user ID.
    fn cloak_fields(&self, mut body: String, probe: bool, cache_user_id: bool) -> String {
        let model = rawjson::string(&body, "model").trim().go_lower();
        if cloak::is_opus55(&model) && !probe && !rawjson::get(&body, "fallbacks").exists() {
            body = rawjson::set_raw(&body, "fallbacks", r#"[{"model":"claude-opus-4-8"}]"#);
        }
        if cloak::is_fable51(&model) && !probe && !rawjson::get(&body, "fallbacks").exists() {
            body = rawjson::set_raw(&body, "fallbacks", r#"[{"model":"claude-opus-5"}]"#);
        }
        if !probe {
            body = cloak_thinking_display(body);
        }
        if !self.cli_profile && needs_fake_user_id(&body) {
            // Go `injectFakeUserID`.
            let user_id = if cache_user_id {
                session::cached_user_id(&self.api_key, || {
                    cloak::fake_user_id(&session::cached_session_id(&self.api_key))
                })
            } else {
                cloak::fake_user_id(&session::cached_session_id(&self.api_key))
            };
            body = rawjson::set_str(&body, "metadata.user_id", &user_id);
        }
        body
    }

    /// The members a cloaked request to Anthropic gets: context management and, for the CLI
    /// profile, diagnostics. Returns whether context management was added and the continuity
    /// a completed response records.
    fn inject_eligible(
        &self,
        mut body: String,
        eligible: bool,
        probe: bool,
        session_id: &str,
        continuity: &session::Continuity,
    ) -> (String, bool, session::Continuity) {
        let mut injected_cm = false;
        let mut diagnostics = session::Continuity::default();
        if continuity.initialized {
            diagnostics = continuity.clone();
        }
        if eligible {
            if let Some(updated) = cloak::inject_context_management(&body) {
                body = updated;
                injected_cm = true;
            }
            if self.cli_profile && !probe {
                if !continuity.initialized {
                    let begun = session::begin(&self.continuity_identity(), session_id, false, "");
                    diagnostics = begun;
                    diagnostics.initialized = !diagnostics.key.is_empty();
                }
                if diagnostics.initialized || !diagnostics.key.is_empty() {
                    body = inject_diagnostics(&body, &diagnostics.previous_message_id);
                }
            }
        }
        (body, injected_cm, diagnostics)
    }

    /// `max_tokens`, and the values the API would refuse beside a forced tool, context
    /// management or each other.
    fn limit_request(
        &self,
        mut body: String,
        eligible: bool,
        caller_owned_cm: bool,
        injected_cm: bool,
        confirmed: bool,
    ) -> String {
        body = self.ensure_max_tokens(body);
        // The contract's fence refuses a forced tool with manual thinking instead.
        if self.legacy_body() {
            body = disable_thinking_if_tool_choice_forced(body);
        }
        body = cloak::reconcile_context_management(body, eligible, caller_owned_cm, injected_cm);
        // Any other request keeps the client's values; the API answers an invalid pair itself.
        if self.legacy_body() {
            body = normalize_sampling(body, confirmed);
        }
        body
    }

    /// Place breakpoints and decide whether unspecified TTLs default to an hour.
    fn cache_policy(
        &self,
        headers: &http::HeaderMap,
        body: String,
        explicit: bool,
        confirmed: bool,
        cloaked: bool,
        probe: bool,
    ) -> (String, bool) {
        let (body, cpa_owns_cache) = if confirmed {
            (body, false)
        } else {
            cloak::place_cache(body, explicit, cloaked)
        };
        // `prompt_cache_options` is the gateway's own member, never Anthropic's.
        let body = cloak::strip_prompt_cache_options(body);
        let default_hour = cpa_owns_cache
            && self.cli_profile
            && !probe
            && (!signals::subagent(headers, &body) || signals::subagent_requests_1h(headers, &body));
        (body, default_hour)
    }

    /// The tool aliases of a cloaked CLI-profile request, and the body that carries them.
    fn alias_tools(
        &self,
        principal: &str,
        mut body: String,
        cloaked: bool,
        thread: Option<&thread::Thread>,
    ) -> Result<(String, Arc<alias::Reverse>), ExecError> {
        let mut reverse = Arc::default();
        if self.cli_profile && cloaked {
            // `prepareClaudeOAuthToolNamesForRequest`: a continuation without tools
            // reuses its thread's aliases and is sent as is.
            if let Some(restored) = thread.and_then(|thread| self.thread_aliases.for_continuation(thread, &body)) {
                reverse = restored?;
            } else {
                let secret = Some(principal.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(alias::DEFAULT_SECRET);
                let aliases;
                (body, aliases) = alias::remap(&body, secret);
                reverse = Arc::new(aliases);
            }
        }
        Ok((body, reverse))
    }

    /// Shaped requests opt into the same history binding for generation and counting.
    pub(super) fn prepare_history(&self, body: String) -> (String, bool) {
        if self.legacy_body() {
            let body = sanitize_for_upstream(body, &self.base_model, self.is_compat);
            return enable_prefix_drop(body, &self.base_model);
        }
        (body, false)
    }

    /// Translated clients cannot set binding policy. Check after payload rules so the
    /// operator can. Relays may reject the beta, and a request that leaves the thinking mode
    /// to the model cannot carry the policy: both only retry on a history error.
    pub(super) fn translated_history(&self, req: &Input<'_>, body: String) -> (String, bool) {
        if self.legacy_body() || self.bearer || req.client_format == Format::Claude || !body::unbound_thinking(&body) {
            return (body, false);
        }
        if self.first_party && body::adaptive(&body) {
            (body::with_prefix_drop(&body), false)
        } else {
            (body, true)
        }
    }

    /// The CLI identity and the cloak's word obfuscation. Also says whether a rejected
    /// thinking history may be dropped once.
    fn identify(
        &self,
        body: String,
        session_id: &str,
        cloaked: bool,
        words: &[String],
    ) -> Result<(String, bool), ExecError> {
        let (mut body, thinking_recovery) = self.prepare_history(body);
        if self.cli_profile {
            body = self.apply_identity(&body, session_id)?;
        }
        if cloaked
            && !words.is_empty()
            && let Some(m) = cloak::SensitiveWords::new(words)
        {
            body = m.obfuscate(&body);
        }
        Ok((body, thinking_recovery))
    }

    /// The billing block a signed request needs; Kimi's loses the Claude Code one.
    fn attribution(
        &self,
        headers: &http::HeaderMap,
        mut body: String,
        cch: bool,
        detection: &detect::Detection,
        continuity: &session::Continuity,
        reminder: Option<String>,
    ) -> String {
        if cch {
            let fallback = if !detection.helper_profile || rawjson::get(&body, "system").exists() {
                self.fallback_billing(headers, &body, detection, continuity, reminder)
            } else {
                String::new()
            };
            body = signing::placeholder(body, &fallback);
        }
        if self.kimi && !self.cli_profile && self.legacy_body() {
            // stripDefaultKimiClaudeCodeAttribution: Kimi reads the block as prompt text. A
            // request nothing shapes keeps it: no caller content is deleted there.
            body = strip_attribution_system(&body);
        }
        body
    }

    /// The `requests.payload` rules; a rule that touches `diagnostics` also drops the
    /// continuity they came from.
    fn payload_rewrites(
        &self,
        req: &Input<'_>,
        mut body: String,
        original_translated: &[u8],
        diagnostics: &mut session::Continuity,
    ) -> Result<String, ExecError> {
        // Apply the payload rules once. The baseline carries the same default `max_tokens`
        // as the prepared body so a rule cannot replace the configured or registered
        // limit with a default.
        let baseline = utf8(original_translated);
        let baseline = if rawjson::get(&baseline, "max_tokens").exists() {
            baseline
        } else {
            std::borrow::Cow::Owned(self.ensure_max_tokens(baseline.into_owned()))
        };
        let (edited, touched) = crate::payload::apply_tracked(
            &self.payload_rules,
            &crate::payload::Request {
                target_executor: "claude",
                model: &self.base_model,
                requested_model: req.requested_model,
                protocol: Format::Claude.as_str(),
                from_protocol: req.client_format.as_str(),
                root: "",
                original: baseline.as_bytes(),
                request_path: req.request_path,
                headers: Some(req.headers),
            },
            body.into_bytes(),
            &["diagnostics"],
        )?;
        body = text(crate::thinking::normalize_after_payload_rules(
            &self.payload_rules,
            edited,
            &self.base_model,
            "claude",
            "claude",
            || self.resolved.as_ref(),
        ));
        if touched.contains("diagnostics") {
            *diagnostics = session::Continuity::default();
        }
        // The fence admitted a limit a payload default rule might set (`payload_max_tokens`);
        // these rules saw the real body, and nothing guesses one when they did not set it.
        if self.first_party
            && !rawjson::get(&body, "max_tokens").exists()
            && execute::payload_max_tokens(&self.payload_rules, &self.base_model, req.headers).is_some()
        {
            return Err(ExecError::local(400, FailureScope::Request, "max_tokens is required"));
        }
        Ok(body)
    }

    /// The last rewrites before sending: the betas the body names, the signature over the
    /// final bytes and the mid-system check.
    fn seal(&self, body: String, cch: bool, confirmed: bool) -> Result<(String, Vec<String>), ExecError> {
        let (extra_betas, stripped) = extract_betas(body, false);
        let mut body = cloak::compaction::refuse_context(cloak::strip_prompt_cache_options(stripped))?;
        if cch {
            body = signing::sign(body)
                .map_err(|e| ExecError::local(500, FailureScope::Request, format!("sign Claude CCH: {e}")))?;
        }
        validate_mid_system(&body, confirmed, self.first_party)?;
        Ok((body, extra_betas))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn headers(
        &self,
        req: &Input<'_>,
        body: &str,
        extra_betas: &[String],
        stream: bool,
        count_tokens: bool,
        confirmed: bool,
        helper: bool,
        session_id: &str,
        cloak: bool,
    ) -> Result<(Vec<(String, String)>, Vec<String>), ExecError> {
        let cpa_session = crate::session::cpa_session_id(req.session).unwrap_or_default();
        // Only a fingerprinted request replaces the caller's Claude identity.
        // Ordinary API-key requests use cooker and do not consult the refused-version policy.
        if self.cli_profile || cloak {
            profile::note_refused(self.credential, req.headers, &self.settings);
        }
        // Go: stabilizeDeviceProfile && confirmedClaudeCode.
        let device_profile = (self.settings.header_defaults.stabilize_device_profile && confirmed)
            .then(|| profile::resolve(&self.credential.id, &self.api_key, req.headers, &self.settings));
        // Go `applyClaudeHeaders`, after the device profile and the passthrough
        // return: without a session, the key's cached session ID.
        let cached_session_id = if headers::needs_cached_session(self.cli_profile || cloak, confirmed, session_id) {
            session::cached_session_id(&self.api_key)
        } else {
            String::new()
        };
        let mut h = headers::build(&headers::Plan {
            api_key: &self.api_key,
            bearer: self.bearer,
            first_party: self.first_party,
            count_tokens,
            stream,
            extra_betas,
            body,
            incoming: req.headers,
            confirmed,
            helper,
            cli_fingerprint: self.cli_profile || cloak,
            use_oauth_betas: self.cli_profile,
            session_id,
            settings: &self.settings,
            attributes: &self.credential.attributes,
            cpa_session: &cpa_session,
            device_profile,
            cached_session_id: &cached_session_id,
            official: self.contract,
        });
        betas::with_compaction(&mut h, req.compaction);
        Ok(headers::wire(h, self.first_party, count_tokens))
    }
}

/// Execute only: ExecuteStream forwards the body's own `stream` field.
fn set_stream_flag(mut body: String, client_stream: bool, helper: bool, upstream_stream: bool) -> String {
    let stream_field = rawjson::get(&body, "stream");
    if !client_stream && (!helper || stream_field.exists() || upstream_stream) {
        let want = if upstream_stream { "true" } else { "false" };
        if stream_field.json() != want {
            body = rawjson::set_raw(&body, "stream", want);
        }
    }
    body
}

fn asks_fast(headers: &[(String, String)]) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("anthropic-beta") && v.split(',').any(|b| b.trim() == betas::FAST_MODE))
}
