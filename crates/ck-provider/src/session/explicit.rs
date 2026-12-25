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
    if info.agent_name.is_empty() {
        info.agent_name = "main".into();
    }
    if info.client_type.is_empty() {
        info.client_type = "generic";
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
/// `session` is `ExecRequest::session`, which carries the LCP session when session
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

/// Go `extractExplicitSessionIDs`: the explicit identity and its fallback (the parent,
/// or the conversation alias of a prompt-cache-key session), plus the fork flag.
pub fn explicit_session_ids(headers: &HeaderMap, payload: &[u8], meta: &Meta<'_>) -> (String, String, bool) {
    let (primary, fallback, fork, _) = explicit_session(headers, payload, meta);
    (primary, fallback, fork)
}

/// [`explicit_session_ids`] and where the identity came from ([`SessionInfo::source`]).
pub fn explicit_session(headers: &HeaderMap, payload: &[u8], meta: &Meta<'_>) -> (String, String, bool, &'static str) {
    let Some(info) = extract_session_info(headers, payload, meta.execution_session) else {
        return Default::default();
    };
    let mut fallback = info.parent_session_id;
    if fallback.is_empty() && info.session_id.starts_with("pck:") && !payload.is_empty() {
        fallback = conversation_alias(&Body::new(payload));
    }
    (info.session_id, fallback, info.is_fork, info.source)
}

/// Go `extractSessionIDs`: explicit identity, then `derived:<id>`, then the
/// first-messages hash. Returns `(primary, fallback)`.
pub fn session_ids(headers: &HeaderMap, payload: &[u8], meta: &Meta<'_>) -> (String, String) {
    let (primary, fallback, _) = explicit_session_ids(headers, payload, meta);
    if !primary.is_empty() {
        return (primary, fallback);
    }
    let derived = normalize_explicit_id(meta.derived.unwrap_or_default());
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

/// Go `hasExplicitSession`: whether headers or body carry any session signal, so the
/// derived identity is not computed.
pub fn has_explicit_session(headers: &HeaderMap, payload: &[u8]) -> bool {
    const HEADERS: &[&str] = &[
        "X-Claude-Code-Session-Id",
        "X-Claude-Code-Agent-Id",
        "X-Claude-Code-Parent-Agent-Id",
        "Session-Id",
        "Session_id",
        "x-codex-parent-thread-id",
        "X-Codex-Turn-Metadata",
        "X-Openai-Subagent",
        "X-Http-Session-Id",
        "X-Session-ID",
        "X-Session-Affinity",
        "X-Parent-Session-ID",
        "X-Parent-Session-Affinity",
        "X-Parent-ID",
        "X-Slot-Session-Id",
        "X-Parent-Slot-Session-Id",
        "X-Task-ID",
        "X-Parent-Task-ID",
        "X-Conversation-Id",
        "X-Parent-Conversation-Id",
        "X-Thread-Id",
        "X-Parent-Thread-Id",
        "Thread-Id",
        "X-Client-Request-Id",
    ];
    const PATHS: &[&str] = &[
        "session_id",
        "sessionId",
        "sessionID",
        "child_session_id",
        "childSessionId",
        "task_id",
        "taskId",
        "taskID",
        "action_id",
        "actionId",
        "cachedContent",
        "cached_content",
        "thread_id",
        "threadId",
        "conversation_id",
        "conversationId",
        "chat_id",
        "chatId",
        "prompt_cache_key",
        "promptCacheKey",
        "parent_session_id",
        "parentSessionId",
        "parent_thread_id",
        "parentThreadId",
        "parent_id",
        "parentId",
        "parentID",
        "parent_task_id",
        "parentTaskId",
        "parent_action_id",
        "parentActionId",
        "parent_session",
        "parentSession",
        "parent_subagent_id",
        "forkSource.sessionId",
        "previousSessionId",
        "forked_from_thread_id",
        "forked_from_id",
        "metadata.session_id",
        "metadata.sessionId",
        "metadata.task_id",
        "metadata.taskId",
        "metadata.thread_id",
        "metadata.conversation_id",
        "metadata.parent_id",
        "metadata.parent_task_id",
        "metadata.parent_agent_id",
        "extra_body.session_id",
        "extra_body.task_id",
        "extra_body.parent_id",
        "extra_body.parent_task_id",
    ];
    if HEADERS.iter().any(|h| !header(headers, h).is_empty()) {
        return true;
    }
    if payload.is_empty() {
        return false;
    }
    let body = Body::new(payload);
    if !body.first(PATHS).is_empty() {
        return true;
    }
    if !claude_metadata_identities(payload).0.is_empty() {
        return true;
    }
    let mut user = body.get("metadata.user_id").str().trim().to_owned();
    if user.is_empty() && body.nested {
        user = body.get("request").get("metadata.user_id").str().trim().to_owned();
    }
    !normalize_explicit_id(&user).is_empty() || !conversation_alias(&body).is_empty()
}
