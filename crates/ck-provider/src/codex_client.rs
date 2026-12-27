//! What the executors that serve Codex clients share (executor/helps/codex_multi_agent_v2.go):
//! the `crate::wire_codex_client` rewrites around Antigravity's request translation and the
//! rewrite for a Responses credential.

use crate::format::Format;
use crate::wire_codex_client::{self as cc, Settings};
use crate::xlate::RequestCtx;
use ck_config::Config;
use http::HeaderMap;

/// The client side of one translation: its headers and the config the executor reads.
pub(crate) struct Client<'a> {
    pub headers: &'a HeaderMap,
    pub settings: Settings,
}

impl<'a> Client<'a> {
    /// The executor's own config, as Go's executors pass `e.cfg`.
    pub fn new(headers: &'a HeaderMap, cfg: &Config) -> Self {
        Self {
            headers,
            settings: Settings::from_config(cfg),
        }
    }
}

/// `TranslateRequestEnvelopeWithCodexMultiAgentV2`: the Responses orphan-delegation and
/// multi-agent v2 rewrites, then `crate::xlate::translate_request_envelope` with the
/// attempt's model info.
pub(crate) fn translate_request_envelope(
    from: Format,
    to: Format,
    ctx: &RequestCtx<'_>,
    body: &[u8],
    client: &Client<'_>,
    model_info: Option<&crate::registry::ModelInfo>,
) -> Result<Vec<u8>, crate::xlate::Error> {
    let mut payload = body.to_vec();
    if from == Format::OpenAIResponse {
        if let Some(next) =
            cc::rewrite_orphan_delegation_input(client.headers, &payload, client.settings.orphan_delegation)
        {
            payload = next;
        }
        if let Some(next) = cc::rewrite_multi_agent_v2_input(client.headers, &payload, &client.settings, false) {
            payload = next;
        }
    }
    crate::xlate::translate_request_envelope(from, to, ctx, &payload, model_info)
}

/// Routes whose handler runs Go's `prepareCodexMultiAgentV2Tools` before dispatch (the
/// Responses HTTP and WebSocket endpoints, not compact). For an eligible client that
/// sets Go's `CodexMultiAgentV2ToolsPreparedContextKey`.
pub(crate) fn tools_prepared(request_path: &str) -> bool {
    matches!(request_path, "/v1/responses" | "/backend-api/codex/responses")
}

/// `OptimizeCodexMultiAgentV2RequestForAuth`: the orphan rewrite, the multi-agent v2
/// optimization (the `collaboration` namespace renamed upstream; `true` means responses
/// need [`cc::restore_response`]), then the compat agent-input rewrite. `settings` must
/// come from the credential's config view (`ForAPIKey` for API keys). Tools the
/// Responses boundary already prepared only lose `message.encrypted` again.
pub(crate) fn optimize_for_auth(
    headers: &HeaderMap,
    mut body: Vec<u8>,
    settings: &Settings,
    is_compat: bool,
    tools_prepared: bool,
) -> (Vec<u8>, bool) {
    if let Some(next) = cc::rewrite_orphan_delegation_input(headers, &body, settings.orphan_delegation) {
        body = next;
    }
    let (next, optimized) =
        cc::optimize_request(headers, &body, settings, tools_prepared, cc::served_spawn_agent_models);
    if let Some(next) = next {
        body = next;
    }
    if is_compat && let Some(next) = cc::rewrite_multi_agent_v2_input(headers, &body, settings, true) {
        body = next;
    }
    (body, optimized)
}

#[cfg(test)]
#[path = "codex_client_tests.rs"]
mod tests;
