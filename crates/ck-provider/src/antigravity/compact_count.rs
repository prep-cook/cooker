//! Compaction and token counting.

use super::*;

impl AntigravityExecutor {
    /// `executeCompaction` / `executeCompactionStream`: a non-stream Responses summary
    /// of the conversation, sealed into a compaction item.
    pub(super) async fn compact(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let model = parse_suffix(&req.model).model_name;
        let source = if req.body.is_empty() && !req.original_body.is_empty() {
            &req.original_body
        } else {
            &req.body
        };
        let mut summary = req.clone();
        let mut body = compaction::summary_payload(source);
        if !model.contains("claude") {
            // The client's limit is for an answer and must not cut off the summary.
            gj::delete(&mut body, "max_output_tokens");
        }
        summary.body = Bytes::from(body);
        summary.original_body = Bytes::new();
        summary.alt = None;
        summary.stream = false;
        summary.source_format = Format::OpenAIResponse;
        summary.response_format = Format::OpenAIResponse;
        let stream = req.stream;
        let answer = Box::pin(self.execute_inner(credential, summary, cfg, true)).await?;
        let ResponseBody::Buffered(payload) = answer.body else {
            return Err(gemini::bad_gateway());
        };
        let text = compaction::summary_text(&payload).map_err(|_| invalid_summary())?;
        let capsule = compaction::seal(&text, &model)
            .map_err(|e| compaction::statusless(format!("seal compaction capsule: {e}")))?;
        let usage = Some(compaction::summary_usage(&payload));
        let mut headers = answer.headers;
        if !stream {
            return Ok(ExecResponse {
                status: 200,
                headers,
                body: ResponseBody::Buffered(Bytes::from(compaction::response(&model, &capsule, usage))),
            });
        }
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("text/event-stream"),
        );
        let chunks: Vec<Result<Bytes, ExecError>> = compaction::stream_chunks(&model, &capsule, usage)
            .into_iter()
            .map(|c| Ok(Bytes::from(c)))
            .collect();
        Ok(ExecResponse {
            status: 200,
            headers,
            body: ResponseBody::Stream(futures_util::stream::iter(chunks).boxed()),
        })
    }

    /// `CountTokens`: the translated request without envelope fields Go strips, posted
    /// to `countTokens`; the total in the client's token-count shape.
    pub(super) async fn count_tokens(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let mut req = req;
        let model = parse_suffix(&req.model).model_name;
        let (from, to) = (req.source_format, Format::Antigravity);
        req.body = ag::validate_request_signatures(&model, from, gemini::original_request(&req));
        let resolved = gemini::resolved(&req);
        // Go translates first, so a refused request neither looks up credits nor
        // reports the missing token (antigravity_executor_tokens.go).
        let body = self.translate_count(&req, cfg, &model)?;
        self.maybe_refresh_credits(credential, cfg);
        let token = credential.str("access_token").map(str::trim).unwrap_or_default();
        if token.is_empty() {
            return Err(gemini::status_err(401, "missing access token"));
        }
        let original = rule_original(cfg, &body);
        let mut body = gemini::apply_thinking(&req, body, from, to, PROVIDER, resolved.as_ref())?;
        if let Some(matcher) = self.matcher(cfg) {
            body = ag::obfuscate_system_instruction(body, |text| matcher.obfuscate(text));
        }
        body = ag::sanitize_gemini_signatures(&model, body);
        body = replay::prepare(&req, &model, body)
            .map_err(|e| gemini::status_err(400, e))?
            .0;
        body = ag::ensure_leading_user_content(&model, body);
        for path in [
            "project",
            "model",
            "request.safetySettings",
            "request.toolConfig",
            "request.labels",
            "request.sessionId",
        ] {
            gj::delete(&mut body, path);
        }
        let body = barrier(&model, &original).apply(cfg, &req, body)?;
        let mut url = format!("{}{}", ag::base_url(credential), ag::COUNT_TOKENS_PATH);
        if let Some(alt) = gemini::alt(&req) {
            url.push_str(&format!("?$alt={}", crate::gostr::query_escape(alt)));
        }
        let mut headers = GoHeaders::new();
        headers.set("Content-Type", "application/json");
        headers.set("Authorization", format!("Bearer {token}"));
        headers.set("User-Agent", ag::user_agent(credential));
        gemini::set_custom_headers(&mut headers, credential, &req);
        let client = self.client(credential, cfg);
        let upstream = gemini::send_captured(
            req.capture(),
            credential,
            PROVIDER,
            &client,
            &url,
            headers,
            body.into(),
            false,
        )
        .await?;
        let (status, response_headers) = (upstream.status, upstream.headers.clone());
        let ok = (200..300).contains(&status);
        let limit = if ok { usize::MAX } else { proxy::MAX_ERROR_BODY };
        let data = gemini::read_captured(req.capture(), upstream, limit).await?;
        if !ok {
            if status == 429 {
                self.close_idle(credential);
            }
            return Err(upstream_error(status, &response_headers, data));
        }
        let count = gj::get(&data, "totalTokens").int();
        let out = crate::xlate::translate_token_count(req.response_format, to, count, &data);
        Ok(ExecResponse {
            status: 200,
            headers: response_headers,
            body: ResponseBody::Buffered(Bytes::from(out)),
        })
    }

    /// `translate` for a count: a native Gemini fragment keeps its unmatched responses.
    fn translate_count(&self, req: &ExecRequest, cfg: &Config, model: &str) -> Result<Vec<u8>, ExecError> {
        if req.source_format != Format::Gemini {
            return self.translate(req, cfg, model);
        }
        let ctx = crate::xlate::RequestCtx { model };
        crate::xlate::translate_antigravity_count(&ctx, &req.body).map_err(|e| gemini::status_err(400, e.to_string()))
    }
}

fn invalid_summary() -> ExecError {
    ExecError::local(502, crate::exec::FailureScope::Request, "Invalid boundary input")
}

/// Check the native answer before translation hides why the turn stopped.
pub(super) fn check_summary(data: &[u8]) -> Result<(), ExecError> {
    let root = gj::parse(data);
    let wrapped = root.get("response");
    let response = if wrapped.exists() { wrapped } else { root };
    let block = response.get("promptFeedback.blockReason");
    if block.exists() && block.bytes().as_ref() != b"BLOCK_REASON_UNSPECIFIED" {
        return Err(invalid_summary());
    }
    let mut visible_text = false;
    for (index, candidate) in response.get("candidates").array().iter().enumerate() {
        let finish = candidate.get("finishReason");
        if finish.kind != gj::Kind::String || finish.bytes().as_ref() != b"STOP" {
            return Err(invalid_summary());
        }
        for part in candidate.get("content.parts").array() {
            if ["functionCall", "executableCode", "toolCall"]
                .iter()
                .any(|key| part.get(key).exists())
            {
                return Err(invalid_summary());
            }
            let text = part.get("text");
            visible_text |= index == 0
                && part.get("thought").kind != gj::Kind::True
                && text.kind == gj::Kind::String
                && !text.str().trim().is_empty();
        }
    }
    visible_text.then_some(()).ok_or_else(invalid_summary)
}
