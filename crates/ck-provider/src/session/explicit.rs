//! Explicit session identifiers.

use super::*;

/// `conv:<id>` from `conversation.id` or a string `conversation` (root, else the
/// envelope's), or empty.
pub(super) fn conversation_alias(body: &Body<'_>) -> String {
    let mut conversation = body.get("conversation");
    if !conversation.exists() && body.nested {
        conversation = body.get("request").get("conversation");
    }
    let id = normalize_explicit_id(&conversation.get("id").str());
    if !id.is_empty() {
        return format!("conv:{id}");
    }
    if conversation.kind == Kind::String {
        let id = normalize_explicit_id(&conversation.str());
        if !id.is_empty() {
            return format!("conv:{id}");
        }
    }
    String::new()
}

pub(super) fn finalize(mut info: SessionInfo) -> Option<SessionInfo> {
    if info.session_id.is_empty() {
        return None;
    }
    info.session_id = bound_session_identity(&info.session_id);
    if !info.parent_session_id.is_empty() {
        info.parent_session_id = bound_session_identity(&info.parent_session_id);
    }
    if info.parent_session_id == info.session_id {
        info.parent_session_id.clear();
    }
    Some(info)
}

/// Go `$CPA-SESSION-ID` for custom headers: the session the conductor binds to the
/// executor context (`ensureCanonicalSessionMetadata` then `syncMetadataSessionToContext`):
/// `BoundSessionIdentity(CanonicalSessionID)`, which falls through the whole
/// `ExtractSessionID` chain, including the `derived:` and first-messages `msg:` fallbacks.
/// `session` is [`crate::types::Attempt::session`], which carries the LCP session when session
/// affinity bound the attempt by conversation prefix. Empty when Go's chain finds nothing.
pub fn cpa_session_id(session: Option<&str>) -> Option<String> {
    session
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(bound_session_identity)
}

/// Go metadata the session fallbacks read.
#[derive(Debug, Clone, Default)]
pub struct Meta<'a> {
    /// `execution_session_id`.
    pub execution_session: Option<&'a str>,
    /// `derived_session_id` (from [`derive_id`]).
    pub derived: Option<&'a str>,
}

/// The explicit identity, parent or alias, fork flag and source.
pub(super) fn explicit_session(
    headers: &HeaderMap,
    body: &Body<'_>,
    execution_session: Option<&str>,
) -> (String, String, bool, &'static str) {
    let Some(info) = extract::extract_from(headers, body, execution_session) else {
        return Default::default();
    };
    let mut fallback = info.parent_session_id;
    if fallback.is_empty() && info.session_id.starts_with("pck:") {
        fallback = conversation_alias(body);
    }
    (info.session_id, fallback, info.is_fork, info.source)
}

/// Resolve the session hierarchy without computing a derived identity.
pub fn session_ids(headers: &HeaderMap, payload: &[u8], meta: &Meta<'_>) -> (String, String, bool) {
    let (primary, parent, fork, _) = explicit_session(headers, &Body::new(payload), meta.execution_session);
    if !primary.is_empty() {
        return (primary, parent, fork);
    }
    let (primary, parent) = fallback_session_ids(payload, meta.derived);
    (primary, parent, false)
}

/// Use a derived identity or the first-messages hash when there is no explicit identity.
pub(super) fn fallback_session_ids(payload: &[u8], derived: Option<&str>) -> (String, String) {
    let derived = normalize_explicit_id(derived.unwrap_or_default());
    if !derived.is_empty() {
        return (format!("derived:{derived}"), String::new());
    }
    if payload.is_empty() {
        return Default::default();
    }
    message_hash_ids(payload)
}

/// Go `ExtractSessionID`.
pub fn extract_session_id(headers: &HeaderMap, payload: &[u8], meta: &Meta<'_>) -> String {
    session_ids(headers, payload, meta).0
}

/// Go `isSubagentSession`.
pub fn is_subagent_session(primary: &str, fallback: &str) -> bool {
    if primary.contains(":agent:") {
        return true;
    }
    if fallback.is_empty() || primary.is_empty() || primary == fallback {
        return false;
    }
    match (primary.find(':'), fallback.find(':')) {
        (Some(a), Some(b)) if a > 0 && b > 0 && primary[..a] == fallback[..b] => true,
        (None, None) => true,
        _ => false,
    }
}

/// A request can name a parent or fork source without naming its own session.
pub(super) fn has_standalone_session_signal(headers: &HeaderMap, body: &Body<'_>) -> bool {
    const HEADERS: &[&str] = &[
        "X-Claude-Code-Agent-Id",
        "X-Claude-Code-Parent-Agent-Id",
        "X-Codex-Parent-Thread-Id",
        "X-Codex-Turn-Metadata",
        "X-Openai-Subagent",
    ];
    HEADERS
        .iter()
        .chain(FAMILIES.iter().flat_map(|family| family.parents))
        .any(|name| !header(headers, name).is_empty())
        || !body.first(PARENT_PATHS).is_empty()
        || !body.first(FORK_PATHS).is_empty()
}
