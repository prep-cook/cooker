//! Buffered generation through the executor.

use super::*;

impl AntigravityExecutor {
    /// The canonical stream accounts the usage in the answer, so the answer carries only
    /// counts the upstream sent, with no zero default.
    pub(crate) async fn execute_reported(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        self.execute_inner(credential, req, cfg, false).await
    }

    pub(super) async fn execute_inner(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        summary: bool,
    ) -> Result<ExecResponse, ExecError> {
        let counting = req.operation == Operation::CountTokens;
        if counting && req.source_format != Format::OpenAIResponse {
            return self.count_tokens(credential, req, cfg).await;
        }
        if !counting && req.stream && req.alt.as_deref() == Some(gemini::COMPACT_ALT) {
            return Err(gemini::status_err(
                400,
                "streaming not supported for /responses/compact",
            ));
        }
        let mut req = req;
        if compaction::has_item(&req.body) {
            let expanded = compaction::expand(&req.body).map_err(|e| gemini::status_err(400, e))?;
            if !req.original_body.is_empty() {
                req.original_body =
                    Bytes::from(compaction::expand(&req.original_body).unwrap_or_else(|_| expanded.clone()));
            }
            req.body = Bytes::from(expanded);
        }
        if counting {
            return self.count_tokens(credential, req, cfg).await;
        }
        let triggered = compaction::has_trigger(&req.body) || compaction::has_trigger(&req.original_body);
        if triggered || (!req.stream && req.alt.as_deref() == Some(gemini::COMPACT_ALT)) {
            return self.compact(credential, req, cfg).await;
        }
        let model = parse_suffix(&req.model).model_name;
        let testing = credential.attributes.contains_key("account_test");
        let waiting = if testing {
            cooldown_key(credential, &model).and_then(|key| {
                let waits = self.cooldowns.lock().unwrap_or_else(PoisonError::into_inner);
                waits.get(&key).copied().map(|until| (key, until))
            })
        } else {
            self.check_cooldown(credential, cfg, &model)?;
            None
        };
        let result = if req.stream {
            self.stream(credential, req, cfg, &model).await
        } else if ag::merges_stream(&model) {
            self.merged(credential, req, cfg, &model, summary).await
        } else {
            self.generate(credential, req, cfg, &model, summary).await
        };
        // Only the wait that preceded this test is answered by its success.
        if result.is_ok()
            && let Some((key, until)) = waiting
        {
            let mut waits = self.cooldowns.lock().unwrap_or_else(PoisonError::into_inner);
            if waits.get(&key) == Some(&until) {
                waits.remove(&key);
            }
        }
        result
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
    ) -> Result<Prepared, ExecError> {
        let (from, to) = (req.source_format, Format::Antigravity);
        req.body = ag::validate_request_signatures(model, from, gemini::original_request(req));
        let resolved = gemini::resolved(req);
        // Go translates the original request once: it is both the payload-rule baseline
        // and, after thinking, the working body.
        let original_translated = self.translate(req, cfg, model)?;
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
    pub(super) fn translate(&self, req: &ExecRequest, cfg: &Config, model: &str) -> Result<Vec<u8>, ExecError> {
        let ctx = RequestCtx { model };
        let client = crate::codex_client::Client::new(&req.headers, cfg);
        let info = req.resolved_model.as_ref().map(|r| &r.info);
        crate::codex_client::translate_request_envelope(
            req.source_format,
            Format::Antigravity,
            &ctx,
            &req.body,
            &client,
            info,
        )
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
        let body = crate::thinking::normalize_after_payload_rules(
            &crate::payload::Rules::of(cfg),
            body,
            model,
            "antigravity",
            PROVIDER,
            || gemini::resolved(req).map(|r| r.caps),
        );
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
        summary: bool,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model)?;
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
        if summary {
            if let Some(usage) = super::stream::reported_usage(&data, true) {
                let mut counts = super::stream::Counts::default();
                counts.merge(&usage);
                req.usage.note_reported(counts.canonical());
            }
            super::compact_count::check_summary(&data)?;
        }
        let out = buffered(&req, &prepared.translated, &data)?;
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
        summary: bool,
    ) -> Result<ExecResponse, ExecError> {
        let prepared = self.prepare_request(credential, &mut req, cfg, model)?;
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
        let mut counts = super::stream::Counts::default();
        let mut pending = Vec::new();
        while let Some(line) = lines.next().await {
            let line = line?;
            if let Some(frame) = gemini::join_payload(&mut pending, &line)
                && let Some(payload) = sse::json_payload(&frame)
            {
                if let Some(error) = gemini::antigravity_error_event(payload, &headers) {
                    req.capture()
                        .record(crate::exec::CaptureEvent::ResponseError(&String::from_utf8_lossy(
                            &error.body,
                        )));
                    return Err(error);
                }
                if let Some(usage) = super::stream::reported_usage(payload, true) {
                    counts.merge(&usage);
                    req.usage.note_reported(counts.canonical());
                }
                // One line per event: a payload sent over several lines has breaks between its members.
                buffer.extend(payload.iter().map(|b| if *b == b'\n' { b' ' } else { *b }));
                buffer.push(b'\n');
            }
            if let Some(accumulator) = accumulator.as_mut() {
                accumulator.observe_sse_line(&line);
            }
        }
        let merged = ag::merge_stream(&buffer);
        if summary {
            super::compact_count::check_summary(&merged)?;
        } else if let Some(message) = unfinished(&merged) {
            req.capture().record(crate::exec::CaptureEvent::ResponseError(message));
            return Err(gemini::status_err(502, message));
        }
        if let Some(accumulator) = accumulator {
            accumulator.commit();
        }
        let merged = self
            .resolve_grounding(credential, cfg, req.source_format, &req, &prepared.translated, merged)
            .await;
        let out = buffered(&req, &prepared.translated, &merged)?;
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Buffered(out),
        })
    }
}

/// Why a merged answer is not a finished one. A blocked prompt has no finish reason of its own.
fn unfinished(merged: &[u8]) -> Option<&'static str> {
    let response = gj::get(merged, "response");
    let finish = response.get("candidates.0.finishReason").bytes();
    (crate::gostr::trim_space(&finish).is_empty() && !sse::prompt_blocked(&response))
        .then_some("Upstream answer ended without a finish reason.")
}
