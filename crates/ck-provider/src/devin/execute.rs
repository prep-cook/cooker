//! Preparing and sending Devin requests.

use super::*;
use crate::devin_request::Parsed;

impl DevinExecutor {
    /// `prepareDevinHTTPRequest`.
    fn prepare_request(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        payload: impl FnOnce() -> Result<Bytes, ExecError>,
    ) -> Result<Prepared, ExecError> {
        let (key, base, seed) = creds(credential);
        if key.is_empty() {
            const MISSING: &str = "devin credentials missing: api_key or session_token required";
            // Go's error is plain: the usage record carries no status.
            req.usage.publish_failure(0, MISSING);
            return Err(ExecError::local(500, FailureScope::Credential, MISSING));
        }
        let payload = payload()?;
        let mut parsed = parse_interactions(&payload, &req.original_body)
            .map_err(|e| ExecError::local(400, FailureScope::Request, e.0))?;
        // Devin cannot fetch a remote uri or take audio, video or documents: a user turn
        // left with nothing else to send is refused before any upstream call.
        parsed.prompts = crate::devin_request::check_user_turns(std::mem::take(&mut parsed.prompts))
            .map_err(|e| ExecError::local(400, FailureScope::Request, e.0))?;
        let (session_id, cascade_id) = session_ids(&parsed, req);
        let base_model = parse_suffix(&req.model).model_name;
        let max_tokens = capped_max_tokens(&base_model, parsed.max_tokens);
        let model_uid = resolve_chat_model_uid(&req.model, &parsed.thinking_level, parsed.budget);
        let matcher = self.matcher(cfg);
        let proto = build_chat_request(&ChatRequest {
            session_token: &key,
            device_seed: &seed,
            model_uid: &model_uid,
            system_prompt: &parsed.system,
            prompts: &parsed.prompts,
            tools: &parsed.tools,
            temperature: parsed.temperature,
            max_tokens,
            session_id: &session_id,
            cascade_id: &cascade_id,
            matcher: matcher.as_deref(),
        });
        let (proto, log_body) = apply_payload_rules(&proto, &payload, &base_model, req, cfg)?;
        Ok(Prepared {
            url: format!("{}{CHAT_PATH}", base.trim_end_matches('/')),
            headers: headers(credential, req, &key),
            body: Bytes::from(wrap_envelope(&proto)),
            model_uid,
            log_body,
            auth_value: auth_log_value(&key),
        })
    }

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        if req.operation == Operation::CountTokens {
            return Ok(estimated_count(&req));
        }
        let upstream = self
            .open_chat(credential, &req, cfg, || legacy_interactions(&req))
            .await?;
        let capture = req.capture().clone();
        let reader = FrameReader::new(upstream.body);
        let ctx_original = original(&req).clone();
        let response_format = req.response_format;
        let pair = crate::xlate::pair(response_format, Format::Interactions);
        if pair.is_none() && response_format != Format::Interactions {
            return Err(ExecError::local(
                501,
                FailureScope::Request,
                "Devin response translation pair is not registered",
            ));
        }
        let ctx = ResponseCtx {
            model: &req.model,
            original_request: &ctx_original,
            translated_request: &req.body,
            tool_search: false,
        };
        if req.stream {
            let translator = pair.map(|pair| (pair.stream)(&ctx));
            let claude = ClaudeInputTokens::new(
                req.source_format,
                Format::Interactions,
                response_format,
                req.original_body.clone(),
            );
            let stream = DevinStream::new(
                req.model.clone(),
                response_format,
                translator,
                claude,
                reader,
                req.usage.clone(),
                capture,
            );
            return Ok(ExecResponse {
                status: upstream.status,
                headers: upstream.headers,
                body: ResponseBody::Stream(stream.run()),
            });
        }
        let interactions = buffered_interactions(reader, &req, &ctx_original, &capture, false).await?;
        let out = client_body(pair, &ctx, &interactions, &req)?;
        Ok(ExecResponse {
            status: upstream.status,
            headers: upstream.headers,
            body: ResponseBody::Buffered(Bytes::from(out)),
        })
    }

    /// The contract arm sends the encoded Interactions request with the native Connect transport.
    pub(crate) async fn execute_interactions(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let upstream = self.open_chat(credential, &req, cfg, || Ok(req.body.clone())).await?;
        let reader = FrameReader::new(upstream.body);
        let capture = req.capture().clone();
        let body = if req.stream {
            let mut stream = DevinStream::new(
                req.model.clone(),
                Format::Interactions,
                None,
                ClaudeInputTokens::new(
                    req.source_format,
                    Format::Interactions,
                    Format::Interactions,
                    Bytes::new(),
                ),
                reader,
                req.usage.clone(),
                capture,
            );
            stream.contract = true;
            ResponseBody::Stream(stream.run())
        } else {
            ResponseBody::Buffered(Bytes::from(
                buffered_interactions(reader, &req, original(&req), &capture, true).await?,
            ))
        };
        Ok(ExecResponse {
            status: upstream.status,
            headers: upstream.headers,
            body,
        })
    }

    async fn open_chat(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
        payload: impl FnOnce() -> Result<Bytes, ExecError>,
    ) -> Result<crate::proxy::Upstream, ExecError> {
        let prepared = self.prepare_request(credential, req, cfg, payload)?;
        if !prepared.model_uid.is_empty() {
            req.usage.upstream_model(&prepared.model_uid);
        }
        let client = self.clients.get(&Proxy::effective(credential, cfg));
        let capture = req.capture().clone();
        capture_request(
            &capture,
            credential,
            &prepared.url,
            &prepared.headers,
            &prepared.log_body,
            PROVIDER,
            ("devin", &prepared.auth_value),
        );
        req.usage.round_trip_started();
        let mut upstream = send(&client, &prepared.url, prepared.headers, prepared.body, None)
            .await
            .inspect_err(|e| capture_error(&capture, e))?;
        capture_metadata(&capture, upstream.status, &upstream.headers);
        upstream.body = crate::kimi_http::track_first_byte(upstream.body, &req.usage, false);
        if !(200..300).contains(&upstream.status) {
            let headers = upstream.headers.clone();
            let body = read_all(upstream.body, ERROR_BODY_LIMIT, true)
                .await
                .unwrap_or_default();
            capture_chunk(&capture, &body);
            return Err(upstream_error(upstream.status, headers, body));
        }
        Ok(upstream)
    }
}

/// `prepareDevinHTTPRequest`'s session and cascade UUIDs.
fn session_ids(parsed: &Parsed, req: &ExecRequest) -> (String, String) {
    let session = String::from_utf8_lossy(&parsed.session_id).into_owned();
    let session = if session.is_empty() {
        crate::session::cpa_session_id(req.session.as_deref()).unwrap_or_default()
    } else {
        session
    };
    let session_id = normalize_uuid(&session);
    let cascade = String::from_utf8_lossy(&parsed.cascade_id).into_owned();
    let cascade_id = if cascade.is_empty() {
        session_id.clone()
    } else {
        normalize_uuid(&cascade)
    };
    (session_id, cascade_id)
}

/// The requested limit, held to the model's `max_completion_tokens`.
fn capped_max_tokens(base_model: &str, max_tokens: i64) -> i64 {
    if let Some(info) = crate::registry::lookup_model(base_model, Some(PROVIDER)) {
        let limit = info
            .raw
            .get("max_completion_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if limit > 0 && (max_tokens > limit || max_tokens <= 0) {
            return limit;
        }
    }
    max_tokens
}

/// 868e137: the payload rules edit the protobuf's business fields last, and Go logs that
/// JSON view in place of the protobuf.
fn apply_payload_rules(
    proto: &[u8],
    payload: &[u8],
    base_model: &str,
    req: &ExecRequest,
    cfg: &Config,
) -> Result<(Vec<u8>, Vec<u8>), ExecError> {
    crate::devin_payload::finalize(proto, |view| {
        let original = crate::devin_payload::defaults_source(view, payload);
        crate::payload_barrier::Barrier {
            executor: PROVIDER,
            model: base_model,
            protocol: "devin",
            root: "",
            original: &original,
        }
        .apply(cfg, req, view.to_vec())
    })
    .map_err(|message| {
        req.usage.publish_failure(0, &message);
        plain_error(message)
    })
}

/// Devin has no token counting endpoint: a length estimate.
fn estimated_count(req: &ExecRequest) -> ExecResponse {
    let n = req.body.len() / 4;
    ExecResponse {
        status: 200,
        headers: http::HeaderMap::new(),
        body: ResponseBody::Buffered(Bytes::from(format!(r#"{{"total_tokens":{n},"input_tokens":{n}}}"#))),
    }
}

/// The buffered Interactions response in the client's format, with its usage reported.
fn client_body(
    pair: Option<&crate::xlate::Pair>,
    ctx: &ResponseCtx<'_>,
    interactions: &[u8],
    req: &ExecRequest,
) -> Result<Vec<u8>, ExecError> {
    let out = match pair {
        Some(pair) => (pair.non_stream)(ctx, interactions)
            .ok()
            .filter(|out| !out.is_empty())
            .ok_or_else(apply_patch_error)?,
        None => interactions.to_vec(),
    };
    if req.usage.enabled() {
        req.usage
            .response_body(Format::Interactions, &usage_payload(interactions, "model"));
    }
    Ok(if req.response_format == Format::OpenAIResponse {
        ensure_responses_usage_details(&out)
    } else {
        out
    })
}

fn legacy_interactions(req: &ExecRequest) -> Result<Bytes, ExecError> {
    if req.source_format == Format::Interactions {
        Ok(req.body.clone())
    } else {
        crate::xlate::translate_request(
            req.source_format,
            Format::Interactions,
            &crate::xlate::RequestCtx {
                model: &req.model,
                stream: req.stream,
                tool_search: false,
            },
            &req.body,
        )
        .map(Bytes::from)
        .map_err(|e| ExecError::local(400, FailureScope::Request, e.0))
    }
}

/// Reads and logs a buffered Connect exchange. Both arms get the same Interactions payload.
async fn buffered_interactions(
    reader: FrameReader,
    req: &ExecRequest,
    ctx_original: &[u8],
    capture: &crate::exec::CaptureSink,
    contract: bool,
) -> Result<Vec<u8>, ExecError> {
    let (consumed, log) = consume_frames(reader, &req.model, ctx_original, contract).await;
    let built = consumed.as_ref().map(|(json, _)| json.as_slice()).unwrap_or_default();
    if capture.logs_responses() && (log.is_some() || !built.is_empty()) {
        capture_chunk(capture, &response_log_body(log.as_ref(), built));
    }
    match consumed {
        Ok((json, usage_model)) => {
            if !usage_model.is_empty() {
                req.usage.response_model(&String::from_utf8_lossy(&usage_model));
            }
            Ok(json)
        }
        Err(_) if apply_patch_requested(ctx_original) => Err(apply_patch_error()),
        Err(e) => {
            capture_error(capture, &e);
            Err(e)
        }
    }
}

/// `PrepareRequest`: Connect headers, `Basic <token>-<token>`, a Sentry trace on chat
/// calls, no User-Agent and no automatic gzip; credential custom headers last.
pub(super) fn headers(credential: &Credential, req: &ExecRequest, key: &str) -> GoHeaders {
    let mut h = GoHeaders::new();
    h.disable_compression();
    if !key.is_empty() {
        h.set("Authorization", format!("Basic {key}-{key}"));
    }
    h.set("Content-Type", "application/connect+proto");
    h.set("Connect-Protocol-Version", "1");
    h.set("Accept", "*/*");
    h.set("Sentry-Trace", sentry_trace());
    h.set("User-Agent", "");
    for (name, value) in crate::kimi_http::credential_headers(credential, req, original(req)) {
        h.set(&name, value);
    }
    if crate::registry::dynamic::is_api_key(credential) {
        h.set("User-Agent", "cooker");
    }
    h
}
