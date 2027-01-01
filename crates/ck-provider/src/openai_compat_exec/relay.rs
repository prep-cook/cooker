//! One relayed request: preparation and session keys.

use super::*;

/// What `prepare` returns: the body, the payload-rule baseline and the client's model.
type Prepared = (Vec<u8>, Option<Vec<u8>>, String);

/// What the upload adjustments read besides the upload itself.
pub(super) struct Relay<'r> {
    attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    base_url: &'r str,
    /// The upstream model without its thinking suffix.
    pub(super) base_model: String,
    /// The client's protocol, named as payload rules and cache keys name it.
    source: Format,
    deepseek: bool,
}

impl<'r> Relay<'r> {
    pub(super) fn new(
        attempt: &'r Attempt<'r>,
        request: &'r Request<'r>,
        base_url: &'r str,
    ) -> Result<Self, ExecError> {
        let base_model = parse_suffix(attempt.model).model_name.trim().to_owned();
        Ok(Self {
            attempt,
            request,
            base_url,
            deepseek: compat::is_deepseek(base_url, &base_model),
            base_model,
            source: source(request.validated().view().document).map_err(encoding)?,
        })
    }

    /// A `/chat/completions` body.
    pub(super) fn chat(
        &self,
        upload: Vec<u8>,
        stream: bool,
        compat: Option<&payload::Compat>,
    ) -> Result<Vec<u8>, ExecError> {
        let (mut body, original, requested) = self.prepare(upload, Format::OpenAI)?;
        if payload::excludes_images(compat, &self.base_model, &requested) {
            body = payload::normalize_tool_results_text_only(body);
        }
        let mct = payload::uses_max_completion_tokens(compat, &self.base_model, &requested);
        body = payload::normalize_max_tokens(body, mct, self.base_url);
        self.prompt_cache_key(compat, &mut body);
        if stream {
            payload::set_bool_if_different(&mut body, "stream_options.include_usage", true);
        }
        let body = self.rules(Format::OpenAI, original, &requested, body)?;
        Ok(if self.deepseek {
            deepseek::chat_history(body)
        } else {
            body
        })
    }

    pub(super) fn responses(
        &self,
        upload: Vec<u8>,
        compat: Option<&payload::Compat>,
        operation: Operation,
    ) -> Result<Vec<u8>, ExecError> {
        let target = Format::OpenAIResponse;
        let (mut body, original, requested) = self.prepare(upload, target)?;
        if payload::excludes_images(compat, &self.base_model, &requested) {
            body = payload::normalize_tool_results_text_only(body);
        }
        if operation == Operation::Compact {
            body = payload::sanitize_reasoning_encrypted_content(body, self.deepseek);
            let body = self.rules(target, original, &requested, body)?;
            return Ok(self.responses_history(body));
        }
        self.prompt_cache_key(compat, &mut body);
        let mut body = self.rules(target, original, &requested, body)?;
        // The gateway owns background execution and local turn IDs. Until native binding
        // is supported, the full-history route forwards only an explicit store veto.
        gj::delete(&mut body, "background");
        gj::delete(&mut body, "previous_response_id");
        if gj::get(&body, "store").raw() != b"false" {
            gj::delete(&mut body, "store");
        }
        let body = payload::sanitize_reasoning_encrypted_content(body, self.deepseek);
        Ok(self.responses_history(body))
    }

    fn responses_history(&self, body: Vec<u8>) -> Vec<u8> {
        if self.deepseek {
            deepseek::responses_history(body)
        } else {
            body
        }
    }

    /// Sets the upstream model and applies the suffix's thinking. Returns the body, the
    /// payload-rule baseline (`Rules::baseline` of the upload with the upstream model) and the
    /// client's model.
    pub(super) fn prepare(&self, mut upload: Vec<u8>, target: Format) -> Result<Prepared, ExecError> {
        let requested = gj::get(&upload, "model").str().trim().to_owned();
        let requested = if requested.is_empty() {
            self.attempt.model.trim().to_owned()
        } else {
            requested
        };
        payload::set_str_if_different(&mut upload, "model", &self.base_model);
        let baseline = crate::payload::Rules::of(self.attempt.cfg).baseline("", &upload);
        let caps = self.attempt.resolved_model.map(|r| ModelCaps::from(&r.info));
        let body = thinking::apply_request_thinking(
            &RequestThinking {
                payload: None,
                original: None,
                model: self.attempt.model,
                // The upload is already in the target protocol.
                from: target.as_str(),
                to: target.as_str(),
                provider: &self.attempt.credential.provider,
                resolved: caps.as_ref().map(Some),
                has_request_transformer: false,
                updates_changed: false,
            },
            upload,
        )
        .map_err(|e| ExecError::local(400, FailureScope::Request, e.message))?;
        Ok((body, baseline, requested))
    }

    /// `applyPromptCacheKey`: the request's own key, else a Claude Code session's, else one
    /// derived from the provider session.
    fn prompt_cache_key(&self, compat: Option<&payload::Compat>, body: &mut Vec<u8>) {
        if !compat.is_some_and(|c| c.support_prompt_cache_key) {
            return;
        }
        let explicit = gj::get(body, "prompt_cache_key").str().trim().to_owned();
        let model = gj::get(body, "model").str().trim().to_owned();
        let client = &self.request.client;
        let key = if explicit.is_empty() {
            (self.source == Format::Claude)
                .then(|| payload::claude_code_prompt_cache(&model, body, client.headers))
                .flatten()
                .or_else(|| {
                    let sessions = (client.execution_session, client.derived_session);
                    session_cache_key(
                        &self.attempt.credential.provider,
                        &model,
                        self.source.as_str(),
                        sessions,
                    )
                })
        } else {
            Some(explicit)
        };
        if let Some(key) = key {
            payload::set_str_if_different(body, "prompt_cache_key", &key);
        }
    }

    /// The configured payload rules; only what the upstream demands of the history comes after them.
    fn rules(
        &self,
        target: Format,
        original: Option<Vec<u8>>,
        requested: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, ExecError> {
        let rules = crate::payload::Rules::of(self.attempt.cfg);
        let body = crate::payload::apply(
            &rules,
            &crate::payload::Request {
                target_executor: "",
                model: &self.base_model,
                requested_model: requested,
                protocol: target.as_str(),
                from_protocol: self.source.as_str(),
                root: "",
                original: original.as_deref().unwrap_or_default(),
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            body,
        )?;
        Ok(thinking::normalize_after_payload_rules(
            &rules,
            body,
            &self.base_model,
            target.as_str(),
            &self.attempt.credential.provider,
            || self.attempt.resolved_model.map(|r| ModelCaps::from(&r.info)),
        ))
    }
}

/// The prompt cache key of a provider session: a stable UUID over the provider, the model, the
/// client protocol and [`provider_session_uuid`]; `None` without a session.
pub(crate) fn session_cache_key(
    provider: &str,
    model: &str,
    source: &str,
    sessions: (Option<&str>, Option<&str>),
) -> Option<String> {
    let session = provider_session_uuid(provider, sessions)?;
    let identity = format!(
        "cli-proxy-api:openai-compat:prompt-cache\0{}\0{}\0{}\0{session}",
        provider.trim().go_lower(),
        model.go_lower(),
        source.trim().go_lower()
    );
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string())
}

/// `helps.ProviderSessionUUID`: the execution session, else the derived session identity,
/// as a provider-scoped stable UUID.
fn provider_session_uuid(provider: &str, (execution, derived): (Option<&str>, Option<&str>)) -> Option<String> {
    let nonempty = |s: Option<&str>| s.map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let (kind, value) = match nonempty(execution) {
        Some(execution) => ("execution-session", execution),
        None => ("derived-session", nonempty(derived)?),
    };
    let provider = provider.trim().go_lower();
    if provider.is_empty() {
        return None;
    }
    let identity = format!("cli-proxy-api\0{provider}\0{kind}\0{value}");
    Some(uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_OID, identity.as_bytes()).to_string())
}
