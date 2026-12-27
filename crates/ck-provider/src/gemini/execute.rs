//! Generation, interactions and token counting requests.

use super::*;

impl GeminiExecutor {
    /// Uses `client` for credentials without a proxy (tests pass a plain client).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: GoClients::with_default(client),
        }
    }

    pub(crate) fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.get(&Proxy::effective(credential, cfg))
    }

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        if req.operation == Operation::CountTokens {
            return self.count_tokens(credential, &req, cfg).await;
        }
        if req.alt.as_deref() == Some(COMPACT_ALT) {
            return Err(status_err(501, "/responses/compact not supported"));
        }
        if native_interactions(credential, req.source_format) {
            return self.interactions(credential, &req, cfg).await;
        }
        self.generate(credential, &req, cfg).await
    }

    /// `Execute` / `ExecuteStream` against generateContent / streamGenerateContent.
    async fn generate(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let base_model = parse_suffix(&req.model).model_name;
        let (from, to) = (req.source_format, Format::Gemini);
        let resolved = resolved(req);
        let compat = resolved.as_ref().is_some_and(|r| r.is_compat);
        let (original_translated, body) = translate_pair(req, cfg, to, &base_model, compat)?;
        let mut body = apply_thinking(req, body, from, to, &credential.provider, resolved.as_ref())?;
        body = payload::fix_image_aspect_ratio(&base_model, body);
        body = payload::set_str_if_different(body, "model", &base_model);
        body = payload::cap_max_output_tokens(body, &base_model);
        body = crate::signature::sanitize_gemini_request_thought_signatures(&body, "contents");
        body = payload::ensure_leading_user_content(body, "contents");
        body = payload::ensure_trailing_user_content(body, "contents");
        let url = generate_url(credential, req, &base_model);
        body = payload::delete(body, "session_id");
        req.usage.request(to, &body);
        // The payload rules are the last change to the body (868e137).
        body = Barrier {
            executor: "",
            model: &base_model,
            protocol: to.as_str(),
            root: "",
            original: &original_translated,
        }
        .apply(cfg, req, body)?;
        let headers = request_headers(credential, req);
        let capture = req.capture();
        let client = self.client(credential, cfg);
        // One buffer for the send, the request log and the translators below.
        let body = Bytes::from(body);
        let upstream = send_captured(
            capture,
            credential,
            identifier(credential),
            &client,
            &url,
            headers,
            body.clone(),
            req.stream,
        )
        .await?;
        if !(200..300).contains(&upstream.status) {
            return Err(error_from(capture, upstream).await);
        }
        let response_headers = upstream.headers.clone();
        if !req.stream {
            let data = read_captured(capture, upstream, usize::MAX).await?;
            req.usage.response_body(to, &data);
            let out = translate_non_stream(req, to, &body, &data)?;
            claude_error(req, &out)?;
            return Ok(ExecResponse {
                status: 200,
                headers: response_headers,
                body: ResponseBody::Buffered(out),
            });
        }
        let output = Output::new(req, to, &body)
            .with_claude_stream_errors()
            .require_finish_signal()
            .fail_on_client_drop(DropRule::Always);
        let lines = captured_lines(proxy::lines(upstream.body, MAX_LINE), capture.clone());
        let stream = gemini_lines(lines, output, Format::Gemini);
        Ok(ExecResponse {
            status: 200,
            headers: response_headers,
            body: ResponseBody::Stream(stream),
        })
    }

    /// `executeInteractions` / `executeInteractionsStream`.
    pub(super) async fn interactions(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let body = interactions_body(req, cfg)?;
        let url = format!("{}/{API_VERSION}/interactions", base_url(credential));
        let mut headers = request_headers(credential, req);
        interactions_revision(&mut headers, req);
        let client = self.client(credential, cfg);
        interactions_exchange(req, credential, identifier(credential), &client, &url, headers, body).await
    }

    /// `CountTokens`: the translated request without tools, generation and safety
    /// settings, a leading user turn only, and Go's token-count shape for the client.
    async fn count_tokens(
        &self,
        credential: &Credential,
        req: &ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        let base_model = parse_suffix(&req.model).model_name;
        let (from, to) = (req.source_format, Format::Gemini);
        let resolved = resolved(req);
        let compat = resolved.as_ref().is_some_and(|r| r.is_compat);
        let body = translate(req, cfg, to, &base_model, &req.body, false, compat)?;
        let original = count_original(req, cfg, to, &base_model, compat, &body)?;
        let mut body = apply_thinking(req, body, from, to, &credential.provider, resolved.as_ref())?;
        body = payload::fix_image_aspect_ratio(&base_model, body);
        for path in ["tools", "generationConfig", "safetySettings"] {
            body = payload::delete(body, path);
        }
        body = payload::set_str_if_different(body, "model", &base_model);
        body = crate::signature::sanitize_gemini_request_thought_signatures(&body, "contents");
        body = payload::ensure_leading_user_content(body, "contents");
        body = Barrier {
            executor: "gemini",
            model: &base_model,
            protocol: to.as_str(),
            root: "",
            original: &original,
        }
        .apply(cfg, req, body)?;
        let url = format!("{}/{API_VERSION}/models/{base_model}:countTokens", base_url(credential));
        let headers = request_headers(credential, req);
        let capture = req.capture();
        let client = self.client(credential, cfg);
        // One buffer for the send, the request log and the translators below.
        let body = Bytes::from(body);
        let upstream = send_captured(
            capture,
            credential,
            identifier(credential),
            &client,
            &url,
            headers,
            body.clone(),
            false,
        )
        .await?;
        let (response_headers, data) = read_then_check(capture, upstream).await?;
        let count = gj::get(&data, "totalTokens").int();
        let out = crate::xlate::translate_token_count(req.response_format, to, count, &data);
        Ok(ExecResponse {
            status: 200,
            headers: response_headers,
            body: ResponseBody::Buffered(Bytes::from(out)),
        })
    }
}

/// The generateContent or streamGenerateContent URL, with the client's `alt`.
fn generate_url(credential: &Credential, req: &ExecRequest, base_model: &str) -> String {
    let action = if req.stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let mut url = format!("{}/{API_VERSION}/models/{base_model}:{action}", base_url(credential));
    match alt(req) {
        Some(alt) => url.push_str(&format!("?$alt={alt}")),
        None if req.stream => url.push_str("?alt=sse"),
        None => {}
    }
    url
}
