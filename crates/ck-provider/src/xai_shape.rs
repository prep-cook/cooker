//! The xAI request shaping of `prepareResponsesRequestTo` after translation, run by the
//! executor (`xai_exec`) on its own encoded upload, a Responses body. [`Inbound`] is what
//! shaping reads besides that body.

use crate::exec::{ExecError, FailureScope, ResolvedModel};
use crate::format::Format;
use crate::gostr::GoStr;
use crate::json as gj;
use crate::thinking::{self, ModelCaps, RequestThinking, parse_suffix};
use ck_config::Config;
use http::HeaderMap;

use crate::openai_compat_payload::{self as compat, set_bool_if_different, set_str_if_different};
use crate::xai::PROVIDER;
use crate::xai_replay as replay;
use crate::xai_request::{self as request, Prepared};
use crate::xai_response::text;
use crate::xlate::apply_patch_responses as apply_patch;

const COMPOSER_PREFIX: &str = "grok-composer-";

/// The request facts shaping reads besides the body it shapes.
pub(crate) struct Inbound<'a> {
    /// The client's protocol.
    pub source: Format,
    /// The upstream model, thinking suffix included.
    pub model: &'a str,
    /// The encoded upload before any change: a Responses body, which thinking, the session
    /// keys and the apply_patch bridge read.
    pub payload: &'a [u8],
    pub headers: &'a HeaderMap,
    pub resolved: Option<&'a ResolvedModel>,
    pub execution_session: Option<&'a str>,
    pub derived_session: Option<&'a str>,
    /// The caller's client key; empty when client auth is off.
    pub principal: &'a str,
    /// The attempt's credential: replay is namespaced by caller and credential.
    pub credential: &'a str,
}

impl Inbound<'_> {
    /// `xaiExecutionSessionID`.
    fn execution_session_id(&self) -> String {
        if let Some(s) = nonempty(self.execution_session) {
            return s.to_owned();
        }
        let key = text(&gj::get(self.payload, "prompt_cache_key"));
        if !key.is_empty() {
            return key;
        }
        // helps.DerivedSessionUUID("xai", ...).
        nonempty(self.derived_session)
            .map(derived_session_id)
            .unwrap_or_default()
    }

    /// `xaiResolveComposerSessionID`: the conversation id Grok composer models need.
    fn composer_session_id(&self, base_model: &str) -> String {
        let session = self.execution_session_id();
        if !session.is_empty() {
            return session;
        }
        if !base_model.trim().go_lower().starts_with(COMPOSER_PREFIX) {
            return String::new();
        }
        if let Some(key) = compat::claude_code_prompt_cache(base_model, self.payload, self.headers) {
            return key;
        }
        uuid::Uuid::new_v4().to_string()
    }
}

pub(crate) fn derived_session_id(derived: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_OID,
        format!("cli-proxy-api\0{PROVIDER}\0derived-session\0{derived}").as_bytes(),
    )
    .to_string()
}

fn nonempty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

/// The shaping of `prepareResponsesRequestTo` after translation: thinking, the upstream
/// model and stream flag, the tool and input rewrites, reasoning replay and the session id.
/// The payload rules are not applied: they run last, on the caller's finished body.
pub(crate) fn shape(
    inbound: &Inbound<'_>,
    cfg: &Config,
    store: Option<&replay::Store>,
    stream: bool,
    body: Vec<u8>,
) -> Result<Prepared, ExecError> {
    let base_model = parse_suffix(inbound.model).model_name;
    // cliproxyauth.ResolvedModelInfo, bound by dispatch for configured xai-api-key models.
    let caps = inbound.resolved.map(|r| ModelCaps::from(&r.info));
    let mut body = thinking::apply_request_thinking(
        &RequestThinking {
            payload: Some(inbound.payload),
            original: Some(inbound.payload),
            model: inbound.model,
            from: Format::OpenAIResponse.as_str(),
            // Go passes the executor identifier as the target format.
            to: PROVIDER,
            provider: PROVIDER,
            resolved: caps.as_ref().map(Some),
            has_request_transformer: false,
            updates_changed: false,
        },
        body,
    )
    .map_err(|e| ExecError::local(e.status(), FailureScope::Request, e.message))?;
    set_str_if_different(&mut body, "model", &base_model);
    set_bool_if_different(&mut body, "stream", stream);
    for key in ["previous_response_id", "prompt_cache_retention", "stream_options"] {
        gj::delete(&mut body, key);
    }
    let settings = crate::wire_codex_client::Settings::from_config(cfg);
    if let Some(next) = crate::wire_codex_client::rewrite_multi_agent_v2_input(inbound.headers, &body, &settings, false)
    {
        body = next;
    }
    // Before the first rewrite that copies a namespace name onto each of its tools.
    request::check_namespace_bytes(&body)?;
    let mut apply_patch = apply_patch::State::new(Format::OpenAIResponse, inbound.payload, inbound.payload);
    // A plain Go error (translator/common NormalizeApplyPatchResponsesRequest).
    body = apply_patch::normalize_executor_request(&body, Some(inbound.payload))
        .map_err(crate::openai_compat::plain_err)?;
    let (body, tools) = request::shape_tools(body, cfg, &mut apply_patch)?;
    let replay_scope = replay::scope(inbound, &body);
    let body = match store {
        Some(store) => replay::apply(store, &replay_scope, body),
        None => body,
    };
    let mut body = request::shape_input(body, &tools);
    let session_id = inbound.composer_session_id(&base_model);
    if !session_id.is_empty() {
        set_str_if_different(&mut body, "prompt_cache_key", &session_id);
    }
    Ok(Prepared {
        base_model,
        body,
        namespace_tools: tools.namespace_tools,
        session_id,
        replay_scope,
        web_search_alias: tools.web_search_alias,
        apply_patch,
    })
}

/// The `/responses/compact` body of `executeCompactRequest`: no stream flag, tools,
/// sampling or limit members, and no compaction trigger; the client's response id kept.
pub(crate) fn compact_body(mut body: Vec<u8>, previous_response_id: &str) -> Vec<u8> {
    for field in ["stream", "tools"] {
        gj::delete(&mut body, field);
    }
    body = request::normalize_tool_choice_for_tools(body);
    for field in ["max_output_tokens", "temperature", "top_p", "top_k", "stop"] {
        gj::delete(&mut body, field);
    }
    body = crate::xai::remove_input_items(body, "compaction_trigger");
    if !previous_response_id.is_empty() {
        gj::set_str(&mut body, "previous_response_id", previous_response_id);
    }
    body
}
