//! Buffered generation through the executor.

use super::*;

impl AntigravityExecutor {
    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        self.execute_with(credential, req, cfg, false).await
    }

    /// `execute` for the execution contract: the canonical stream accounts the usage in the
    /// answer, so the answer carries only counts the upstream sent, with no Claude
    /// input-token estimate and no zero default.
    pub(crate) async fn execute_reported(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        self.execute_with(credential, req, cfg, true).await
    }

    /// `reported_usage`: the answer's usage holds only counts the upstream sent. Otherwise a
    /// Claude client's answer is presented as Go does: zero defaults and the O200kBase
    /// estimate of the request's input.
    pub(super) async fn execute_with(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        reported_usage: bool,
    ) -> Result<ExecResponse, ExecError> {
        if req.operation == Operation::CountTokens {
            return self.count_tokens(credential, req, cfg).await;
        }
        // Go rejects both of these before it creates the usage reporter.
        if req.stream && req.alt.as_deref() == Some(gemini::COMPACT_ALT) {
            req.usage.discard();
            return Err(gemini::status_err(
                400,
                "streaming not supported for /responses/compact",
            ));
        }
        let mut req = req;
        if compaction::has_item(&req.body) {
            let expanded = match compaction::expand(&req.body) {
                Ok(expanded) => expanded,
                Err(e) => {
                    req.usage.discard();
                    return Err(gemini::status_err(400, e));
                }
            };
            if !req.original_body.is_empty() {
                req.original_body =
                    Bytes::from(compaction::expand(&req.original_body).unwrap_or_else(|_| expanded.clone()));
            }
            req.body = Bytes::from(expanded);
        }
        let triggered = compaction::has_trigger(&req.body) || compaction::has_trigger(&req.original_body);
        if triggered || (!req.stream && req.alt.as_deref() == Some(gemini::COMPACT_ALT)) {
            return self.compact(credential, req, cfg, reported_usage).await;
        }
        let model = parse_suffix(&req.model).model_name;
        self.check_cooldown(credential, cfg, &model)?;
        if req.stream {
            self.stream(credential, req, cfg, &model, reported_usage).await
        } else if ag::merges_stream(&model) {
            self.merged(credential, req, cfg, &model, reported_usage).await
        } else {
            self.generate(credential, req, cfg, &model, reported_usage).await
        }
    }

    /// The request side shared by every generate attempt: signature cleanup of the
    /// original request (which also becomes the working payload), translation with the
    /// attempt's model info, thinking, sensitive words, Gemini signature
    /// cleanup, the replay-history checks and the boundary user turns.
    pub(super) fn prepare_request(
        &self,
        credential: &Credential,
        req: &mut ExecRequest,
        cfg: &Config,
        model: &str,
        envelope_stream: bool,
    ) -> Result<Prepared, ExecError> {
        let (from, to) = (req.source_format, Format::Antigravity);
        req.body = ag::validate_request_signatures(model, from, gemini::original_request(req));
        let resolved = gemini::resolved(req);
        // Go translates the original request once: it is both the payload-rule baseline
        // and, after thinking, the working body.
        let original_translated = self.translate(req, cfg, model, envelope_stream)?;
        // ensureAccessToken's credits lookup, after a translation refusal would have
        // returned (Go f51624aa); every execute path prepares exactly once.
        self.maybe_refresh_credits(credential, cfg);
        let rule_original = rule_original(cfg, &original_translated);
        let mut translated = gemini::apply_thinking(req, original_translated, from, to, PROVIDER, resolved.as_ref())?;
        if let Some(matcher) = self.matcher(cfg) {
            translated = ag::obfuscate_system_instruction(translated, |text| matcher.obfuscate(text));
        }
        translated = ag::sanitize_gemini_signatures(model, translated);
        if req.stream {
            gj::delete(&mut translated, "request.stream");
        }
        req.usage.request(to, &translated);
        let with_credits = credits::requested(credential, cfg)
            .then(|| credits::inject(&translated))
            .flatten();
        // The envelope rewrites what is sent, so a response side that reads the
        // translation needs a buffer of its own.
        let (translated, body) = match (reads_translated(req), with_credits) {
            (true, Some(body)) => (translated, body),
            (true, None) => (translated.clone(), translated),
            (false, body) => (Vec::new(), body.unwrap_or(translated)),
        };
        let (body, replay) = replay::prepare(req, model, body).map_err(|e| gemini::status_err(400, e))?;
        let body = ag::ensure_boundary_user_content(model, body);
        Ok(Prepared {
            translated,
            body,
            rule_original,
            replay,
        })
    }

    /// `TranslateRequestEnvelopeWithCodexMultiAgentV2` of the working payload.
    // ponytail: this runs after Runtime::acquire has prepared the credential, so a request
    // the translator refuses (f51624aa's emptied user turns) can still refresh a stale
    // token first, and a failed refresh answers instead of Go's 400.
    // Upgrade path: a pre-acquire translation check that refuses before credential
    // preparation, as Go translates before ensureAccessToken.
    pub(super) fn translate(
        &self,
        req: &ExecRequest,
        cfg: &Config,
        model: &str,
        stream: bool,
    ) -> Result<Vec<u8>, ExecError> {
        let ctx = RequestCtx {
            model,
            stream,
            tool_search: false,
        };
        let client = crate::codex_client::Client::new(&req.headers, cfg, "", false);
        let info = req.resolved_model.as_ref().map(|r| &r.info);
        gemini::deep_stack(&req.body, || {
            crate::codex_client::translate_request_envelope(
                req.source_format,
                Format::Antigravity,
                &ctx,
                &req.body,
                &client,
                info,
            )
        })
        .map_err(|e| ExecError::local(400, crate::exec::FailureScope::Request, e.to_string()))
    }

    /// `buildRequest` and the send: the envelope, the payload rules on the finished
    /// body (`rule_original` their baseline), the endpoint and Antigravity's headers,
    /// captured as one attempt.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn send(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        model: &str,
        body: Vec<u8>,
        rule_original: &[u8],
        stream: bool,
    ) -> Result<Upstream, ExecError> {
        let token = credential.str("access_token").map(str::trim).unwrap_or_default();
        if token.is_empty() {
            return Err(gemini::status_err(401, "missing access token"));
        }
        let base = ag::base_url(credential);
        let mut url = format!("{base}{}", if stream { ag::STREAM_PATH } else { ag::GENERATE_PATH });
        match gemini::alt(req) {
            Some(alt) => url.push_str(&format!("?$alt={}", crate::gostr::query_escape(alt))),
            None if stream => url.push_str("?alt=sse"),
            None => {}
        }
        let project = auth::project_id(credential);
        if project.is_empty() {
            let mut error = gemini::status_err(400, "antigravity auth missing project_id");
            error.scope = crate::exec::FailureScope::Credential;
            return Err(error);
        }
        let derived = ag::derived_session_id(req.derived_session.as_deref());
        let body = ag::gemini_to_antigravity(model, body, project, &derived);
        let body = ag::finish_request(model, body);
        let body = barrier(model, rule_original).apply(cfg, req, body)?;
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        headers.set("Authorization", format!("Bearer {token}"));
        headers.set("User-Agent", ag::user_agent(credential));
        gemini::set_custom_headers(&mut headers, credential, req);
        let client = self.client(credential, cfg);
        req.usage.mark_sent();
        gemini::send_captured(
            req.capture(),
            credential,
            PROVIDER,
            &client,
            &url,
            headers,
            body.into(),
            stream,
        )
        .await
    }

    /// `Execute` for Gemini-family models: one `generateContent` answer.
    pub(super) async fn generate(
        &self,
        credential: &Credential,
        mut req: ExecRequest,
        cfg: &Config,
        model: &str,
        reported_usage: bool,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model, false)?;
        let accumulator = replay::Accumulator::new(&prepared.replay, &prepared.body);
        let upstream = self
            .send(
                credential,
                &req,
                cfg,
                model,
                prepared.body,
                &prepared.rule_original,
                false,
            )
            .await?;
        let (status, headers) = (upstream.status, upstream.headers.clone());
        let ok = (200..300).contains(&status);
        let limit = if ok { usize::MAX } else { proxy::MAX_ERROR_BODY };
        let data = gemini::read_captured(req.capture(), upstream, limit).await?;
        if !ok {
            let error = upstream_error(status, &headers, data);
            self.observe_rejection(credential, cfg, model, &error);
            replay::clear_on_invalid_signature(&prepared.replay, status, &error.body);
            return Err(error);
        }
        // cacheAntigravityReasoningReplayFromResponse.
        if let Some(mut accumulator) = accumulator
            && !data.is_empty()
        {
            accumulator.observe(&data);
            accumulator.commit();
        }
        let data = self
            .resolve_grounding(
                credential,
                cfg,
                req.source_format,
                &req,
                &prepared.translated,
                data.to_vec(),
            )
            .await;
        req.usage.response_body(Format::Antigravity, &data);
        let out = buffered(&req, &prepared.translated, &data, reported_usage)?;
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Buffered(out),
        })
    }

    /// `executeClaudeNonStream`: the stream endpoint read to its end, its JSON
    /// payloads merged into one answer (`convertStreamToNonStream`).
    pub(super) async fn merged(
        &self,
        credential: &Credential,
        mut req: ExecRequest,
        cfg: &Config,
        model: &str,
        reported_usage: bool,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model, true)?;
        let mut accumulator = replay::Accumulator::new(&prepared.replay, &prepared.body);
        let upstream = self
            .send(
                credential,
                &req,
                cfg,
                model,
                prepared.body,
                &prepared.rule_original,
                true,
            )
            .await?;
        let (status, headers) = (upstream.status, upstream.headers.clone());
        if !(200..300).contains(&status) {
            let data = gemini::read_captured(req.capture(), upstream, proxy::MAX_ERROR_BODY).await?;
            let error = upstream_error(status, &headers, data);
            self.observe_rejection(credential, cfg, model, &error);
            replay::clear_on_invalid_signature(&prepared.replay, status, &error.body);
            return Err(error);
        }
        let mut lines = gemini::captured_lines(proxy::lines(upstream.body, gemini::MAX_LINE), req.capture().clone());
        let mut buffer = Vec::new();
        let mut pending = Vec::new();
        while let Some(line) = lines.next().await {
            let line = line?;
            if let Some(frame) = gemini::join_payload(&mut pending, &line)
                && let Some(payload) = sse::json_payload(&frame)
                && gj::get(payload, "error.code").int() == 403
                && terms_violation(403, payload)
            {
                return Err(upstream_error(403, &headers, Bytes::copy_from_slice(payload)));
            }
            if let Some(accumulator) = accumulator.as_mut() {
                accumulator.observe_sse_line(&line);
            }
            let filtered = sse::filter_sse_usage_metadata(&line);
            if let Some(payload) = sse::json_payload(&filtered) {
                buffer.extend_from_slice(payload);
                buffer.push(b'\n');
            }
        }
        if let Some(accumulator) = accumulator {
            accumulator.commit();
        }
        let merged = ag::merge_stream(&buffer);
        let merged = self
            .resolve_grounding(credential, cfg, req.source_format, &req, &prepared.translated, merged)
            .await;
        req.usage.response_body(Format::Antigravity, &merged);
        let out = buffered(&req, &prepared.translated, &merged, reported_usage)?;
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Buffered(out),
        })
    }
}
