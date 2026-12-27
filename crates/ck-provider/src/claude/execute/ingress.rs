//! The response ingress: compat replay and the content it keeps.

use super::*;

/// The Anthropic response ingress of a Claude attempt. A streamed or buffered cloaked turn
/// records its thread aliases and session continuity only once this ingress published `done`:
/// the relay reads the message ID before the canonical ingress judges the response, which it
/// may still reject. A replayed turn is cached at the same point, from the bytes the relay
/// passed on.
pub struct ClaudeIngress {
    pub(super) inner: Ingress,
    pub(super) pending: Option<Pending>,
    pub(super) replay: Option<Replaying>,
}

/// A replay scope waiting for the canonical verdict, with what the relay passed on so far: the
/// whole native events of a streamed body (`wrapClaudeThinkingReplayStream`), or the `content`
/// of a buffered body (`cacheClaudeThinkingReplayResponse`, which caches only that member).
pub(super) struct Replaying {
    scope: ReplayScope,
    seen: Seen,
}

pub(super) enum ReplayScope {
    Claude(replay::Scope),
    Kimi(crate::kimi_replay::Scope),
}

enum Seen {
    Events(crate::replay::Accumulator),
    Body(Content),
}

impl Replaying {
    /// `limit` is the response ingress's own body limit: a body over it never completes.
    pub(super) fn new(scope: ReplayScope, streamed: bool, limit: usize) -> Self {
        let seen = if streamed {
            Seen::Events(crate::replay::Accumulator::default())
        } else {
            Seen::Body(Content::new(limit))
        };
        Self { scope, seen }
    }

    fn observe(&mut self, bytes: &[u8]) {
        match &mut self.seen {
            Seen::Events(accumulator) => accumulator.observe(bytes),
            Seen::Body(content) => content.observe(bytes),
        }
    }

    /// An upstream `error` event in a streamed body.
    fn upstream_error(&self) -> bool {
        matches!(&self.seen, Seen::Events(accumulator) if accumulator.upstream_error())
    }

    /// The response is complete: its content is cached.
    fn complete(self) {
        match (self.scope, self.seen) {
            (ReplayScope::Claude(scope), Seen::Events(mut accumulator)) => scope.store_events(&mut accumulator),
            (ReplayScope::Claude(scope), Seen::Body(content)) => {
                if let Some(content) = content.found {
                    scope.store_content(&content);
                }
            }
            (ReplayScope::Kimi(scope), Seen::Events(mut accumulator)) => {
                if let Some(content) = accumulator.content() {
                    scope.store(&content);
                }
            }
            (ReplayScope::Kimi(scope), Seen::Body(content)) => {
                if let Some(content) = content.found {
                    scope.store(&content);
                }
            }
        }
    }

    fn reject(self) {
        match self.scope {
            ReplayScope::Claude(scope) => scope.upstream_error(),
            ReplayScope::Kimi(scope) if scope.applied => scope.clear(),
            ReplayScope::Kimi(_) => (),
        }
    }
}

/// The raw bytes of the first top-level `content` array of a JSON body read in pieces, as
/// `gjson.GetBytes(body, "content")` reads it. Nothing else of the body is kept, so a large
/// envelope costs no memory; the array itself stops being collected past `limit`.
struct Content {
    limit: usize,
    depth: usize,
    string: bool,
    escape: bool,
    /// Expecting a top-level member name.
    name_next: bool,
    /// The top-level member name being read, while it is short enough to be `content`.
    name: Option<Vec<u8>>,
    /// Between a top-level name and its value: whether the name is `content`.
    named: Option<bool>,
    collecting: Option<Vec<u8>>,
    found: Option<Vec<u8>>,
    /// A `content` member was met (only the first counts).
    met: bool,
}

/// The longest spelling of `content` with every character escaped (`\u0063` ...).
const CONTENT_NAME_MAX: usize = 7 * 6;

impl Content {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            depth: 0,
            string: false,
            escape: false,
            name_next: false,
            name: None,
            named: None,
            collecting: None,
            found: None,
            met: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if let Some(collected) = &mut self.collecting {
                if collected.len() >= self.limit {
                    self.collecting = None;
                } else {
                    collected.push(b);
                }
            }
            if self.string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.string = false;
                    if let Some(name) = self.name.take() {
                        self.named = Some(is_content(&name));
                    }
                    continue;
                }
                if let Some(name) = &mut self.name {
                    if name.len() < CONTENT_NAME_MAX {
                        name.push(b);
                    } else {
                        self.name = None;
                        self.named = Some(false);
                    }
                }
                continue;
            }
            match b {
                b'"' => {
                    self.string = true;
                    if self.depth == 1 {
                        if std::mem::take(&mut self.name_next) {
                            self.named = Some(false);
                            self.name = Some(Vec::new());
                        } else if self.named.take() == Some(true) {
                            // A string `content`: not the array the cache reads.
                            self.met = true;
                        }
                    }
                }
                b'{' | b'[' => {
                    if self.depth == 1 && self.named.take() == Some(true) && !std::mem::replace(&mut self.met, true) {
                        self.collecting = (b == b'[').then(|| vec![b]);
                    }
                    self.depth += 1;
                    self.name_next = self.depth == 1 && b == b'{';
                }
                b'}' | b']' => {
                    self.depth = self.depth.saturating_sub(1);
                    if self.depth == 1
                        && let Some(collected) = self.collecting.take()
                    {
                        self.found = Some(collected);
                    }
                }
                b',' if self.depth == 1 => {
                    self.name_next = true;
                    self.named = None;
                }
                b':' | b' ' | b'\t' | b'\n' | b'\r' => {}
                _ => {
                    // A scalar top-level value.
                    if self.depth == 1 && self.named.take() == Some(true) {
                        self.met = true;
                    }
                }
            }
        }
    }
}

/// Whether a raw member name spells `content`, escapes decoded.
fn is_content(name: &[u8]) -> bool {
    if !name.contains(&b'\\') {
        return name == b"content";
    }
    let mut quoted = Vec::with_capacity(name.len() + 2);
    quoted.push(b'"');
    quoted.extend_from_slice(name);
    quoted.push(b'"');
    serde_json::from_slice::<String>(&quoted).is_ok_and(|name| name == "content")
}

/// A completion waiting for the canonical verdict; the relay sets the message ID at
/// `message_stop`, or once it collected a buffered body, before it passes the bytes on.
pub(super) struct Pending {
    pub(super) completion: Completion,
    pub(super) request_id: String,
    pub(super) message_id: Arc<Mutex<Option<String>>>,
}

impl From<Ingress> for ClaudeIngress {
    fn from(inner: Ingress) -> Self {
        Self {
            inner,
            pending: None,
            replay: None,
        }
    }
}

impl ClaudeIngress {
    fn settle(&mut self, step: codec::Result<()>) -> codec::Result<()> {
        if self.inner.completed()
            && let Some(pending) = self.pending.take()
            && let Some(id) = pending.message_id.lock().expect("message id").take()
        {
            pending.completion.complete(&id, &pending.request_id);
        }
        if self.inner.completed() {
            if let Some(replay) = self.replay.take() {
                replay.complete();
            }
        } else if self.replay.as_ref().is_some_and(Replaying::upstream_error)
            && let Some(replay) = self.replay.take()
        {
            replay.reject();
        }
        step
    }
}

impl ResponseIngress for ClaudeIngress {
    fn flush_deadline(&self) -> Option<std::time::Instant> {
        self.inner.flush_deadline()
    }

    fn flush(&mut self, owner: &mut Writer) -> codec::Result<()> {
        let step = self.inner.flush(owner);
        self.settle(step)
    }

    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> codec::Result<()> {
        if let Some(replay) = &mut self.replay {
            replay.observe(bytes);
        }
        let step = self.inner.advance(owner, bytes);
        self.settle(step)
    }

    fn finish(&mut self, owner: &mut Writer) -> codec::Result<()> {
        let step = self.inner.finish(owner);
        self.settle(step)
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> codec::Result<()> {
        self.inner.fail(owner, status, scope)
    }
}

#[cfg(test)]
mod content_tests {
    use super::Content;

    /// `body` fed to [`Content`] `step` bytes at a time, with a `limit`.
    fn found(body: &str, step: usize, limit: usize) -> Option<String> {
        let mut content = Content::new(limit);
        for piece in body.as_bytes().chunks(step) {
            content.observe(piece);
        }
        content.found.map(|c| String::from_utf8(c).unwrap())
    }

    #[test]
    fn reads_the_top_level_content_array_as_sent() {
        let body = r#" {"id":"m","content" : [ {"type":"text","text":"a \"]\" [ {"} ] ,"usage":{"content":[1]}}"#;
        for step in [1, 3, body.len()] {
            assert_eq!(
                found(body, step, 1 << 20).as_deref(),
                Some(r#"[ {"type":"text","text":"a \"]\" [ {"} ]"#)
            );
        }
    }

    #[test]
    fn a_nested_or_later_content_is_not_the_message_content() {
        // Only the first top-level `content` counts, as gjson reads it.
        assert_eq!(
            found(r#"{"usage":{"content":[1]},"x":[{"content":[2]}]}"#, 1, 1 << 20),
            None
        );
        assert_eq!(found(r#"{"content":"text","content":[1]}"#, 2, 1 << 20), None);
        assert_eq!(found(r#"{"content":null,"content":[1]}"#, 2, 1 << 20), None);
        assert_eq!(
            found(r#"{"content":[1],"content":[2]}"#, 2, 1 << 20).as_deref(),
            Some("[1]")
        );
    }

    #[test]
    fn an_escaped_member_name_is_read_decoded() {
        let body = r#"{"\u0063ont\u0065nt":[1],"contents":[2]}"#;
        assert_eq!(found(body, 1, 1 << 20).as_deref(), Some("[1]"));
        assert_eq!(found(r#"{"contents":[2],"conten":[3]}"#, 1, 1 << 20), None);
    }

    #[test]
    fn content_past_the_limit_is_dropped() {
        let body = r#"{"content":[1,2,3]}"#;
        assert_eq!(found(body, 1, 7).as_deref(), Some("[1,2,3]"));
        assert_eq!(found(body, 1, 6), None);
    }
}
