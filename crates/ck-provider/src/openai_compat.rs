// Source: prep-cook/cooker 546ca49d crates/ck-exec/src/openai_compat.rs
//! OpenAI-compatible upstreams (internal/runtime/executor/openai_compat_executor.go):
//! configured providers reached with a bearer API key at `base_url`, speaking Chat
//! Completions, Responses compact and the Images API.

use std::collections::VecDeque;
use std::time::SystemTime;

use crate::credential::Credential;
use crate::exec::{ExecError, ExecRequest, ExecResponse, ExecStream, FailureScope, Operation, ResponseBody};
use crate::format::Format;
use crate::xlate::{RequestCtx, ResponseCtx, StreamTranslator};
use bytes::Bytes;
use ck_config::Config;
use futures_util::StreamExt;

use crate::json as gj;
use crate::thinking::{self, ModelCaps, RequestThinking, parse_suffix};

use crate::gemini_stream::ClaudeInputTokens;
use crate::multipart;
use crate::openai_compat_go as go;
use crate::openai_compat_headers::base_headers;
use crate::openai_compat_http::{self as wire, Clients, GoHeaders};
use crate::openai_compat_payload as payload;

#[path = "openai_compat_chat.rs"]
mod chat;
#[path = "openai_compat_stream.rs"]
mod stream;
pub(crate) use chat::chat_with;
use stream::frames;

pub const USER_AGENT: &str = "cooker";
const COMPACT_ALT: &str = "responses/compact";
/// `scanner.Buffer(nil, 52_428_800)`.
pub(crate) const MAX_LINE: usize = 52_428_800;
/// helps.ApplyPatchUpstreamErrorMessage: Go's error for an empty or rejected translation.
const EMPTY_TRANSLATION: &str = crate::xlate::APPLY_PATCH_UPSTREAM_ERROR;

/// Providers this executor serves: `openai-compatibility` and `openai-compatible-<name>`
/// (util.OpenAICompatibleProviderKey).
pub fn handles(provider: &str) -> bool {
    provider == "openai-compatibility" || provider.starts_with("openai-compatible-")
}

#[derive(Default)]
pub struct OpenAICompatExecutor {
    clients: Clients,
    // Only proved Chat routes. Fixed entry size, no retained header values or API keys.
    pub(crate) chat_routes: std::sync::Mutex<std::collections::HashSet<[u8; 32]>>,
}

/// Go's plain `statusErr`: never credential-scoped, so a 429 cools only the model
/// (`IsCredentialScoped` is false); other failures by status.
pub(crate) fn scope_for(status: u16) -> FailureScope {
    match status {
        429 => FailureScope::Model,
        401 | 402 | 403 | 408 | 500.. => FailureScope::Credential,
        _ => FailureScope::Request,
    }
}

/// A plain Go error (no status code): no status, scope or retry semantics, which the
/// server models as a transport fault; Go's handler answers 500 with its text.
pub(crate) fn plain_err(message: impl Into<String>) -> ExecError {
    ExecError::local(500, FailureScope::Transport, message)
}

/// `statusErr{code, msg}`: an empty message reads `status N`.
pub(crate) fn status_err(status: u16, message: impl Into<String>) -> ExecError {
    let message = message.into();
    let message = if message.is_empty() {
        format!("status {status}")
    } else {
        message
    };
    ExecError::local(status, scope_for(status), message)
}

/// A chat non-2xx response: `newOpenAICompatStatusError` over the error body, which is
/// captured like Go's `AppendAPIResponseChunk` (read errors ignored, `b, _ :=
/// io.ReadAll`).
async fn upstream_error(upstream: wire::Upstream, capture: &wire::Capture) -> ExecError {
    let (status, headers, body) = wire::read_error_body(upstream).await;
    capture.chunk(&body);
    status_error(status, headers, body, true)
}

/// `newOpenAICompatStatusError`: the upstream's status and its body as received, an empty or
/// non-UTF-8 one included; the retry hint is read from the headers and body, never rewritten.
pub(crate) fn status_error(status: u16, headers: http::HeaderMap, body: Bytes, with_retry: bool) -> ExecError {
    let retry_after = with_retry
        .then(|| payload::retry_after(status, &headers, &body, SystemTime::now()))
        .flatten();
    ExecError {
        status,
        scope: scope_for(status),
        body,
        headers: Box::new(headers),
        retry_after,
        direct: false,
        addon: None,
        upstream: true,
    }
}

pub(crate) fn credentials(credential: &Credential) -> (String, String) {
    let attr = |k: &str| {
        credential
            .attributes
            .get(k)
            .map(|v| v.trim().to_owned())
            .unwrap_or_default()
    };
    (attr("base_url"), attr("api_key"))
}

pub(crate) fn missing_base_url() -> ExecError {
    ExecError::local(401, FailureScope::Credential, "missing provider baseURL")
}

/// `strings.TrimSuffix(baseURL, "/") + path`: one slash only, like Go.
pub(crate) fn endpoint(base_url: &str, path: &str) -> String {
    format!("{}{path}", base_url.strip_suffix('/').unwrap_or(base_url))
}

fn not_registered(what: &str, from: Format, to: Format) -> ExecError {
    ExecError::local(
        501,
        FailureScope::Request,
        format!(
            "{what} translation {} -> {} is not registered",
            from.as_str(),
            to.as_str()
        ),
    )
}

/// `helps.TranslateRequestWithAPIKeyModelCompatibilityAndUpdateIntent` for this executor
/// (no target executor): Codex-client rewrites, then the pair or its compat variant.
// ponytail: the configuration-update intent crate::codex_client reports is not read
// here yet, so thinking always sees `updates_changed: false`, and equal original and
// working payloads are translated twice (Go translates once); the OpenAI-compatible
// port reads it.
fn translate_body(
    req: &ExecRequest,
    cfg: &Config,
    target: Format,
    model: &str,
    stream: bool,
    body: &[u8],
    is_compat: bool,
) -> Result<Vec<u8>, ExecError> {
    let client = crate::codex_client::Client::new(&req.headers, cfg, "", is_compat);
    crate::codex_client::translate_request(
        req.source_format,
        target,
        &RequestCtx {
            model,
            stream,
            tool_search: false,
        },
        body,
        &client,
    )
    .map_err(|e| ExecError::local(400, FailureScope::Request, e.to_string()))
}

/// `opts.OriginalRequest`, else the payload.
fn original_payload(req: &ExecRequest) -> &[u8] {
    if req.original_body.is_empty() {
        &req.body
    } else {
        &req.original_body
    }
}

/// `helps.ApplyPayloadConfigWithRequest` (no target executor) on the translated body;
/// `original` is the translated original request.
fn apply_payload_rules(
    cfg: &Config,
    req: &ExecRequest,
    model: &str,
    target: Format,
    original: &[u8],
    body: Vec<u8>,
) -> Vec<u8> {
    let rules = crate::payload::Rules::from_config(cfg);
    crate::payload::apply(
        &rules,
        &crate::payload::Request {
            target_executor: "",
            model,
            requested_model: route_model(req),
            protocol: target.as_str(),
            from_protocol: req.source_format.as_str(),
            root: "",
            original,
            request_path: &req.request_path,
            headers: Some(&req.headers),
        },
        body,
    )
}

/// `helps.ApplyRequestThinking` with the capabilities bound to this attempt.
fn apply_thinking(
    body: Vec<u8>,
    req: &ExecRequest,
    target: Format,
    provider: &str,
    resolved: Option<&ModelCaps>,
) -> Result<Vec<u8>, ExecError> {
    thinking::apply_request_thinking(
        &RequestThinking {
            payload: Some(&req.body[..]),
            original: Some(&req.original_body[..]),
            model: &req.model,
            from: req.source_format.as_str(),
            to: target.as_str(),
            provider,
            resolved: resolved.map(Some),
            has_request_transformer: crate::xlate::pair(req.source_format, target).is_some(),
            updates_changed: false,
        },
        body,
    )
    .map_err(|e| ExecError::local(400, FailureScope::Request, e.message))
}

/// `util.ApplyCustomHeadersFromAttrs` with the client headers and the canonical session.
fn apply_custom(headers: &mut GoHeaders, credential: &Credential, req: &ExecRequest) {
    let session = crate::session::cpa_session_id(req.session.as_deref());
    for (name, value) in crate::headers::custom_headers(&credential.attributes, &req.headers, session.as_deref()) {
        headers.set(&name, value);
    }
}

impl OpenAICompatExecutor {
    /// Uses `client` for credentials without a proxy (tests pass a plain client).
    pub fn with_client(client: wreq::Client) -> Self {
        Self {
            clients: Clients::new(client),
            chat_routes: Default::default(),
        }
    }

    /// The HTTP client of `credential`'s effective proxy.
    pub(crate) fn client(&self, credential: &Credential, cfg: &Config) -> wreq::Client {
        self.clients.for_credential(credential, cfg)
    }

    pub async fn execute(
        &self,
        credential: &Credential,
        req: ExecRequest,
        cfg: &Config,
    ) -> Result<ExecResponse, ExecError> {
        match req.operation {
            Operation::CountTokens => count_tokens(credential, &req, cfg),
            Operation::Generate => self.chat(credential, req, cfg).await,
        }
    }

    /// Execute (`stream` false) and ExecuteStream (`stream` true) for chat and compact.
    async fn chat(&self, credential: &Credential, req: ExecRequest, cfg: &Config) -> Result<ExecResponse, ExecError> {
        let (base_url, api_key) = credentials(credential);
        let compat = payload::resolve_compat(credential, cfg);
        let client = self.clients.for_credential(credential, cfg);
        chat_with(
            &client,
            credential,
            req,
            cfg,
            (&base_url, &api_key, true),
            compat.as_ref(),
        )
        .await
    }
}

/// `prepareOpenAICompatImagesPayload`.
pub(crate) fn prepare_images_payload(
    body: &[u8],
    model: &str,
    content_type: &str,
    stream: bool,
) -> Result<(Bytes, String), ExecError> {
    if go::json_valid(body) {
        let mut body = body.to_vec();
        if !model.is_empty() {
            payload::set_str_if_different(&mut body, "model", model);
        }
        if stream {
            payload::set_bool_if_different(&mut body, "stream", true);
        } else {
            gj::delete(&mut body, "stream");
        }
        return Ok((Bytes::from(body), "application/json".into()));
    }
    let Some(boundary) = multipart::boundary(content_type) else {
        return Ok((Bytes::copy_from_slice(body), content_type.to_owned()));
    };
    // Go returns a plain error here; the handler answers 500.
    let boundary = boundary.map_err(plain_err)?;
    let form =
        multipart::read_form(body, &boundary).map_err(|e| plain_err(format!("read multipart form failed: {e}")))?;
    let (out, content_type) = multipart::rewrite_images_form(&form, model, stream, false);
    Ok((Bytes::from(out), content_type))
}

/// `helps.PayloadRequestedModel`: the client's model, else the execution model.
fn route_model(req: &ExecRequest) -> &str {
    if req.requested_model.trim().is_empty() {
        req.model.trim()
    } else {
        req.requested_model.trim()
    }
}

/// `applyPromptCacheKey`.
fn prompt_cache_key(
    compat: Option<&payload::Compat>,
    provider: &str,
    req: &ExecRequest,
    base_model: &str,
    mut body: Vec<u8>,
) -> Vec<u8> {
    if !compat.is_some_and(|c| c.support_prompt_cache_key) {
        return body;
    }
    let explicit = [&req.body[..], &req.original_body[..], &body[..]]
        .into_iter()
        .map(|source| gj::get(source, "prompt_cache_key").str().trim().to_owned())
        .find(|key| !key.is_empty());
    if let Some(key) = explicit {
        payload::set_str_if_different(&mut body, "prompt_cache_key", &key);
        return body;
    }
    let model = gj::get(&body, "model").str().trim().to_owned();
    let model = if model.is_empty() { base_model.to_owned() } else { model };
    if req.source_format == Format::Claude
        && let Some(key) = payload::claude_code_prompt_cache(&model, &req.body, &req.headers)
    {
        payload::set_str_if_different(&mut body, "prompt_cache_key", &key);
        return body;
    }
    let sessions = (req.execution_session.as_deref(), req.derived_session.as_deref());
    if let Some(key) =
        crate::openai_compat_exec::session_cache_key(provider, &model, req.source_format.as_str(), sessions)
    {
        payload::set_str_if_different(&mut body, "prompt_cache_key", &key);
    }
    body
}

/// `CountTokens`: no local tokenizer: refused like a destination without a token-counting endpoint.
pub(crate) fn count_tokens(
    _credential: &Credential,
    _req: &ExecRequest,
    _cfg: &Config,
) -> Result<ExecResponse, ExecError> {
    Err(crate::pipeline::local_count_refused())
}

/// Same-format passthrough when no pair is registered: one `data:` event per frame.
struct Identity;

impl StreamTranslator for Identity {
    fn event(&mut self, event: &[u8]) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(if event.starts_with(b"data: [DONE]") {
            Vec::new()
        } else {
            vec![Bytes::from([event, b"\n\n"].concat())]
        })
    }

    fn finish(&mut self) -> Result<Vec<Bytes>, crate::xlate::Error> {
        Ok(Vec::new())
    }
}

fn trim(bytes: &[u8]) -> &[u8] {
    go::trim_space(bytes)
}

#[cfg(test)]
#[path = "openai_compat_tests.rs"]
mod tests;
