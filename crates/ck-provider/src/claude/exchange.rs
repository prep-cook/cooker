//! One upstream request and its answer.

use super::*;

impl ClaudeExecutor {
    /// Sends one Messages or count_tokens request. `usage` receives Go's TTFT marks
    /// (`TrackHTTPClient`): the round trip starts, then the first raw body byte arrives,
    /// before decoding and for any status.
    // ponytail: Go's http.Client drains up to 2 KiB of a redirect response's body
    // through the tracked transport, so a redirect with a body marks the first byte at
    // that hop; this marks it on the final response only.
    pub(super) async fn send(
        &self,
        ctx: &Ctx<'_>,
        prepared: &mut Prepared,
        path: &str,
        usage: Option<&crate::exec::UsageSink>,
        capture: &CaptureSink,
        replay: Option<&replay::Scope>,
    ) -> Result<RawResponse, ExecError> {
        let (sink, usage) = (usage, usage.filter(|u| u.enabled()));
        let url = format!("{}{path}?beta=true", ctx.base_url);
        let fast = ctx.first_party && prepared.fast;
        // Bytes keeps the original available for a single request-scoped history
        // recovery without copying the body on successful requests.
        let mut body = Bytes::from(std::mem::take(&mut prepared.body));
        let prepared = &mut *prepared;
        let route = |hop: &url::Url| self.hop_route(ctx, &prepared.order, hop);
        for attempt in 0..=1 {
            let recovery_headers = (attempt == 1).then(|| {
                if ctx.legacy_body() {
                    without_binding_beta(&prepared.headers)
                } else {
                    prepared.headers.clone()
                }
            });
            let request_headers = recovery_headers.as_ref().unwrap_or(&prepared.headers);
            let headers = go_request_headers(request_headers);
            record_attempt(ctx, capture, &url, request_headers, &body);
            if let Some(sink) = sink {
                sink.round_trip_started();
            }
            tracing::trace!(target: "cpa_latency", stage = "prepared");
            let upstream = match crate::proxy::send_routed(&route, &url, headers, body.clone(), None, usage).await {
                Ok(upstream) => upstream,
                Err(error) => {
                    capture_error(capture, &error);
                    adopt_recovery(prepared, &body, recovery_headers);
                    return Err(fast_request_error(fast, error));
                }
            };
            let upstream = self.observe_answer(ctx, path, upstream, usage, capture);
            let result = finish(
                decode_upstream(upstream).await,
                fast,
                ctx.settings.model_level_cooling,
                capture,
            )
            .await;
            match result {
                Err(error)
                    if attempt == 0
                        && path == "/v1/messages"
                        && prepared.thinking_recovery
                        && history_rejection(&error)
                        && ctx.resend.is_none_or(|live| live()) =>
                {
                    if let Some(recovered) = recovered_body(ctx, &body, prepared.cch, replay) {
                        body = recovered;
                        continue;
                    }
                    return Err(error);
                }
                result => {
                    adopt_recovery(prepared, &body, recovery_headers);
                    return result;
                }
            }
        }
        unreachable!("one recovery attempt always returns")
    }

    /// Go's fallbackRoundTripper, per hop: the native Claude Code transport and ordered
    /// writer for Anthropic, http.DefaultTransport (or the proxy transport) for every other
    /// origin, behind one redirect-following http.Client.
    fn hop_route(&self, ctx: &Ctx<'_>, order: &[String], hop: &url::Url) -> Result<Route, ExecError> {
        Ok(if tokens::first_party(hop.as_str()) {
            Route {
                client: self.native_client(&ctx.proxy, ctx.handshake)?,
                order: Some(order.to_vec()),
            }
        } else {
            Route {
                client: self.go.get(&ctx.proxy),
                order: None,
            }
        })
    }

    /// What an upstream answer records before its body is read: the response log, the first
    /// raw body byte and the credential's quota headers.
    fn observe_answer(
        &self,
        ctx: &Ctx<'_>,
        path: &str,
        mut upstream: crate::proxy::Upstream,
        usage: Option<&crate::exec::UsageSink>,
        capture: &CaptureSink,
    ) -> crate::proxy::Upstream {
        if capture.enabled() {
            capture.record(CaptureEvent::ResponseMetadata(
                upstream.status,
                &go_headers(&upstream.headers),
            ));
        }
        if let Some(usage) = usage.cloned() {
            let mut marked = false;
            upstream.body = upstream
                .body
                .inspect(move |chunk| {
                    if !marked && chunk.as_ref().is_ok_and(|c| !c.is_empty()) {
                        marked = true;
                        usage.first_byte();
                    }
                })
                .boxed();
        }
        // MarkResult observes the headers of every upstream answer to a Messages request
        // from a Claude credential, whatever its status or body (Go records them before
        // reading the body); count_tokens results skip observation in Go's conductor.
        // ponytail: Go keys the model state by the conductor's state model; the executor
        // sees the upstream base model, as Codex's observation does.
        if path == "/v1/messages" && ctx.credential.provider.trim().eq_ignore_ascii_case("claude") {
            self.quota
                .observe_model(&AccountId::of(ctx.credential), &ctx.base_model, &upstream.headers);
        }
        upstream
    }
}

/// The headers of the recovery attempt: the request's without the beta that binds thinking.
fn without_binding_beta(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            if name.eq_ignore_ascii_case("anthropic-beta") {
                let value = betas::without_thinking_binding(value);
                (!value.is_empty()).then(|| (name.clone(), value))
            } else {
                Some((name.clone(), value.clone()))
            }
        })
        .collect()
}

fn go_request_headers(request_headers: &[(String, String)]) -> GoHeaders {
    let mut headers = GoHeaders::new();
    for (name, value) in request_headers {
        headers.add_raw(name, value.as_str());
    }
    headers
}

/// helps.RecordAPIRequest: the header map the executor built (Go spelling, the
/// transport's own headers excluded), unmasked; every physical send. The log may
/// keep the body for the whole exchange, so it gets the body being sent rather
/// than a copy.
fn record_attempt(ctx: &Ctx<'_>, capture: &CaptureSink, url: &str, headers: &[(String, String)], body: &Bytes) {
    if capture.enabled() {
        let (auth_type, auth_value) = crate::registry::dynamic::account_info(ctx.credential);
        capture.record_request(
            UpstreamRequest {
                url,
                method: "POST",
                headers,
                body,
                provider: ctx.log_provider,
                auth_id: &ctx.credential.id,
                auth_label: &ctx.credential.label,
                auth_type,
                auth_value: &auth_value,
            },
            body,
        );
    }
}

/// The body to send again after the upstream rejected the restored thinking history, when
/// there is one to drop.
fn recovered_body(ctx: &Ctx<'_>, body: &Bytes, cch: bool, replay: Option<&replay::Scope>) -> Option<Bytes> {
    // A payload rule can replace a shaped request's policy. A translated request
    // opts into retry only after the rules run and carries no binding policy.
    if ctx.legacy_body()
        && &*crate::json::get(body, "thinking.block_binding.prefix_mismatch_behavior").bytes() != b"drop_block"
    {
        return None;
    }
    let recovered = drop_completed_thinking(body, cch)?;
    // The first rejection invalidated restored history even if this
    // recovery later fails or loses its transport.
    if let Some(scope) = replay.filter(|scope| scope.applied) {
        scope.recover();
    }
    Some(Bytes::from(recovered))
}

/// After the recovery attempt, `prepared` holds what it sent.
fn adopt_recovery(prepared: &mut Prepared, body: &Bytes, recovery_headers: Option<Vec<(String, String)>>) {
    if let Some(headers) = recovery_headers {
        prepared.body = text(body.to_vec());
        prepared.headers = headers;
        prepared.recovered = true;
    }
}

/// `httpResp.Header.Clone()` for request logs: Go's canonical names, every value.
fn go_headers(headers: &http::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                crate::proxy::canonical_header(name.as_str()),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect()
}

/// `helps.RecordAPIResponseError` with the error's text.
pub(super) fn capture_error(capture: &CaptureSink, error: &ExecError) {
    if capture.enabled() {
        capture.record(CaptureEvent::ResponseError(&String::from_utf8_lossy(&error.body)));
    }
}

/// The response half of Go's Execute, ExecuteStream and countTokensUpstream: the
/// decoded 2xx body, or the error Go builds from a non-2xx answer. An undecodable or
/// unreadable error body keeps the upstream status and says why.
/// Request logs record a decode failure, an unreadable error body, and the error body
/// itself, at Go's sites.
pub(super) async fn finish(
    decoded: Decoded,
    fast: bool,
    model_level_cooling: bool,
    capture: &CaptureSink,
) -> Result<RawResponse, ExecError> {
    let Decoded { status, headers, body } = decoded;
    if (200..300).contains(&status) {
        let body = body.map_err(|m| {
            capture.record(CaptureEvent::ResponseError(&m));
            fast_request_error(fast, plain_error(m))
        })?;
        return Ok(RawResponse {
            status,
            headers,
            body: ResponseBody::Stream(body),
        });
    }
    let data = match body {
        Err(m) => {
            capture.record(CaptureEvent::ResponseError(&m));
            let message = format!("failed to decode error response body: {m}");
            let error = upstream_error(status, headers, Bytes::from(message), false, model_level_cooling);
            return Err(fast_request_error(fast, error));
        }
        Ok(mut body) => {
            // ponytail: Go reads error bodies without a bound; 16 MiB covers any real
            // provider error without letting a hostile upstream exhaust a small VPS.
            let mut data = BytesMut::new();
            loop {
                match body.next().await {
                    Some(Ok(chunk)) if data.len() < crate::proxy::MAX_ERROR_BODY => data.extend_from_slice(&chunk),
                    Some(Ok(_)) | None => break data.freeze(),
                    Some(Err(e)) => {
                        let reason = if e.scope == FailureScope::Transport {
                            "unexpected EOF".into()
                        } else {
                            String::from_utf8_lossy(&e.body).into_owned()
                        };
                        capture.record(CaptureEvent::ResponseError(&reason));
                        break Bytes::from(format!("failed to read error response body: {reason}"));
                    }
                }
            }
        }
    };
    capture.record(CaptureEvent::ResponseChunk(&data));
    Err(upstream_error(status, headers, data, fast, model_level_cooling))
}

/// What a completed Messages response records: billing continuity
/// (`commitClaudeContinuity`) and, for a thread turn, the tool aliases a continuation
/// of it will need (`rememberClaudeOAuthToolAliases`).
pub(super) struct Completion {
    pub(super) continuity: session::Continuity,
    pub(super) thread: Option<(thread::Thread, Arc<alias::Reverse>, Arc<thread::Aliases>)>,
}

impl Completion {
    pub(super) fn complete(&self, message_id: &str, request_id: &str) {
        let c = &self.continuity;
        session::commit(&c.key, c.sequence, message_id, request_id, &c.prompt_id);
        if let Some((thread, aliases, store)) = &self.thread {
            store.remember(thread, aliases, message_id);
        }
    }
}

pub(super) struct RawResponse {
    pub(super) status: u16,
    pub(super) headers: http::HeaderMap,
    pub(super) body: ResponseBody,
}

pub(super) fn header_value(headers: &http::HeaderMap, name: &str) -> String {
    detect::header(headers, name).to_owned()
}

/// A non-2xx upstream answer. `headers` are already decoded (no Content-Encoding or
/// Content-Length). Fast requests to Anthropic answer the client as sent
/// (`newClaudeFastDirectResponseError`); everything else is classified
/// (`classifyClaudeUpstreamErrorWithCooling`).
pub(super) fn upstream_error(
    status: u16,
    headers: http::HeaderMap,
    body: Bytes,
    fast: bool,
    model_level_cooling: bool,
) -> ExecError {
    if fast {
        // Only a genuine shared-window 429 leaves the request's scope.
        let rate_limited = status == 429;
        return ExecError {
            status,
            scope: if rate_limited && quota::shared_rejection(&headers) {
                FailureScope::Credential
            } else {
                FailureScope::Request
            },
            retry_after: rate_limited
                .then(|| quota::rate_limit_reset_for_error(&headers, &body))
                .flatten(),
            headers: Box::new(headers),
            body,
            direct: true,
            addon: None,
            upstream: true,
            stream_failure: None,
            reported_error: None,
        };
    }
    let error = ExecError {
        status,
        scope: crate::upstream::scope_for(status),
        retry_after: None,
        headers: Box::new(headers),
        body: if body.is_empty() {
            Bytes::from(format!("status {status}"))
        } else {
            body
        },
        direct: false,
        addon: None,
        upstream: true,
        stream_failure: None,
        reported_error: None,
    };
    quota::classify(error, model_level_cooling)
}

/// A Go error with no status or scope (`fmt.Errorf`): the handler answers 500, and the
/// conductor neither cools the credential nor treats the request as unservable.
pub(crate) fn plain_error(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Transport, message)
}

/// `wrapClaudeFastRequestError`: any other failure of a fast request stops at the
/// caller instead of failing over. Only a cause that is explicitly credential-scoped
/// (a classified shared-window 429) keeps that scope; status-derived scope does not.
pub(super) fn fast_request_error(fast: bool, mut error: ExecError) -> ExecError {
    if fast {
        let shared_window =
            error.scope == FailureScope::Credential && error.status == 429 && quota::shared_rejection(&error.headers);
        if !shared_window {
            error.scope = FailureScope::Request;
        }
    }
    error
}
