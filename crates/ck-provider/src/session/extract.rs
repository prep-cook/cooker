//! Extracting the session of a request.

use super::*;

/// Go `ExtractSessionInfo` for a request's headers, body and execution session.
pub fn extract_session_info(
    headers: &HeaderMap,
    payload: &[u8],
    execution_session: Option<&str>,
) -> Option<SessionInfo> {
    extract_from(headers, &Body::new(payload), execution_session)
}

/// [`extract_session_info`] on a body already read.
pub(super) fn extract_from(
    headers: &HeaderMap,
    body: &Body<'_>,
    execution_session: Option<&str>,
) -> Option<SessionInfo> {
    let payload = body.json;
    let mut info = SessionInfo::default();
    let mut parent_candidate = String::new();
    if !payload.is_empty() {
        parent_candidate = body.first(PARENT_PATHS);
        if parent_candidate.is_empty() {
            parent_candidate = body.claude_identities().1.clone();
        }
    }
    let parent = parent_candidate.as_str();

    // 1. Claude Code headers.
    let sid = header(headers, "X-Claude-Code-Session-Id");
    if !sid.is_empty() {
        info.client_type = "claude";
        info.source = "header";
        let mut agent = header(headers, "X-Claude-Code-Agent-Id");
        if agent.is_empty() && body.exists {
            agent = body.root_then_req(&["metadata.agent_id", "metadata.subagent_id"]);
        }
        if agent.is_empty() {
            agent = body.claude_identities().2.clone();
        }
        let mut parent_agent = header(headers, "X-Claude-Code-Parent-Agent-Id");
        if parent_agent.is_empty() && body.exists {
            parent_agent = body.root_then_req(&["metadata.parent_agent_id", "metadata.parentAgentId"]);
        }
        if !agent.is_empty() && agent != "main" {
            info.agent_name = agent.clone();
            info.parent_session_id = format!("claude:{sid}");
            if !parent_agent.is_empty() && parent_agent != "main" && parent_agent != agent {
                info.parent_session_id = format!("claude:{sid}:agent:{parent_agent}");
            } else if !parent.is_empty() && parent != sid {
                info.parent_session_id = format!("claude:{parent}");
            }
            info.session_id = format!("claude:{sid}:agent:{agent}");
        } else {
            info.agent_name = "main".into();
            info.session_id = format!("claude:{sid}");
            if !parent.is_empty() && parent != sid {
                info.parent_session_id = format!("claude:{parent}");
                info.agent_name = "subagent".into();
            }
        }
        return finalize(info);
    }

    // 2. Claude Code metadata.user_id outranks generic headers.
    if !payload.is_empty() {
        let (sid, parent_sid, mut agent) = body.claude_identities().clone();
        if !sid.is_empty() {
            info.client_type = "claude";
            info.source = "metadata";
            if agent.is_empty() {
                agent = header(headers, "X-Claude-Code-Agent-Id");
            }
            if agent.is_empty() && body.exists {
                agent = body.root_then_req(&["metadata.agent_id", "metadata.subagent_id"]);
            }
            let mut parent_agent = header(headers, "X-Claude-Code-Parent-Agent-Id");
            if parent_agent.is_empty() && body.exists {
                parent_agent = body.root_then_req(&["metadata.parent_agent_id", "metadata.parentAgentId"]);
            }
            if !agent.is_empty() && agent != "main" {
                info.session_id = format!("claude:{sid}:agent:{agent}");
                info.parent_session_id = format!("claude:{sid}");
                if !parent_agent.is_empty() && parent_agent != "main" && parent_agent != agent {
                    info.parent_session_id = format!("claude:{sid}:agent:{parent_agent}");
                } else if !parent_sid.is_empty() && parent_sid != sid {
                    info.parent_session_id = format!("claude:{parent_sid}");
                } else if !parent.is_empty() && parent != sid {
                    info.parent_session_id = format!("claude:{parent}");
                }
                info.agent_name = agent;
            } else {
                info.session_id = format!("claude:{sid}");
                if !parent_sid.is_empty() && parent_sid != sid {
                    info.parent_session_id = format!("claude:{parent_sid}");
                    info.agent_name = "subagent".into();
                } else if !parent.is_empty() && parent != sid {
                    info.parent_session_id = format!("claude:{parent}");
                    info.agent_name = "subagent".into();
                } else {
                    info.agent_name = "main".into();
                }
            }
            return finalize(info);
        }
    }

    // 3. OpenAI / Codex CLI headers.
    if let Some(info) = codex(headers, body, parent) {
        return finalize(info);
    }

    // 4. Antigravity CLI.
    let sid = header(headers, "X-Http-Session-Id");
    if !sid.is_empty() {
        info.client_type = "agy";
        info.source = "header";
        info.session_id = format!("agy:{sid}");
        let parent_sid = first_header(
            headers,
            &[
                "X-Parent-Session-ID",
                "X-Parent-Session-Id",
                "X-Parent-ID",
                "X-Parent-Id",
            ],
        );
        child_of(&mut info, "agy:", &sid, &parent_sid, parent, "main");
        return finalize(info);
    }

    // 5. OpenCode, pi slot, task, conversation, thread and client-request headers.
    for family in FAMILIES {
        let sid = first_header(headers, family.header);
        if sid.is_empty() {
            continue;
        }
        info.client_type = family.client;
        info.source = "header";
        info.session_id = format!("{}{sid}", family.prefix);
        let parent_sid = first_header(headers, family.parents);
        child_of(&mut info, family.prefix, &sid, &parent_sid, parent, family.main);
        return finalize(info);
    }

    // 6. Payload inspection.
    if !payload.is_empty()
        && body.exists
        && let Some(info) = payload_session(headers, body, parent)
    {
        let source = if info.source.is_empty() { "body" } else { info.source };
        return finalize(SessionInfo { source, ..info });
    }

    // 7. Execution session metadata.
    if let Some(id) = execution_session.map(normalize_explicit_id).filter(|id| !id.is_empty()) {
        info.client_type = "generic";
        info.source = "execution";
        info.session_id = format!("execution:{id}");
        info.agent_name = "main".into();
        return finalize(info);
    }
    None
}

/// Shared parent handling of the header families: an explicit parent header, else the
/// body parent candidate, else the family's main agent name.
fn child_of(info: &mut SessionInfo, prefix: &str, sid: &str, parent_sid: &str, parent: &str, main: &str) {
    if !parent_sid.is_empty() && parent_sid != sid {
        info.parent_session_id = format!("{prefix}{parent_sid}");
        info.agent_name = "subagent".into();
    } else if !parent.is_empty() && parent != sid {
        info.parent_session_id = format!("{prefix}{parent}");
        info.agent_name = "subagent".into();
    } else {
        info.agent_name = main.into();
    }
}

pub(super) fn codex(headers: &HeaderMap, body: &Body<'_>, parent: &str) -> Option<SessionInfo> {
    let mut sid = first_header(headers, &["Session-Id", "Session_id"]);
    let mut tid = first_header(headers, &["Thread-Id", "Thread_id"]);
    let turn = headers
        .get("X-Codex-Turn-Metadata")
        .map(|v| String::from_utf8_lossy(v.as_bytes()).trim().to_owned())
        .unwrap_or_default();
    let turn_exists = !turn.is_empty() && json::parse(turn.as_bytes()).exists();
    let turn_get = |path: &str| {
        if turn_exists {
            normalize_explicit_id(&json::get(turn.as_bytes(), path).str())
        } else {
            String::new()
        }
    };
    if sid.is_empty() {
        sid = turn_get("session_id");
    }
    if tid.is_empty() {
        tid = turn_get("thread_id");
    }
    // A thread from the body makes a session the body named, not a header.
    let mut tid_in_body = false;
    if tid.is_empty() && !sid.is_empty() && body.exists {
        tid = body.first(&["thread_id", "threadId", "metadata.thread_id"]);
        tid_in_body = !tid.is_empty();
    }
    let source = |chosen: &str| if tid_in_body && chosen == tid { "body" } else { "header" };
    if sid.is_empty() && tid.is_empty() {
        return None;
    }
    let mut info = SessionInfo {
        client_type: "codex",
        source: "header",
        ..Default::default()
    };
    let mut parent_thread = first_header(headers, &["x-codex-parent-thread-id", "X-Codex-Parent-Thread-Id"]);
    if parent_thread.is_empty() {
        parent_thread = turn_get("parent_thread_id");
    }
    let mut forked_from = turn_get("forked_from_thread_id");
    if forked_from.is_empty() {
        forked_from = turn_get("forked_from_id");
    }
    if forked_from.is_empty() && body.exists {
        forked_from = body.first(&[
            "forked_from_thread_id",
            "forked_from_id",
            "metadata.forked_from_thread_id",
            "metadata.forked_from_id",
            "extra_body.forked_from_thread_id",
            "extra_body.forked_from_id",
        ]);
    }
    let mut agent_name = String::new();
    if turn_exists {
        let raw = json::get(turn.as_bytes(), "agent_name").str().into_owned();
        let raw = raw.strip_prefix("/root/").unwrap_or(&raw);
        let raw = raw.strip_prefix('/').unwrap_or(raw);
        let raw = normalize_explicit_id(raw.trim());
        if !raw.is_empty() && raw != "root" && raw != "main" {
            agent_name = raw;
        }
    }
    let sub = header(headers, "X-Openai-Subagent");
    let mut subagent = !sub.is_empty() && !sub.eq_ignore_ascii_case("false") && sub != "0";
    if turn_exists && json::get(turn.as_bytes(), "subagent_kind").str() == "thread_spawn" {
        subagent = true;
    }

    if !forked_from.is_empty() {
        let mut fork_session = if tid.is_empty() { sid.clone() } else { tid.clone() };
        if fork_session == forked_from && !sid.is_empty() && sid != forked_from {
            fork_session = sid.clone();
        }
        info.source = source(&fork_session);
        info.session_id = format!("codex:{fork_session}");
        info.parent_session_id = format!("codex:{forked_from}");
        info.agent_name = "main".into();
        info.is_fork = true;
        return Some(info);
    }

    if subagent
        || (!tid.is_empty() && !sid.is_empty() && tid != sid)
        || (!parent_thread.is_empty() && parent_thread != tid && parent_thread != sid)
    {
        let child = if tid.is_empty() { sid.clone() } else { tid.clone() };
        let parent_sid = if parent_thread.is_empty() {
            sid.clone()
        } else {
            parent_thread
        };
        if !agent_name.is_empty() && !sid.is_empty() {
            info.session_id = format!("codex:{sid}:agent:{agent_name}");
            info.agent_name = agent_name;
            if !parent_sid.is_empty() {
                info.parent_session_id = format!("codex:{parent_sid}");
            } else if !parent.is_empty() && parent != sid {
                info.parent_session_id = format!("codex:{parent}");
            }
        } else {
            info.source = source(&child);
            info.session_id = format!("codex:{child}");
            info.agent_name = if agent_name.is_empty() {
                "subagent".into()
            } else {
                agent_name
            };
            if !parent_sid.is_empty() && parent_sid != child {
                info.parent_session_id = format!("codex:{parent_sid}");
            } else if !parent.is_empty() && parent != child {
                info.parent_session_id = format!("codex:{parent}");
            }
        }
        info.is_subagent = true;
        return Some(info);
    }

    let session = if sid.is_empty() { tid } else { sid };
    info.session_id = format!("codex:{session}");
    if !parent_thread.is_empty() && parent_thread != session {
        info.parent_session_id = format!("codex:{parent_thread}");
        info.agent_name = "subagent".into();
        info.is_subagent = true;
    } else if !parent.is_empty() && parent != session {
        info.parent_session_id = format!("codex:{parent}");
        info.agent_name = "subagent".into();
        info.is_subagent = true;
    } else {
        info.agent_name = "main".into();
    }
    Some(info)
}

fn is_body_fork(body: &Body<'_>) -> bool {
    body.exists && !body.first(FORK_PATHS).is_empty()
}

/// A body-keyed child: a fork when the body names a fork source, else a subagent.
fn body_child(info: &mut SessionInfo, body: &Body<'_>) {
    if is_body_fork(body) {
        info.is_fork = true;
        info.is_subagent = false;
        info.agent_name = "main".into();
    } else {
        info.agent_name = "subagent".into();
        info.is_subagent = true;
    }
}

fn payload_session(headers: &HeaderMap, body: &Body<'_>, parent: &str) -> Option<SessionInfo> {
    let mut info = SessionInfo::default();

    // Gemini context caching.
    for path in ["cachedContent", "cached_content"] {
        let mut cache = body.root(path);
        if cache.is_empty() {
            cache = body.req(path);
        }
        if !cache.is_empty() {
            info.client_type = "gemini";
            info.session_id = format!("geminicache:{cache}");
            if !parent.is_empty() && parent != cache {
                info.parent_session_id = format!("geminicache:{parent}");
                info.agent_name = "subagent".into();
            } else {
                info.agent_name = "main".into();
            }
            return Some(info);
        }
    }

    // OpenAI thread in the body.
    let tid = body.first(&["thread_id", "threadId", "metadata.thread_id"]);
    if !tid.is_empty() {
        info.client_type = "openai-thread";
        info.session_id = format!("thread:{tid}");
        if !parent.is_empty() && parent != tid {
            info.parent_session_id = format!("thread:{parent}");
            body_child(&mut info, body);
        } else {
            info.agent_name = "main".into();
        }
        return Some(info);
    }

    // Generic session in the body.
    let mut agent = body.root("metadata.agent_id");
    if agent.is_empty() {
        agent = body.root("metadata.subagent_id");
    }
    if agent.is_empty() {
        agent = first_header(headers, &["X-Claude-Code-Agent-Id", "x-agent-id"]);
    }
    if agent.is_empty() {
        agent = body.req("metadata.agent_id");
    }
    if agent.is_empty() {
        agent = body.req("metadata.subagent_id");
    }
    let sid = body.first(&[
        "session_id",
        "sessionId",
        "sessionID",
        "child_session_id",
        "childSessionId",
        "metadata.session_id",
        "metadata.sessionId",
        "metadata.sessionID",
        "metadata.child_session_id",
        "extra_body.session_id",
        "extra_body.sessionId",
        "extra_body.sessionID",
    ]);
    if !sid.is_empty() {
        info.client_type = "generic";
        if !agent.is_empty() && agent != "main" {
            info.session_id = format!("session:{sid}:agent:{agent}");
            info.parent_session_id = format!("session:{sid}");
            if !parent.is_empty() && parent != sid {
                info.parent_session_id = format!("session:{parent}");
            }
            info.agent_name = agent;
        } else {
            info.session_id = format!("session:{sid}");
            if !parent.is_empty() && parent != sid {
                info.parent_session_id = format!("session:{parent}");
                body_child(&mut info, body);
            } else {
                info.agent_name = "main".into();
            }
        }
        return Some(info);
    }

    // Task or action in the body (Roo Code, Cline, OpenHands).
    let tid = body.first(&[
        "task_id",
        "taskId",
        "taskID",
        "action_id",
        "actionId",
        "actionID",
        "metadata.task_id",
        "metadata.taskId",
        "metadata.taskID",
        "metadata.action_id",
        "metadata.actionId",
        "metadata.actionID",
        "extra_body.task_id",
        "extra_body.taskId",
        "extra_body.taskID",
    ]);
    if !tid.is_empty() {
        info.client_type = "task";
        info.session_id = format!("task:{tid}");
        if !parent.is_empty() && parent != tid {
            info.parent_session_id = format!("task:{parent}");
            body_child(&mut info, body);
        } else {
            info.agent_name = "main".into();
        }
        return Some(info);
    }

    // Prompt cache key, then the conversation object.
    let conversation = conversation_alias(body);
    let mut pck = body.root("prompt_cache_key");
    if pck.is_empty() {
        pck = body.root("promptCacheKey");
    }
    if pck.is_empty() {
        pck = body.req("prompt_cache_key");
        if pck.is_empty() {
            pck = body.req("promptCacheKey");
        }
    }
    if !pck.is_empty() {
        info.client_type = "generic";
        info.session_id = format!("pck:{pck}");
        if !parent.is_empty() && parent != pck {
            info.parent_session_id = format!("pck:{parent}");
            info.agent_name = "subagent".into();
        } else {
            info.agent_name = "main".into();
        }
        return Some(info);
    }
    if !conversation.is_empty() {
        info.client_type = "conv";
        if !parent.is_empty() && format!("conv:{parent}") != conversation {
            info.parent_session_id = format!("conv:{parent}");
            info.agent_name = "subagent".into();
        } else {
            info.agent_name = "main".into();
        }
        info.session_id = conversation;
        return Some(info);
    }

    // Plain metadata.user_id.
    let mut user = body.root("metadata.user_id");
    if user.is_empty() {
        user = body.req("metadata.user_id");
    }
    if !user.is_empty() {
        info.client_type = "generic";
        info.source = "user_id";
        info.session_id = format!("user:{user}");
        info.agent_name = "main".into();
        return Some(info);
    }

    // Legacy conversation paths.
    let cid = body.first(&[
        "conversation_id",
        "conversationId",
        "chat_id",
        "chatId",
        "metadata.conversation_id",
        "extra_body.conversation_id",
    ]);
    if !cid.is_empty() {
        info.client_type = "conv";
        info.session_id = format!("conv:{cid}");
        if !parent.is_empty() && parent != cid {
            info.parent_session_id = format!("conv:{parent}");
            info.agent_name = "subagent".into();
        } else {
            info.agent_name = "main".into();
        }
        return Some(info);
    }
    None
}
