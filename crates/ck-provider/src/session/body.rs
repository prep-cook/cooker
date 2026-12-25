//! The request body, headers and Claude metadata identities.

use super::*;

/// A request body viewed the way Go's session extractors read it: gjson paths on the
/// root, and on `request` when the body is an envelope without top-level `contents`.
pub(super) struct Body<'a> {
    pub(super) json: &'a [u8],
    pub(super) nested: bool,
    pub(super) exists: bool,
    /// The raw values of the [`INDEXED_ROOTS`] members of a valid JSON object, borrowed from
    /// the body: `None` while a root is absent, `Some(None)` for a duplicate key (gjson tries
    /// each in turn, so those lookups scan). Most lookups here ask for a root the body lacks
    /// or one after `messages`, which gjson finds only by scanning the whole object (a
    /// coding agent's prompt is hundreds of KB). Other members are skipped without being
    /// decoded; a body with an escaped key gets no index.
    pub(super) roots: Option<[Option<Option<&'a [u8]>>; INDEXED_ROOTS.len()]>,
}

/// The top-level keys session extraction looks up through [`Body`]. A root missing here
/// only means that lookup scans the body as gjson does.
const INDEXED_ROOTS: [&str; 52] = [
    "actionID",
    "actionId",
    "action_id",
    "cachedContent",
    "cached_content",
    "chatId",
    "chat_id",
    "childSessionId",
    "child_session_id",
    "contents",
    "conversation",
    "conversationId",
    "conversation_id",
    "extra_body",
    "forkSource",
    "fork_source",
    "forked_from_id",
    "forked_from_thread_id",
    "metadata",
    "parentActionID",
    "parentActionId",
    "parentConversationID",
    "parentConversationId",
    "parentID",
    "parentId",
    "parentSession",
    "parentSessionID",
    "parentSessionId",
    "parentSubagentId",
    "parentTaskID",
    "parentTaskId",
    "parentThreadID",
    "parentThreadId",
    "parent_action_id",
    "parent_conversation_id",
    "parent_id",
    "parent_session",
    "parent_session_id",
    "parent_subagent_id",
    "parent_task_id",
    "parent_thread_id",
    "previousSessionId",
    "previous_session_id",
    "promptCacheKey",
    "prompt_cache_key",
    "request",
    "sessionID",
    "sessionId",
    "session_id",
    "taskID",
    "taskId",
    "task_id",
];

impl<'a> Body<'a> {
    pub(super) fn new(payload: &'a [u8]) -> Self {
        let object = payload.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{');
        let roots = (object && json::valid(payload)).then(|| {
            let mut roots = [None; INDEXED_ROOTS.len()];
            let mut escaped = false;
            json::object_members(payload, |key, esc, value| {
                escaped |= esc;
                if let Some(at) = INDEXED_ROOTS.iter().position(|r| r.as_bytes() == key) {
                    roots[at] = Some(if roots[at].is_some() { None } else { Some(value) });
                }
                !escaped
            });
            (!escaped).then_some(roots)
        });
        let mut body = Self {
            json: payload,
            nested: false,
            exists: false,
            roots: roots.flatten(),
        };
        if !payload.is_empty() {
            body.nested = body.get("request").exists() && !body.get("contents").exists();
            body.exists = json::parse(payload).exists();
        }
        body
    }

    pub(super) fn get(&self, path: &str) -> Res<'a> {
        let plain = |segment: &str| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        };
        let (first, rest) = path.split_once('.').map_or((path, None), |(f, r)| (f, Some(r)));
        if let Some(roots) = &self.roots
            && path.split('.').all(plain)
            && let Some(at) = INDEXED_ROOTS.iter().position(|r| *r == first)
        {
            match (roots[at], rest) {
                (None, _) => return Res::default(),
                (Some(Some(value)), None) => return json::parse(value),
                (Some(Some(value)), Some(rest)) if value.first() == Some(&b'{') => return json::get(value, rest),
                _ => {}
            }
        }
        json::get(self.json, path)
    }

    /// The normalized root value at `path` (gjson `root.Get(path).String()`).
    pub(super) fn root(&self, path: &str) -> String {
        if !self.exists {
            return String::new();
        }
        normalize_explicit_id(&self.get(path).str())
    }

    /// The normalized nested `request` value at `path`, when the body is an envelope.
    pub(super) fn req(&self, path: &str) -> String {
        if !self.nested {
            return String::new();
        }
        normalize_explicit_id(&self.get("request").get(path).str())
    }

    /// The first path with a value, checking root then `request` for each path.
    pub(super) fn first(&self, paths: &[&str]) -> String {
        for path in paths {
            let value = self.root(path);
            if !value.is_empty() {
                return value;
            }
            let value = self.req(path);
            if !value.is_empty() {
                return value;
            }
        }
        String::new()
    }

    /// Root paths in order, then the same paths under `request`.
    pub(super) fn root_then_req(&self, paths: &[&str]) -> String {
        paths
            .iter()
            .map(|p| self.root(p))
            .chain(paths.iter().map(|p| self.req(p)))
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    }
}

/// Go `sessionHeaderValue`: the first normalized value of `name`, case-insensitively.
pub(super) fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .map(|v| normalize_explicit_id(&String::from_utf8_lossy(v.as_bytes())))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

pub(super) fn first_header(headers: &HeaderMap, names: &[&str]) -> String {
    names
        .iter()
        .map(|n| header(headers, n))
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

/// Go `ClaudeMetadataIdentities`: session, parent and agent from Claude `user_id`
/// metadata (JSON or the legacy `..._session_<id>` suffix).
pub fn claude_metadata_identities(payload: &[u8]) -> (String, String, String) {
    if payload.is_empty() {
        return Default::default();
    }
    let mut user_id = json::get(payload, "metadata.user_id").str().trim().to_owned();
    if user_id.is_empty() && json::get(payload, "request").exists() && !json::get(payload, "contents").exists() {
        user_id = json::get(payload, "request.metadata.user_id").str().trim().to_owned();
    }
    if user_id.is_empty() {
        return Default::default();
    }
    let first = |source: &[u8], paths: &[&str]| {
        paths
            .iter()
            .map(|p| normalize_explicit_id(&json::get(source, p).str()))
            .find(|v| !v.is_empty())
            .unwrap_or_default()
    };
    if user_id.starts_with('{') {
        let parsed = user_id.as_bytes();
        return (
            first(parsed, &["session_id"]),
            first(parsed, &["parent_session_id", "parent_agent_id", "parent_id"]),
            first(parsed, &["agent_id", "subagent_id"]),
        );
    }
    if let Some(session) = legacy_claude_session(&user_id) {
        return (
            normalize_explicit_id(session),
            first(
                payload,
                &[
                    "metadata.parent_agent_id",
                    "metadata.parent_session_id",
                    "metadata.parent_id",
                ],
            ),
            first(payload, &["metadata.agent_id", "metadata.subagent_id"]),
        );
    }
    Default::default()
}

/// Go `_session_([a-f0-9-]+)$`: the leftmost marker whose remainder is all session
/// characters.
fn legacy_claude_session(user_id: &str) -> Option<&str> {
    const MARKER: &str = "_session_";
    user_id.match_indices(MARKER).find_map(|(i, _)| {
        let rest = &user_id[i + MARKER.len()..];
        (!rest.is_empty() && rest.bytes().all(|b| matches!(b, b'a'..=b'f' | b'0'..=b'9' | b'-'))).then_some(rest)
    })
}
