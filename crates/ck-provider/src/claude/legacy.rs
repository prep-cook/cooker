//! The old route, which only Kimi's delegation still takes.

use super::*;

impl ClaudeExecutor {
    /// The old route, which only Kimi's delegation still takes: every Claude request runs on the
    /// contract path (`claude/execute.rs`). Everything only it reaches goes with it: `run`,
    /// `generate_with`, `count_tokens`, the `translate` module, `crate::xlate::pair` and the
    /// `UsageSink::response_*` calls.
    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        self.execute_delegated(credential, req, cfg, Delegation::default())
            .await
    }

    /// [`Self::execute`] on behalf of a delegating executor.
    pub async fn execute_delegated(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        delegation: Delegation,
    ) -> Result<ExecResponse, ExecError> {
        tracing::trace!(target: "cpa_latency", stage = "executor");
        // Go executorForAuth: an API-key credential runs with cfg.ForAPIKey(), which
        // zeroes the v8 OAuth-only provider settings.
        let scoped = if crate::registry::dynamic::auth_kind(credential) == Some("apikey") {
            cfg.for_api_key()
        } else {
            std::borrow::Cow::Borrowed(cfg)
        };
        let cfg = &*scoped;
        // Go never checks for a token here: an empty key counts locally, or reaches the
        // upstream unauthenticated and gets its answer.
        let mut req = req;
        if req.operation == Operation::Generate {
            if let Err(e) = crate::antigravity_compaction::expand_request(&mut req, "claude") {
                // Go rejects the capsule before it creates the usage reporter.
                req.usage.discard();
                return Err(crate::gemini::status_err(400, e));
            }
            if req.alt.as_deref() == Some("responses/compact")
                || crate::antigravity_compaction::has_trigger(&req.body)
                || crate::antigravity_compaction::has_trigger(&req.original_body)
            {
                // Messages has no native compaction, and the gateway writes no summary in its
                // place (owner question 7): refused before any upstream call, as the
                // contract's fence refuses it.
                req.usage.discard();
                return Err(ExecError::local(400, FailureScope::Request, execute::NO_COMPACT));
            }
        }
        // Boxed: a request future of about 10 KB inline in every caller's state (the
        // dispatch loop, Home, the WebSocket session) overflowed a 2 MiB worker stack in
        // debug builds.
        Box::pin(self.run(credential, req, cfg, delegation)).await
    }

    /// One Execute / ExecuteStream / CountTokens.
    pub(super) async fn run(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
        delegation: Delegation,
    ) -> Result<ExecResponse, ExecError> {
        if req.response_format != Format::Claude && crate::xlate::pair(req.response_format, Format::Claude).is_none() {
            return Err(ExecError::local(
                501,
                FailureScope::Request,
                "Claude response translation pair is not registered",
            ));
        }
        let attempt = (
            req.model.as_str(),
            req.resolved_model.as_ref(),
            req.execution_session.as_deref(),
        );
        let ctx = Ctx::new(self, credential, attempt, cfg, delegation);
        match req.operation {
            Operation::Generate => self.generate(ctx, req).await,
            Operation::CountTokens => self.count_tokens(ctx, req, delegation.count_upstream).await,
        }
    }

    /// Execute / ExecuteStream around the compat thinking replay: restore before
    /// translation; `generate_with` clears applied replay the upstream rejected.
    pub(super) async fn generate(&self, ctx: Ctx<'_>, mut req: ExecRequest) -> Result<ExecResponse, ExecError> {
        ctx.tool_search_fallback(&mut req);
        let attr = |k: &str| ctx.credential.attributes.get(k).map(String::as_str).unwrap_or_default();
        let gate = replay::Gate {
            credential: ctx.credential,
            api_key: &ctx.api_key,
            base_url: attr("base_url"),
            base_model: &ctx.base_model,
            is_compat: ctx.is_compat,
            oauth_token: ctx.oauth_token,
        };
        let scope = replay::prepare(&self.replay, &gate, &Input::of(&req)).map(|(scope, body)| {
            if let Some(body) = body {
                req.body = body;
            }
            scope
        });
        let result = self.generate_with(ctx, req, scope.as_ref()).await;
        match (result, scope) {
            // wrapClaudeThinkingReplayStream wraps the stream ExecuteStream returns,
            // after translation.
            (Ok(mut response), Some(scope)) => {
                match response.body {
                    ResponseBody::Stream(events) => response.body = ResponseBody::Stream(scope.wrap(events)),
                    body => response.body = body,
                }
                Ok(response)
            }
            (result, _) => result,
        }
    }

    async fn generate_with(
        &self,
        ctx: Ctx<'_>,
        req: ExecRequest,
        replay: Option<&replay::Scope>,
    ) -> Result<ExecResponse, ExecError> {
        let upstream_stream = req.stream || req.response_format != Format::Claude;
        // reporter.SetUpstreamModel when the delegation renames the model.
        if ctx.upstream_model != ctx.base_model {
            req.usage.upstream_model(&ctx.upstream_model);
        }
        let tool_search = ctx.tool_search();
        let translated = translate::request(&req, ctx.codex, &ctx.base_model, ctx.is_compat, tool_search)?;
        let original_translated = translate::original(
            &req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
        )?;
        tracing::trace!(target: "cpa_latency", stage = "translated");
        let mut prepared = ctx
            .prepare_messages(&Input::of(&req), &translated, &original_translated, upstream_stream)
            .await?;
        drop(original_translated);
        // Only a translated client needs the translation again, for its response; a
        // Claude client's copy would otherwise wait out the upload and the upstream's
        // time to first byte.
        let translated = if req.response_format == Format::Claude {
            drop(translated);
            Bytes::new()
        } else {
            translated
        };
        // reporter.SetTranslatedReasoningEffort on the body sent upstream.
        if req.usage.enabled() {
            req.usage.request(Format::Claude, prepared.body.as_bytes());
        }
        if req.usage.wants_claude_cache()
            && let Some(telemetry) = telemetry::collect(&ctx, &Input::of(&req), &prepared)
        {
            req.usage.claude_cache(telemetry);
        }
        let response = self
            .send(
                &ctx,
                &mut prepared,
                "/v1/messages",
                Some(&req.usage),
                req.capture(),
                replay,
            )
            .await;
        if prepared.recovered {
            // The final attempt, not the rejected first body, owns final-wire usage.
            if req.usage.enabled() {
                req.usage.request(Format::Claude, prepared.body.as_bytes());
            }
            if req.usage.wants_claude_cache()
                && let Some(telemetry) = telemetry::collect(&ctx, &Input::of(&req), &prepared)
            {
                req.usage.claude_cache(telemetry);
            }
        }
        let response = response.inspect_err(|error| {
            // shouldClearKimiThinkingReplayAfterError: an upstream rejection of applied replay.
            if let Some(scope) = replay.filter(|s| s.applied)
                && replay::upstream_rejects(error)
            {
                scope.clear();
            }
        })?;
        let reverse = prepared.reverse.clone();
        let completion = ctx.completion(&mut prepared);
        let request_id = header_value(&response.headers, "request-id");
        let fast = ctx.first_party && prepared.fast;
        let wrap = |e| fast_request_error(fast, e);
        let body = match response.body {
            ResponseBody::Stream(raw) if upstream_stream && req.stream && req.operation == Operation::Generate => {
                let done: stream::OnComplete = Box::new(move |message_id| {
                    completion.complete(&message_id, &request_id);
                });
                // ExecuteStream publishes through its stream buffer only (no
                // EnsurePublished): a stream that never carried usage records nothing.
                req.usage.usage_required();
                let (usage, capture) = (req.usage.clone(), req.capture().clone());
                let relayed = if req.response_format == Format::Claude {
                    stream::relay(raw, reverse, done, Some(usage), capture)
                } else {
                    stream::relay_translated(raw, reverse, done, Some(usage), capture)
                };
                ResponseBody::Stream(relayed.map(move |r| r.map_err(|e| fast_request_error(fast, e))).boxed())
            }
            ResponseBody::Stream(raw) => {
                let capture = req.capture();
                let data = collect(raw).await.map_err(|e| {
                    capture_error(capture, &e);
                    wrap(e)
                })?;
                capture.record(CaptureEvent::ResponseChunk(&data));
                if upstream_stream {
                    // Translated Execute publishes with streamUsage.Publish only: no usage
                    // seen, no record. A restore failure below keeps the usage seen so far
                    // (streamUsage.PublishFailure), which the server does for Claude.
                    req.usage.usage_required();
                    stream::validate_buffered(&data).map_err(|e| {
                        capture_error(capture, &e);
                        wrap(e)
                    })?;
                    let id = stream::buffered_message_id(&data);
                    if !id.is_empty() {
                        completion.complete(&id, &request_id);
                    }
                    let mut out = Vec::with_capacity(data.len());
                    for (i, line) in data.split(|b| *b == b'\n').enumerate() {
                        if i > 0 {
                            out.push(b'\n');
                        }
                        // ObserveResponseModel and ObserveClaudeStream, before restore.
                        req.usage.response_line(Format::Claude, line);
                        out.extend_from_slice(&stream::restore_line(line, &reverse).map_err(|m| {
                            let error =
                                plain_error(format!("restore Claude OAuth tool name from streaming response: {m}"));
                            capture_error(capture, &error);
                            wrap(error)
                        })?);
                    }
                    if let Some(scope) = replay {
                        scope.store_response(&out);
                    }
                    ResponseBody::Buffered(Bytes::from(out))
                } else {
                    // ObserveResponseModel and ParseClaudeUsage of the upstream body.
                    req.usage.response_body(Format::Claude, &data);
                    let text = String::from_utf8_lossy(&data).into_owned();
                    let id = rawjson::string(&text, "id").trim().to_owned();
                    completion.complete(&id, &request_id);
                    // A failed restore returns before ParseClaudeUsage: Go's deferred
                    // TrackFailure publishes no tokens. The error is plain (wrapped for a
                    // fast request with the 2xx status), so Go records no status.
                    let restored = alias::restore_response(&text, &reverse).map_err(|m| {
                        let message = format!("restore Claude OAuth tool name from response: {m}");
                        req.usage.publish_failure(0, &message);
                        capture.record(CaptureEvent::ResponseError(&message));
                        wrap(plain_error(message))
                    })?;
                    if let Some(scope) = replay {
                        scope.store_response(restored.as_bytes());
                    }
                    // reporter.Publish(ParseClaudeUsage(data)): native Execute always
                    // publishes, with whatever usage the body carried.
                    req.usage.publish();
                    ResponseBody::Buffered(Bytes::from(restored))
                }
            }
            ResponseBody::Buffered(_) => unreachable!("send returns raw streams"),
        };
        let response = ExecResponse {
            status: response.status,
            headers: response.headers,
            body,
        };
        if req.response_format == Format::Claude {
            return Ok(response);
        }
        // Translated clients: framed events through the registered stream translator.
        let response = match response.body {
            ResponseBody::Buffered(_) => response,
            ResponseBody::Stream(events) => ExecResponse {
                body: ResponseBody::Stream(events),
                ..response
            },
        };
        translate::response(req, translated, response, tool_search).await
    }

    pub(super) async fn count_tokens(
        &self,
        ctx: Ctx<'_>,
        mut req: ExecRequest,
        upstream: bool,
    ) -> Result<ExecResponse, ExecError> {
        ctx.tool_search_fallback(&mut req);
        let translated = translate::request(&req, ctx.codex, &ctx.base_model, ctx.is_compat, ctx.tool_search())?;
        // sdktranslator.TranslateTokenCount(to=claude, responseFormat, count, raw).
        let render = |raw: &[u8]| {
            let count = rawjson::get(&String::from_utf8_lossy(raw), "input_tokens").i64();
            Bytes::from(crate::xlate::translate_token_count(
                req.response_format,
                Format::Claude,
                count,
                raw,
            ))
        };
        let original = translate::count_original(
            &req,
            &translated,
            ctx.codex,
            &ctx.base_model,
            ctx.is_compat,
            ctx.tool_search(),
        )?;
        if !upstream && (ctx.api_key.trim().is_empty() || !ctx.first_party) {
            return Err(crate::pipeline::local_count_refused());
        }
        let mut prepared = ctx.prepare_count(&Input::of(&req), &translated, &original).await?;
        let capture = req.capture();
        let response = self
            .send(&ctx, &mut prepared, "/v1/messages/count_tokens", None, capture, None)
            .await?;
        let body = match response.body {
            ResponseBody::Stream(raw) => collect(raw).await.inspect_err(|e| capture_error(capture, e))?,
            ResponseBody::Buffered(b) => b,
        };
        capture.record(CaptureEvent::ResponseChunk(&body));
        Ok(ExecResponse {
            status: response.status,
            headers: response.headers,
            body: ResponseBody::Buffered(render(&body)),
        })
    }
}
