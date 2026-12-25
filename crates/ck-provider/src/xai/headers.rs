//! Upstream endpoints and request headers.

use super::*;

/// `strings.TrimSuffix(baseURL, "/") + path`.
pub(crate) fn endpoint(base: &str, path: &str) -> String {
    format!("{}{path}", base.strip_suffix('/').unwrap_or(base))
}

/// Go binds `cfg.ForAPIKey()` for API-key credentials (`executorForAuth`).
pub(crate) fn scoped<'a>(credential: &Credential, cfg: &'a Config) -> Cow<'a, Config> {
    if compat::auth_kind(credential) == "apikey" {
        cfg.for_api_key()
    } else {
        Cow::Borrowed(cfg)
    }
}

/// `applyXAIDefaultHeaders`.
fn default_headers(token: &str, stream: bool, session: &str) -> GoHeaders {
    let mut h = GoHeaders::new();
    h.set("Content-Type", "application/json");
    if !token.trim().is_empty() {
        h.set("Authorization", format!("Bearer {token}"));
    }
    h.set(
        "Accept",
        if stream {
            "text/event-stream"
        } else {
            "application/json"
        },
    );
    h.set("Connection", "Keep-Alive");
    if !session.is_empty() {
        h.set("x-grok-conv-id", session);
    }
    h
}

/// `applyXAICustomHeaders`: `header:*` attributes with the client headers and the
/// canonical session for `$CPA-SESSION-ID`.
fn apply_custom(h: &mut GoHeaders, credential: &Credential, client: &HeaderMap, session: Option<&str>) {
    let session = crate::session::cpa_session_id(session);
    for (name, value) in crate::headers::custom_headers(&credential.attributes, client, session.as_deref()) {
        h.set(&name, value);
    }
}

/// `applyXAIHeaders`.
pub(crate) fn plain_headers(c: &Credential, token: &str, stream: bool, session: &str, req: &ExecRequest) -> GoHeaders {
    request_headers(
        c,
        (token, stream, session),
        (&req.headers, req.session.as_deref()),
        false,
    )
}

/// `applyXAIChatHeaders` when `chat` (the Grok CLI identity when an OAuth credential talks to
/// the chat proxy), else `applyXAIHeaders`. `client` is the client's headers and session.
pub(crate) fn request_headers(
    c: &Credential,
    (token, stream, session): (&str, bool, &str),
    client: (&HeaderMap, Option<&str>),
    chat: bool,
) -> GoHeaders {
    let mut h = default_headers(token, stream, session);
    if chat && !using_api(c) && is_cli_chat_proxy(&chat_base_url(c)) {
        h.set("X-XAI-Token-Auth", "xai-grok-cli");
        h.set("x-grok-client-version", CLIENT_VERSION);
        h.set("User-Agent", format!("xai-grok-workspace/{CLIENT_VERSION}"));
        h.set("x-grok-client-identifier", "grok-shell");
        h.set("x-authenticateresponse", "authenticate-response");
    }
    apply_custom(&mut h, c, client.0, client.1);
    if crate::registry::dynamic::is_api_key(c) {
        h.set("User-Agent", "cooker");
    }
    h
}

/// `url.PathEscape`.
pub(crate) fn path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'$' | b'&' | b'+' | b':' | b'=' | b'@')
        {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
