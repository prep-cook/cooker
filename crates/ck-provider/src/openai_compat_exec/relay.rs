//! One relayed request: preparation and session keys.

use super::*;

/// What `prepare` returns: the body, the payload-rule baseline and the client's model.
type Prepared = (Vec<u8>, Option<Vec<u8>>, String);

/// What the upload adjustments read besides the upload itself.
pub(super) struct Relay<'r> {
    attempt: &'r Attempt<'r>,
    request: &'r Request<'r>,
    /// The upstream model without its thinking suffix.
    pub(super) base_model: String,
    /// The client's protocol, named as payload rules and cache keys name it.
    source: &'static str,
}

impl<'r> Relay<'r> {
    pub(super) fn new(attempt: &'r Attempt<'r>, request: &'r Request<'r>) -> Result<Self, ExecError> {
        Ok(Self {
            attempt,
            request,
            base_model: parse_suffix(attempt.model).model_name.trim().to_owned(),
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
        body = payload::normalize_max_tokens(body, mct);
        self.prompt_cache_key(compat, &mut body);
        if stream {
            payload::set_bool_if_different(&mut body, "stream_options.include_usage", true);
        }
        self.rules(Format::OpenAI, original, &requested, body)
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
            body = payload::sanitize_reasoning_encrypted_content(body);
            return self.rules(target, original, &requested, body);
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
        Ok(payload::sanitize_reasoning_encrypted_content(body))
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
            (self.source == Format::Claude.as_str())
                .then(|| payload::claude_code_prompt_cache(&model, body, client.headers))
                .flatten()
                .or_else(|| {
                    let sessions = (client.execution_session, client.derived_session);
                    session_cache_key(&self.attempt.credential.provider, &model, self.source, sessions)
                })
        } else {
            Some(explicit)
        };
        if let Some(key) = key {
            payload::set_str_if_different(body, "prompt_cache_key", &key);
        }
    }

    /// The configured payload rules, the last change to the body.
    fn rules(
        &self,
        target: Format,
        original: Option<Vec<u8>>,
        requested: &str,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, ExecError> {
        let rules = crate::payload::Rules::of(self.attempt.cfg);
        crate::payload::apply(
            &rules,
            &crate::payload::Request {
                target_executor: "",
                model: &self.base_model,
                requested_model: requested,
                protocol: target.as_str(),
                from_protocol: self.source,
                root: "",
                original: original.as_deref().unwrap_or_default(),
                request_path: self.request.client.route,
                headers: Some(self.request.client.headers),
            },
            body,
        )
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

/// The client's protocol, as `Format` names it.
pub(super) fn source(doc: &Document) -> codec::Result<&'static str> {
    let x = doc.required(doc.root(), "x_ck")?;
    let protocol = doc.required(x, "original_protocol")?;
    for (name, format) in [
        ("chat", Format::OpenAI),
        ("responses", Format::OpenAIResponse),
        ("anthropic", Format::Claude),
        ("gemini", Format::Gemini),
    ] {
        if doc.string_is(protocol, name)? {
            return Ok(format.as_str());
        }
    }
    Err(codec::Error::Schema)
}

/// Whether the upstream streams: as the client's `stream` member says. A Gemini client
/// states it only in its route, which the request handle does not carry, so it streams.
pub(super) fn streaming(doc: &Document) -> codec::Result<bool> {
    match doc.member(doc.root(), "stream")? {
        Some(node) => Ok(matches!(doc.node(node)?.value, Value::Bool(true))),
        None => Ok(source(doc)? == Format::Gemini.as_str()),
    }
}

/// The encoded upload as one body; the HTTP client takes ownership of it.
pub(super) fn copy(lease: &ScratchLease) -> Result<Vec<u8>, ExecError> {
    let mut body = Vec::with_capacity(lease.len());
    while body.len() < lease.len() {
        let chunk = lease
            .chunk(body.len())
            .map_err(|e| encoding(codec::Error::Storage(e)))?;
        body.extend_from_slice(chunk);
    }
    Ok(body)
}

/// A failure before anything was sent: a storage failure maps by its inner error;
/// anything else is a gateway defect, since the request passed this destination's fence.
pub(crate) fn encoding(error: codec::Error) -> ExecError {
    match error {
        codec::Error::Storage(ck_stream::Error::StorageExhausted | ck_stream::Error::Io(_)) => {
            ExecError::local(503, FailureScope::Request, "stream.storage_exhausted")
        }
        codec::Error::Storage(ck_stream::Error::Gone) => ExecError::local(410, FailureScope::Request, "stream.gone"),
        error => ExecError::local(500, FailureScope::Request, format!("request encoding failed: {error}")),
    }
}
