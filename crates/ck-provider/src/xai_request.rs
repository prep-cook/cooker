//! Request shaping of the xAI executor (internal/runtime/executor/xai_executor_request.go
//! and the request-side helpers of xai_executor_response.go): translation to the Codex
//! Responses shape, thinking, payload rules, and the tool, tool_choice and input
//! rewrites xAI's Responses API needs.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::exec::{ExecError, ExecRequest, FailureScope};
use crate::format::Format;
use crate::gostr::GoStr;
use crate::json::{self as gj, GoValue, Kind, Res};
use crate::thinking::parse_suffix;
use crate::xlate::RequestCtx;
use ck_config::Config;

use crate::xai_replay::{self as replay, ReplayScope};
use crate::xai_response::{
    self as response, CUSTOM, FUNCTION, NAMESPACE, NamespaceRef, NamespaceRefs, WEB_SEARCH, text,
};
use crate::xlate::apply_patch_responses as apply_patch;
use crate::xlate::responses_tools::is_namespace;

use crate::xai::PROVIDER;
use crate::xai_shape::Inbound;

mod web_search;
use web_search::{
    alias_web_search_function, alias_web_search_input, ensure_native_x_search_tool, has_client_web_search_function,
    normalize_forced_hosted_tool_choice, prune_orphaned_tool_choice, requires_hosted_tool_only_any,
    resolve_web_search_alias,
};
mod tools;
use tools::{function_tool_names, normalize_tools, promote_additional_tools, should_fold_namespace_tools};
mod input;
pub(crate) use input::normalize_tool_choice_for_tools;
use input::{
    collect_namespace_refs, normalize_image_refs, normalize_input_custom_tool_calls,
    normalize_input_namespace_tool_calls, normalize_namespace_tool_choice,
};
const IMAGE_GENERATION: &str = "image_generation";
const TOOL_SEARCH: &str = "tool_search";
const X_SEARCH: &str = "x_search";
const CLIENT_WEB_SEARCH_ALIAS: &str = "clientfn_web_search";
pub(crate) const MAX_TOOLS: usize = 1000;
/// The most bytes of namespace names a request may repeat over its nested tools. Each nested
/// tool is sent and remembered under `namespace__name`, so a long name times many tools takes
/// gigabytes; a thousand tools under names of a kilobyte each is far past a real request.
const MAX_REPEATED_NAMESPACE_BYTES: usize = 1 << 20;
const CODEX_APP_NAMESPACE: &str = "codex_app";
const AUTOMATION_UPDATE: &str = "automation_update";
const SAFE_FUNCTION_PARAMETERS: &str = r#"{"type":"object","properties":{},"additionalProperties":true}"#;
const X_SEARCH_TOOL: &str = r#"{"type":"x_search"}"#;

/// `xaiPreparedRequest`.
pub(crate) struct Prepared {
    pub base_model: String,
    pub original_payload: Vec<u8>,
    pub body: Vec<u8>,
    pub namespace_tools: NamespaceRefs,
    pub session_id: String,
    pub replay_scope: ReplayScope,
    pub web_search_alias: String,
    /// `helps.ApplyPatchResponsesState`.
    pub apply_patch: apply_patch::State,
    /// Go `finalizePayload`'s captured baseline and target protocol.
    pub rule_original: Vec<u8>,
    pub rule_protocol: Format,
}

impl Prepared {
    /// Go `prepared.finalizePayload`: the payload rules, run on a fully prepared body
    /// immediately before it is sent or framed.
    pub(crate) fn finalize(&self, cfg: &Config, req: &ExecRequest, body: Vec<u8>) -> Result<Vec<u8>, ExecError> {
        crate::payload_barrier::Barrier {
            executor: PROVIDER,
            model: &self.base_model,
            protocol: self.rule_protocol.as_str(),
            root: "",
            original: &self.rule_original,
        }
        .apply(cfg, req, body)
    }

    /// [`Self::finalize`] on the prepared body.
    pub(crate) fn finalize_body(&mut self, cfg: &Config, req: &ExecRequest) -> Result<(), ExecError> {
        let body = std::mem::take(&mut self.body);
        self.body = self.finalize(cfg, req, body)?;
        Ok(())
    }
}

fn bad_request(message: impl Into<String>) -> ExecError {
    ExecError::local(400, FailureScope::Request, message)
}

/// Refuse generation constraints before translation can discard their native spelling.
fn validate_controls(body: &[u8], source: Format) -> Result<(), ExecError> {
    let root = gj::parse(body);
    for &(canonical, snake, camel) in crate::codec::responses::request::XAI_REFUSED_CONTROLS {
        let parents: &[&str] = if source == Format::Gemini {
            &["generation_config", "generationConfig"]
        } else {
            &[""]
        };
        for parent in parents {
            let nested = (!parent.is_empty()).then(|| root.get(parent));
            let controls = nested.as_ref().unwrap_or(&root);
            for field in [canonical, snake, camel] {
                let value = controls.get(field);
                if !value.exists() || value.kind == Kind::Null {
                    continue;
                }
                let refused = match canonical {
                    "n" => value.int() != 1,
                    "logprobs" => value.kind != Kind::False,
                    "response_format" => value.get("type").str() == "json_object",
                    _ => true,
                };
                if refused {
                    return Err(bad_request(format!("xAI Responses cannot preserve {field}")));
                }
            }
        }
    }
    Ok(())
}

/// `opts.OriginalRequest`, else the payload.
pub(crate) fn original(req: &ExecRequest) -> &[u8] {
    if req.original_body.is_empty() {
        &req.body
    } else {
        &req.original_body
    }
}

/// `upstream.xai.inject-x-search`, shared by OAuth and API-key credentials.
pub(crate) fn inject_x_search(cfg: &Config) -> bool {
    cfg.document
        .get("upstream")
        .and_then(|p| p.get("xai"))
        .and_then(|x| x.get("inject-x-search"))
        .and_then(serde_yaml_ng::Value::as_bool)
        .unwrap_or(false)
}

/// `TranslateRequestWithAPIKeyModelCompatibility(AndUpdateIntent)ForExecutor` with
/// target executor xai (Codex-client rewrites, then the pair or its compat variant).
// ponytail: the configuration-update intent crate::codex_client reports is not read
// here yet, so thinking always sees `updates_changed: false`; xAI's port reads it.
fn translate(
    req: &ExecRequest,
    client: &crate::codex_client::Client<'_>,
    to: Format,
    model: &str,
    stream: bool,
    body: &[u8],
) -> Result<Vec<u8>, ExecError> {
    crate::codex_client::translate_request(
        req.source_format,
        to,
        &RequestCtx {
            model,
            stream,
            tool_search: false,
        },
        body,
        client,
    )
    .map_err(|e| bad_request(e.to_string()))
}

/// `preserveXAIResponsesOutputControls`: output limits and sampling controls the
/// translator drops are copied from the client body.
fn preserve_output_controls(mut body: Vec<u8>, source: &[u8], from: Format) -> Vec<u8> {
    let usable = |r: &Res<'_>| r.exists() && r.kind != Kind::Null;
    let max = match from {
        Format::OpenAI => {
            let mct = gj::get(source, "max_completion_tokens");
            if usable(&mct) {
                mct
            } else {
                gj::get(source, "max_tokens")
            }
        }
        Format::OpenAIResponse => gj::get(source, "max_output_tokens"),
        _ => return body,
    };
    if usable(&max) {
        gj::set_raw(&mut body, "max_output_tokens", max.raw());
    }
    for field in [
        "temperature",
        "top_p",
        "top_k",
        "parallel_tool_calls",
        "safety_identifier",
        "search_parameters",
    ] {
        let value = gj::get(source, field);
        if usable(&value) {
            gj::set_raw(&mut body, field, value.raw());
        }
    }
    body
}

/// `prepareResponsesRequestTo`: the client body translated to the Responses shape, then
/// [`crate::xai_shape::shape`].
pub(crate) fn prepare(
    req: &ExecRequest,
    cfg: &Config,
    stream: bool,
    to: Format,
    replay_store: &replay::Store,
    downstream_websocket: bool,
) -> Result<Prepared, ExecError> {
    if req.alt.as_deref() != Some(crate::xai::COMPACT_ALT) {
        validate_controls(&req.body, req.source_format)?;
    }
    let base_model = parse_suffix(&req.model).model_name;
    let original_payload = original(req).to_vec();
    let is_compat = req.resolved_model.as_ref().is_some_and(|r| r.is_compat());
    let client = crate::codex_client::Client::new(&req.headers, cfg, PROVIDER, is_compat);
    let original_translated = translate(req, &client, to, &base_model, stream, &original_payload);
    let body = translate(req, &client, to, &base_model, stream, &req.body)?;
    let original_translated = crate::translate::baseline_or_working(original_translated, &body);
    let original_translated = preserve_output_controls(original_translated, &original_payload, req.source_format);
    let body = preserve_output_controls(body, &req.body, req.source_format);
    let mut inbound = Inbound::of(req);
    inbound.downstream_websocket = downstream_websocket;
    let mut prepared = crate::xai_shape::shape(
        &inbound,
        cfg,
        Some(replay_store),
        stream,
        to,
        body,
        &original_translated,
    )?;
    prepared.original_payload = original_payload;
    prepared.rule_original = original_translated;
    Ok(prepared)
}

/// Refuses tools whose namespace names would be repeated past
/// [`MAX_REPEATED_NAMESPACE_BYTES`]; to run before anything qualifies a nested tool's name.
pub(crate) fn check_namespace_bytes(body: &[u8]) -> Result<(), ExecError> {
    let repeated = |tools: Res<'_>| -> usize {
        if !tools.is_array() {
            return 0;
        }
        let bytes = |tool: &Res<'_>| {
            if !is_namespace(tool) {
                return 0;
            }
            let mut nested = tool.get("tools");
            if !nested.is_array() {
                nested = tool.get("children");
            }
            tool.get("name").bytes().len().saturating_mul(nested.array().len())
        };
        tools.array().iter().map(bytes).fold(0, usize::saturating_add)
    };
    let mut total = repeated(gj::get(body, "tools"));
    let input = gj::get(body, "input");
    if input.is_array() {
        for item in input.array() {
            if &*item.get("type").bytes() == b"additional_tools" {
                total = total.saturating_add(repeated(item.get("tools")));
            }
        }
    }
    if total > MAX_REPEATED_NAMESPACE_BYTES {
        return Err(bad_request(
            "xAI supports at most 1 MiB of namespace names repeated over their tools",
        ));
    }
    Ok(())
}

/// What the tool rewrites leave besides the body.
pub(crate) struct Tools {
    pub fold: bool,
    pub namespace_tools: NamespaceRefs,
    pub web_search_alias: String,
}

/// The `tools` and `tool_choice` rewrites of `prepareResponsesRequestTo`; folded namespace
/// dispatchers holding a patch tool are registered with `apply_patch`.
pub(crate) fn shape_tools(
    mut body: Vec<u8>,
    cfg: &Config,
    apply_patch: &mut apply_patch::State,
) -> Result<(Vec<u8>, Tools), ExecError> {
    let will_inject = inject_x_search(cfg);
    let fold = should_fold_namespace_tools(&body, will_inject);
    let namespace_tools = collect_namespace_refs(&body, fold);
    for (name, r) in &namespace_tools {
        if r.dispatcher {
            apply_patch.add_dispatcher(name, &r.namespace);
        }
    }
    body = normalize_tools(body, fold);
    body = promote_additional_tools(body);
    let mut web_search_alias = String::new();
    if has_client_web_search_function(&body, &namespace_tools) {
        web_search_alias = resolve_web_search_alias(&body);
        body = alias_web_search_function(body, &web_search_alias, &namespace_tools);
    }
    body = normalize_namespace_tool_choice(body, fold);
    body = prune_orphaned_tool_choice(body);
    body = normalize_forced_hosted_tool_choice(body, WEB_SEARCH);
    body = normalize_forced_hosted_tool_choice(body, IMAGE_GENERATION);
    body = normalize_tool_choice_for_tools(body);
    if will_inject && !requires_hosted_tool_only_any(&body) {
        body = ensure_native_x_search_tool(body);
    }
    if gj::get(&body, "tools").array().len() > MAX_TOOLS {
        return Err(bad_request("xAI supports at most 1000 tools"));
    }
    let tools = Tools {
        fold,
        namespace_tools,
        web_search_alias,
    };
    Ok((body, tools))
}

/// The `input` rewrites of `prepareResponsesRequestTo` after reasoning replay, with the
/// instructions, `stop` and image references.
pub(crate) fn shape_input(mut body: Vec<u8>, tools: &Tools) -> Vec<u8> {
    body = normalize_input_custom_tool_calls(body);
    body = normalize_input_namespace_tool_calls(body, tools.fold);
    if !tools.web_search_alias.is_empty() {
        body = alias_web_search_input(body, &tools.web_search_alias, &tools.namespace_tools);
    }
    body = response::normalize_input_reasoning_items(body);
    body = response::sanitize_input_encrypted_content(body);
    crate::wire_codex_client::normalize_codex_instructions(&mut body);
    // stop is a Chat Completions field xAI's Responses API rejects.
    gj::delete(&mut body, "stop");
    normalize_image_refs(body)
}

#[cfg(test)]
mod tests;
