//! Alpha search: the request rewrite and the upstream call.

use super::*;

impl CodexExecutor {
    /// The URL an Alpha Search posts to; `None` for an API key without a base URL.
    pub(crate) fn alpha_search_url_for(&self, view: &View<'_>) -> Option<String> {
        if !view.api_key {
            return Some(format!("{}/alpha/search", self.alpha_base_url));
        }
        let base = view.attr("base_url").trim();
        (!base.is_empty()).then(|| format!("{}/alpha/search", base.trim_end_matches('/')))
    }

    /// The upstream call of one Alpha Search: URL, headers and body, with every refusal that
    /// needs no network (API key base URL, Sign in with ChatGPT token) decided here.
    pub(crate) fn alpha_call(
        &self,
        view: &View<'_>,
        settings: &Settings,
        body: &[u8],
        client: &HeaderMap,
        upstream_model: &str,
    ) -> Result<AlphaCall, ExecError> {
        let mut body = sanitize_alpha_search(body);
        let Some(url) = self.alpha_search_url_for(view) else {
            return Err(ExecError::local(
                503,
                FailureScope::Credential,
                "Codex Alpha Search API key base URL unavailable",
            ));
        };
        if view.api_key && !upstream_model.trim().is_empty() {
            body = rewrite_alpha_search_model(body, upstream_model.trim());
        }
        // `PrepareRequest` (inside `NewHttpRequest`): Sign in with ChatGPT needs its token.
        crate::codex_siwc::require_token(view.credential)?;
        let headers = alpha_headers(view, settings, client);
        Ok(AlphaCall { url, headers, body })
    }
}

fn alpha_headers(view: &View<'_>, settings: &Settings, client: &HeaderMap) -> HeaderMap {
    let mut headers = HeaderMap::new();
    let mut set = |name: &'static str, value: &str| {
        if let Ok(value) = http::HeaderValue::from_bytes(value.as_bytes()) {
            headers.insert(name, value);
        }
    };
    set("content-type", "application/json");
    set("accept", "application/json");
    let agent = request::header(client, "user-agent").trim();
    let codex_client = crate::wire_codex_client::is_codex_client_user_agent(agent);
    if view.api_key {
        set("originator", "codex_cli_rs");
    } else if codex_client {
        let originator = request::header(client, "originator").trim();
        let product = agent.split_once('/').map_or(agent, |(product, _)| product);
        set("originator", if originator.is_empty() { product } else { originator });
        set("user-agent", agent);
    } else {
        // A generic client's version and originator do not describe the server's agent.
        let default = &settings.default_user_agent;
        set("originator", request::ORIGINATOR);
        set(
            "user-agent",
            if default.is_empty() {
                request::USER_AGENT
            } else {
                default
            },
        );
    }
    let version = request::header(client, "version").trim();
    if (view.api_key || codex_client) && !version.is_empty() {
        set("version", version);
    }
    for name in ["session_id", "x-client-request-id"] {
        let value = request::header(client, name).trim();
        if !value.is_empty() {
            set(name, value);
        }
    }
    if let Some(account) = view
        .credential
        .str("account_id")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        set("chatgpt-account-id", account);
    }
    // PrepareRequest: bearer from the API key or access token, then operator headers.
    if !view.token.trim().is_empty() {
        set("authorization", &format!("Bearer {}", view.token));
    }
    for (name, value) in request::custom_headers(view, client) {
        if let (Ok(name), Ok(value)) = (
            http::HeaderName::try_from(name.as_str()),
            http::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            headers.insert(name, value);
        }
    }
    if view.api_key {
        headers.insert(http::header::USER_AGENT, http::HeaderValue::from_static("cooker"));
    }
    headers
}

/// What an Alpha Search sends upstream.
pub(crate) struct AlphaCall {
    pub url: String,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

/// Go reads at most 32 MiB of an Alpha Search response, whatever its status.
pub(crate) const ALPHA_SEARCH_MAX_RESPONSE: usize = 32 << 20;

/// `sanitizeCodexAlphaSearchBody`: drop prompt-cache fields, re-marshalling only when one
/// was present (Go's map round trip sorts keys and compacts).
pub fn sanitize_alpha_search(body: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(body) else {
        return body.to_vec();
    };
    crate::codex_json::go_remarshal_object(text, |members| {
        let a = members.remove("prompt_cache_key").is_some();
        let b = members.remove("prompt_cache_retention").is_some();
        a || b
    })
    .map(String::into_bytes)
    .unwrap_or_else(|| body.to_vec())
}

/// `rewriteCodexAlphaSearchModel`.
pub(super) fn rewrite_alpha_search_model(body: Vec<u8>, model: &str) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(&body) else {
        return body;
    };
    let quoted = crate::codex_json::go_quote(model, true);
    crate::codex_json::go_remarshal_object(text, |members| match members.get_mut("model") {
        Some(current) if *current != quoted => {
            *current = quoted.clone();
            true
        }
        _ => false,
    })
    .map(String::into_bytes)
    .unwrap_or(body)
}
