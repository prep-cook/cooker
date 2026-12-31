//! The request body, headers and Claude metadata identities.

use std::borrow::Cow;
use std::cell::OnceCell;

use super::*;

/// A request body viewed the way Go's session extractors read it: gjson paths on the
/// root, and on `request` when the body is an envelope without top-level `contents`.
pub(super) struct Body<'a> {
    pub(super) json: &'a [u8],
    pub(super) nested: bool,
    pub(super) exists: bool,
    /// The index of a body that is a valid JSON object. Extraction asks for hundreds of
    /// paths, most of them absent, and gjson finds that only by scanning the whole body.
    pub(super) index: Option<Index<'a>>,
    claude: OnceCell<(String, String, String)>,
}

/// The values of one object's [`INDEXED_KEYS`] members, borrowed from the body: the last
/// value of each key and whether the key appears again. gjson tries each duplicate in turn,
/// so its lookups of one scan; a decoded map keeps the last. Other members are skipped. The
/// members that are themselves asked for many keys have their own index.
pub(super) struct Index<'a> {
    values: [Option<(&'a [u8], bool)>; INDEXED_KEYS.len()],
    objects: Vec<(&'static str, Index<'a>)>,
}

/// The keys session extraction looks up, at the root and one level down. A key missing
/// here only means that lookup scans as gjson does.
pub(super) const INDEXED_KEYS: [&str; 65] = [
    "actionID",
    "actionId",
    "action_id",
    "agent_id",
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
    "input",
    "instructions",
    "messages",
    "metadata",
    "parentActionID",
    "parentActionId",
    "parentAgentId",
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
    "parent_agent_id",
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
    "subagent_id",
    "system",
    "systemInstruction",
    "system_instruction",
    "taskID",
    "taskId",
    "task_id",
    "threadId",
    "thread_id",
    "user_id",
];

fn key_at(key: &[u8]) -> Option<usize> {
    INDEXED_KEYS.iter().position(|k| k.as_bytes() == key)
}

/// A path of plain keys, which the index answers as gjson does.
fn plain_path(path: &str) -> bool {
    path.split('.').all(|segment| {
        !segment.is_empty()
            && segment
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

impl<'a> Index<'a> {
    /// Indexes a valid JSON object and its members named in `inner`.
    pub(super) fn new(object: &'a [u8], inner: &[&'static str]) -> Self {
        let mut values = [None; INDEXED_KEYS.len()];
        json::object_members(object, |key, escaped, value| {
            // gjson compares decoded keys.
            let key = if escaped {
                Cow::Owned(json::unescape(key))
            } else {
                Cow::Borrowed(key)
            };
            if let Some(at) = key_at(&key) {
                values[at] = Some((value, values[at].is_some()));
            }
            true
        });
        let objects = inner
            .iter()
            .filter_map(|&name| {
                let (value, _) = values[key_at(name.as_bytes())?].filter(|(_, again)| !again)?;
                let below: &[&str] = if name == "request" {
                    &["metadata", "extra_body"]
                } else {
                    &[]
                };
                (value.first() == Some(&b'{')).then(|| (name, Index::new(value, below)))
            })
            .collect();
        Self { values, objects }
    }

    /// The index of the member `name`, when it is an object that appears once.
    pub(super) fn object(&self, name: &str) -> Option<&Index<'a>> {
        self.objects.iter().find(|(n, _)| *n == name).map(|(_, index)| index)
    }

    /// The raw value a decoded map holds for `key`, one of the [`INDEXED_KEYS`].
    pub(super) fn member(&self, key: &str) -> Option<&'a [u8]> {
        debug_assert!(key_at(key.as_bytes()).is_some(), "{key}");
        self.values[key_at(key.as_bytes())?].map(|(value, _)| value)
    }

    /// gjson's answer for a plain path below this object, or `None` when only a scan can
    /// give it (a key outside the table, or a duplicate).
    fn get(&self, path: &str) -> Option<Res<'a>> {
        let (first, rest) = path.split_once('.').map_or((path, None), |(f, r)| (f, Some(r)));
        let value = match self.values[key_at(first.as_bytes())?] {
            None => return Some(Res::default()),
            Some((_, true)) => return None,
            Some((value, false)) => value,
        };
        let Some(rest) = rest else {
            return Some(json::parse(value));
        };
        if let Some(found) = self.object(first).and_then(|inner| inner.get(rest)) {
            return Some(found);
        }
        // A path reads nothing inside a string, number or literal.
        Some(match value.first() {
            Some(b'{' | b'[') => json::get(value, rest),
            _ => Res::default(),
        })
    }
}

impl<'a> Body<'a> {
    pub(super) fn new(payload: &'a [u8]) -> Self {
        let object = payload.iter().find(|b| !b.is_ascii_whitespace()) == Some(&b'{');
        let index =
            (object && json::valid(payload)).then(|| Index::new(payload, &["metadata", "extra_body", "request"]));
        let mut body = Self {
            json: payload,
            nested: false,
            exists: false,
            index,
            claude: OnceCell::new(),
        };
        if !payload.is_empty() {
            // Only an object is an envelope: gjson would look for members inside a string.
            body.nested = body.get("request").is_object() && !body.get("contents").exists();
            body.exists = json::parse(payload).exists();
        }
        body
    }

    pub(super) fn get(&self, path: &str) -> Res<'a> {
        if plain_path(path)
            && let Some(found) = self.index.as_ref().and_then(|index| index.get(path))
        {
            return found;
        }
        json::get(self.json, path)
    }

    /// The value at `path` below `request`.
    fn in_request(&self, path: &str) -> Res<'a> {
        let request = self.index.as_ref().and_then(|index| index.object("request"));
        if plain_path(path)
            && let Some(found) = request.and_then(|index| index.get(path))
        {
            return found;
        }
        self.get("request").get(path)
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
        normalize_explicit_id(&self.in_request(path).str())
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

impl Body<'_> {
    /// Go `ClaudeMetadataIdentities`: session, parent and agent from Claude `user_id`
    /// metadata (JSON or the legacy `..._session_<id>` suffix).
    pub(super) fn claude_identities(&self) -> &(String, String, String) {
        self.claude.get_or_init(|| self.read_claude_identities())
    }

    fn read_claude_identities(&self) -> (String, String, String) {
        let mut user_id = self.get("metadata.user_id").str().trim().to_owned();
        if user_id.is_empty() && self.nested {
            user_id = self.in_request("metadata.user_id").str().trim().to_owned();
        }
        if user_id.is_empty() {
            return Default::default();
        }
        if user_id.starts_with('{') {
            let first = |paths: &[&str]| {
                paths
                    .iter()
                    .map(|p| normalize_explicit_id(&json::get(user_id.as_bytes(), p).str()))
                    .find(|v| !v.is_empty())
                    .unwrap_or_default()
            };
            return (
                first(&["session_id"]),
                first(&["parent_session_id", "parent_agent_id", "parent_id"]),
                first(&["agent_id", "subagent_id"]),
            );
        }
        if let Some(session) = legacy_claude_session(&user_id) {
            let first = |paths: &[&str]| {
                paths
                    .iter()
                    .map(|p| normalize_explicit_id(&self.get(p).str()))
                    .find(|v| !v.is_empty())
                    .unwrap_or_default()
            };
            return (
                normalize_explicit_id(session),
                first(&[
                    "metadata.parent_agent_id",
                    "metadata.parent_session_id",
                    "metadata.parent_id",
                ]),
                first(&["metadata.agent_id", "metadata.subagent_id"]),
            );
        }
        Default::default()
    }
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
