//! Signed-thinking replay shared by Kimi and Claude API-key compat models
//! (kimi_thinking_replay.go helpers that claude_thinking_replay.go reuses).
//!
//! Claude Code drops signed `thinking` blocks from history; some upstreams reject tool
//! turns without them. A provider caches the complete assistant content of a response
//! (signed thinking plus a tool call) per (model family, session) and restores it into
//! the matching assistant turn of the next request. This module has the provider-neutral
//! parts: the session key, the replayable check, turn restoration, the SSE accumulator and
//! the stream wrapper. Each provider owns its cache and family (kimi_replay for Kimi; Go's
//! Claude cache keeps up to 64 turns per session and restores each in order).

use std::collections::BTreeMap;
use std::ops::Range;

use crate::exec::{ExecRequest, ExecStream};
use crate::gostr::GoStr;
use crate::json::{self as gj, Res, canonical};
use futures_util::StreamExt;
use http::HeaderMap;
use sha2::{Digest, Sha256};

use crate::meta_codex::go_trim_space;

/// Largest content one turn may cache, and the accumulator's budget.
pub(crate) const MAX_BYTES_PER_ENTRY: usize = 8 << 20;
/// Most content blocks one turn may hold.
pub(crate) const MAX_BLOCKS_PER_ENTRY: usize = 512;

/// What a replay cache keys an entry by. The client chooses the session, and the model
/// name, at any length, so a cache keeps a digest of the key's parts, never the parts.
pub(crate) fn key_digest(key: &str) -> String {
    format!("{:x}", Sha256::digest(key.as_bytes()))
}

/// `document` with each range, in ascending order and apart, replaced by its bytes.
pub(crate) fn splice<R: AsRef<[u8]>>(document: &[u8], edits: &[(Range<usize>, R)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(document.len());
    let mut copied = 0;
    for (range, bytes) in edits {
        out.extend_from_slice(&document[copied..range.start]);
        out.extend_from_slice(bytes.as_ref());
        copied = range.end;
    }
    out.extend_from_slice(&document[copied..]);
    out
}

/// `strings.TrimSpace(r.String())`, decoded for use in a session key.
fn text(r: &Res<'_>) -> String {
    String::from_utf8_lossy(go_trim_space(&r.bytes())).into_owned()
}

fn header(headers: &HeaderMap, name: &str) -> String {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(str::trim)
        .find(|v| !v.is_empty())
        .unwrap_or_default()
        .to_owned()
}

pub(crate) fn claude_code_session(payload: &[u8], headers: &HeaderMap) -> Option<String> {
    let mut session = header(headers, "X-Claude-Code-Session-Id");
    if session.is_empty() {
        let user = gj::get(payload, "metadata.user_id").str().into_owned();
        if let Some(pos) = user.rfind("_session_") {
            let tail = &user[pos + "_session_".len()..];
            if !tail.is_empty()
                && tail
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase() || b == b'-')
            {
                session = tail.to_owned();
            }
        }
        if session.is_empty() && user.starts_with('{') {
            session = text(&gj::get(user.as_bytes(), "session_id"));
        }
    }
    if session.is_empty() {
        return None;
    }
    let mut agent = header(headers, "X-Claude-Code-Agent-Id");
    if agent.is_empty() {
        agent = "main".into();
    }
    Some(format!("claude:{session}:agent:{agent}"))
}

pub(crate) fn payload_session(payload: &[u8]) -> Option<String> {
    if payload.is_empty() {
        return None;
    }
    let cache = text(&gj::get(payload, "prompt_cache_key"));
    if !cache.is_empty() {
        return Some(format!("prompt-cache:{cache}"));
    }
    let window = text(&gj::get(payload, "client_metadata.x-codex-window-id"));
    if !window.is_empty() {
        return Some(format!("window:{window}"));
    }
    turn_session(&text(&gj::get(payload, "client_metadata.x-codex-turn-metadata")))
}

fn turn_session(turn: &str) -> Option<String> {
    if turn.is_empty() {
        return None;
    }
    let cache = text(&gj::get(turn.as_bytes(), "prompt_cache_key"));
    if !cache.is_empty() {
        return Some(format!("prompt-cache:{cache}"));
    }
    let window = text(&gj::get(turn.as_bytes(), "window_id"));
    (!window.is_empty()).then(|| format!("window:{window}"))
}

pub(crate) fn header_session(headers: &HeaderMap) -> Option<String> {
    if let Some(key) = turn_session(&header(headers, "X-Codex-Turn-Metadata")) {
        return Some(key);
    }
    let window = header(headers, "X-Codex-Window-Id");
    if !window.is_empty() {
        return Some(format!("window:{window}"));
    }
    let session = header(headers, "session_id");
    if !session.is_empty() {
        return Some(format!("session-id:{session}"));
    }
    let session = header(headers, "session-id");
    if !session.is_empty() {
        return Some(format!("session-id:{session}"));
    }
    let conversation = header(headers, "conversation_id");
    (!conversation.is_empty()).then(|| format!("conversation_id:{conversation}"))
}

/// `codexReasoningReplaySessionKey` for a Claude-format request, isolated per caller key
/// (`xaiReasoningReplayIsolateSessionKey`). Empty when no session or no client key.
pub(crate) fn session_key(req: &ExecRequest, payload: &[u8]) -> String {
    let execution = req.execution_session.as_deref();
    session_key_of(&req.headers, execution, &req.caller.principal, payload)
}

/// [`session_key`] from the request facts it reads.
pub(crate) fn session_key_of(headers: &HeaderMap, execution: Option<&str>, caller: &str, payload: &[u8]) -> String {
    let key = claude_code_session(payload, headers)
        .or_else(|| {
            let execution = execution.map(str::trim).unwrap_or_default();
            (!execution.is_empty()).then(|| format!("execution:{execution}"))
        })
        .or_else(|| payload_session(payload))
        .or_else(|| header_session(headers))
        .unwrap_or_default();
    let key = key.trim();
    if key.is_empty() {
        return String::new();
    }
    if key.starts_with("execution:") {
        return key.to_owned();
    }
    let api_key = caller.trim();
    if api_key.is_empty() {
        return String::new();
    }
    let digest = Sha256::digest(api_key.as_bytes());
    let prefix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("caller:{prefix}:{key}")
}

/// `strings.TrimSpace(part.Get(path).String())`.
fn field(part: &Res<'_>, path: &str) -> Vec<u8> {
    go_trim_space(&part.get(path).bytes()).to_vec()
}

/// `kimiThinkingReplayContentIsReplayable`: signed thinking and a tool call.
pub(crate) fn replayable(content: &[u8]) -> bool {
    let root = gj::parse(content);
    if !root.is_array() {
        return false;
    }
    let (mut signed, mut tool) = (false, false);
    for part in root.array() {
        match field(&part, "type").as_slice() {
            b"thinking" if !field(&part, "signature").is_empty() => signed = true,
            b"tool_use" if !field(&part, "id").is_empty() => tool = true,
            _ => {}
        }
    }
    signed && tool
}

/// `kimiContentHasThinking`.
fn has_thinking(content: &Res<'_>) -> bool {
    content.is_array()
        && content
            .array()
            .iter()
            .any(|p| matches!(field(p, "type").as_slice(), b"thinking" | b"redacted_thinking"))
}

/// `kimiNonThinkingContentParts`: canonical non-thinking parts; `None` unless the content
/// is an array with a tool call.
fn non_thinking_parts(content: &Res<'_>) -> Option<Vec<Vec<u8>>> {
    if !content.is_array() {
        return None;
    }
    let mut parts = Vec::new();
    let mut tool = false;
    for part in content.array() {
        match field(&part, "type").as_slice() {
            b"thinking" | b"redacted_thinking" => continue,
            b"tool_use" => {
                if field(&part, "id").is_empty() {
                    return None;
                }
                tool = true;
            }
            _ => {}
        }
        parts.push(canonical(part.raw())?);
    }
    tool.then_some(parts)
}

/// What restoring compares of one assistant content.
struct Turn {
    canonical: Option<Vec<u8>>,
    thinking: bool,
    /// [`non_thinking_parts`].
    parts: Option<Vec<Vec<u8>>>,
}

impl Turn {
    fn read(content: &Res<'_>) -> Self {
        Turn {
            canonical: canonical(content.raw()),
            thinking: has_thinking(content),
            parts: non_thinking_parts(content),
        }
    }

    /// `kimiJSONEqual`: both sides must canonicalize.
    fn equals(&self, other: &Turn) -> bool {
        self.canonical.is_some() && self.canonical == other.canonical
    }
}

/// [`restore_turns`] for one cached turn.
pub(crate) fn restore_turn(body: &[u8], cached: &[u8]) -> Option<Vec<u8>> {
    restore_turns(body, &[cached])
}

/// `restoreKimiThinkingReplayContent` for each of `cached` (assistant content arrays) in
/// order: each goes into the latest assistant turn whose non-thinking parts it matches,
/// unless that turn already carries thinking or a later turn already equals it. One walk
/// over the messages, latest first, reads each message and each cached turn once. `None`
/// when no turn changed.
pub(crate) fn restore_turns<T: AsRef<[u8]>>(body: &[u8], cached: &[T]) -> Option<Vec<u8>> {
    // The cached turns still looking for their message, in cache order.
    let mut open: Vec<(&[u8], Turn)> = cached
        .iter()
        .map(|content| (content.as_ref(), Turn::read(&gj::parse(content.as_ref()))))
        .filter(|(_, turn)| turn.parts.is_some())
        .collect();
    if open.is_empty() {
        return None;
    }
    let messages = gj::get(body, "messages");
    if !messages.is_array() {
        return None;
    }
    let mut edits = Vec::new();
    for message in messages.array().iter().rev() {
        if open.is_empty() {
            break;
        }
        let role = String::from_utf8_lossy(&field(message, "role")).into_owned();
        if !role.go_eq_fold("assistant") {
            continue;
        }
        let current = message.get("content");
        let own = Turn::read(&current);
        // What the message holds after the cached turns before the one looking at it.
        let mut held: Option<(&[u8], Turn)> = None;
        open = open
            .into_iter()
            .filter_map(|(content, turn)| {
                let holds = held.as_ref().map_or(&own, |(_, restored)| restored);
                if turn.equals(holds) {
                    return None;
                }
                if holds.thinking || holds.parts.is_none() || holds.parts != turn.parts {
                    return Some((content, turn));
                }
                held = Some((content, turn));
                None
            })
            .collect();
        if let Some((content, _)) = held {
            edits.push((current.index..current.index + current.raw().len(), content));
        }
    }
    edits.reverse();
    (!edits.is_empty()).then(|| splice(body, &edits))
}

#[derive(Default)]
struct Block {
    raw: Vec<u8>,
    text: Option<Vec<u8>>,
    thinking: Option<Vec<u8>>,
    signature: Option<Vec<u8>>,
    input: Option<Vec<u8>>,
    finished: bool,
}

/// Rebuilds the complete assistant content from a Claude SSE stream (or a buffered SSE
/// body): feed every chunk to [`Accumulator::observe`], then [`Accumulator::content`].
#[derive(Default)]
pub(crate) struct Accumulator {
    blocks: BTreeMap<i64, Block>,
    observed: bool,
    complete: bool,
    upstream_error: bool,
    abandoned: bool,
    used: usize,
}

impl Accumulator {
    pub(crate) fn observe(&mut self, chunk: &[u8]) {
        for line in chunk.split(|b| *b == b'\n') {
            let line = line.trim_ascii();
            let Some(payload) = line.strip_prefix(b"data:") else {
                continue;
            };
            let payload = payload.trim_ascii();
            if payload.is_empty() || payload == b"[DONE]" {
                continue;
            }
            if !gj::valid(payload) {
                self.abandon();
                continue;
            }
            let root = gj::parse(payload);
            match &*root.get("type").bytes() {
                b"message_start" => self.observed = true,
                b"content_block_start" if !self.abandoned => self.start(&root),
                b"content_block_delta" if !self.abandoned => self.delta(&root),
                b"content_block_stop" if !self.abandoned => self.stop(root.get("index").int()),
                b"message_stop" => self.complete = true,
                b"error" => {
                    self.upstream_error = true;
                    self.abandon();
                }
                _ => {}
            }
        }
    }

    /// Whether an upstream `error` event was observed.
    pub(crate) fn upstream_error(&self) -> bool {
        self.upstream_error
    }

    fn reserve(&mut self, n: usize) -> bool {
        if self.used > MAX_BYTES_PER_ENTRY.saturating_sub(n) {
            self.abandon();
            return false;
        }
        self.used += n;
        true
    }

    fn abandon(&mut self) {
        self.abandoned = true;
        self.blocks.clear();
        self.used = 0;
    }

    fn start(&mut self, root: &Res<'_>) {
        let index = root.get("index").int();
        let block = root.get("content_block");
        if !block.is_object() || self.blocks.len() >= MAX_BLOCKS_PER_ENTRY || self.blocks.contains_key(&index) {
            self.abandon();
            return;
        }
        if !self.reserve(block.raw().len()) {
            return;
        }
        self.blocks.insert(
            index,
            Block {
                raw: block.raw().to_vec(),
                ..Block::default()
            },
        );
    }

    fn delta(&mut self, root: &Res<'_>) {
        let index = root.get("index").int();
        if !self.blocks.contains_key(&index) {
            self.abandon();
            return;
        }
        let delta = root.get("delta");
        let value = |path: &str| delta.get(path).bytes().into_owned();
        let (field, value) = match &*delta.get("type").bytes() {
            b"text_delta" => ("text", value("text")),
            b"thinking_delta" => ("thinking", value("thinking")),
            b"signature_delta" => ("signature", value("signature")),
            b"input_json_delta" => ("input", value("partial_json")),
            _ => {
                self.abandon();
                return;
            }
        };
        if field == "input" {
            if self.reserve(value.len()) {
                let block = self.blocks.get_mut(&index).expect("checked");
                block.input.get_or_insert_with(Vec::new).extend_from_slice(&value);
            }
            return;
        }
        let initialized = {
            let block = &self.blocks[&index];
            match field {
                "text" => block.text.is_some(),
                "thinking" => block.thinking.is_some(),
                _ => block.signature.is_some(),
            }
        };
        if !initialized {
            let initial = gj::get(&self.blocks[&index].raw, field).bytes().into_owned();
            if !self.reserve(initial.len()) {
                return;
            }
            let block = self.blocks.get_mut(&index).expect("checked");
            let slot = match field {
                "text" => &mut block.text,
                "thinking" => &mut block.thinking,
                _ => &mut block.signature,
            };
            *slot = Some(initial);
        }
        if self.reserve(value.len()) {
            let block = self.blocks.get_mut(&index).expect("checked");
            let slot = match field {
                "text" => &mut block.text,
                "thinking" => &mut block.thinking,
                _ => &mut block.signature,
            };
            slot.as_mut().expect("initialized").extend_from_slice(&value);
        }
    }

    fn stop(&mut self, index: i64) {
        let Some(block) = self.blocks.get_mut(&index) else {
            self.abandon();
            return;
        };
        if block.input.as_ref().is_some_and(|input| !gj::valid(input)) {
            self.abandon();
            return;
        }
        block.finished = true;
    }

    /// The complete content array, once a whole message ended without upstream error,
    /// abandonment or an unfinished block.
    pub(crate) fn content(&mut self) -> Option<Vec<u8>> {
        if !self.observed || !self.complete || self.upstream_error || self.abandoned {
            return None;
        }
        let mut parts = Vec::with_capacity(self.blocks.len());
        for block in self.blocks.values() {
            if !block.finished {
                self.abandon();
                return None;
            }
            let mut raw = block.raw.clone();
            for (path, value) in [
                ("text", &block.text),
                ("thinking", &block.thinking),
                ("signature", &block.signature),
            ] {
                if let Some(value) = value {
                    raw = gj::try_set_str(&raw, path, value).ok()?;
                }
            }
            if let Some(input) = &block.input {
                raw = gj::try_set_raw(&raw, "input", input).ok()?;
            }
            parts.push(raw);
        }
        let content = gj::join(&parts);
        if content.len() > MAX_BYTES_PER_ENTRY {
            self.abandon();
            return None;
        }
        Some(content)
    }
}

/// Where a replay stream stores what it observed (Go's per-provider cache and clear
/// functions passed to `wrapThinkingReplayStream`).
pub(crate) trait ReplayTarget: Send + 'static {
    /// Caches complete content (or clears the entry when it is not replayable).
    fn store(&self, content: &[u8]);
    /// Drops the cached entry this request read.
    fn clear(&self);
    /// Whether this request's body was rewritten from the cache.
    fn applied(&self) -> bool;
}

/// `wrapThinkingReplayStream`: forwards every event unchanged; once the stream ends
/// without an error item, caches the complete content, or clears applied replay after an
/// upstream `error` event.
pub(crate) fn wrap_stream<T: ReplayTarget>(stream: ExecStream, target: T) -> ExecStream {
    struct State<T> {
        stream: ExecStream,
        target: T,
        acc: Accumulator,
        failed: bool,
        done: bool,
    }
    futures_util::stream::unfold(
        State {
            stream,
            target,
            acc: Accumulator::default(),
            failed: false,
            done: false,
        },
        |mut st| async move {
            if st.done {
                return None;
            }
            match st.stream.next().await {
                Some(Ok(event)) => {
                    st.acc.observe(&event);
                    Some((Ok(event), st))
                }
                Some(Err(error)) => {
                    st.failed = true;
                    st.done = true;
                    Some((Err(error), st))
                }
                None => {
                    st.done = true;
                    if !st.failed {
                        if let Some(content) = st.acc.content() {
                            st.target.store(&content);
                        } else if st.acc.upstream_error && st.target.applied() {
                            st.target.clear();
                        }
                    }
                    None
                }
            }
        },
    )
    .boxed()
}

#[cfg(test)]
mod tests;
