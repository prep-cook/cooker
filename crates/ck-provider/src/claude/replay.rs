//! Claude-compatible thinking replay (claude_thinking_replay.go,
//! internal/cache/claude_thinking_replay_cache.go).
//!
//! For is-compat Claude API-key models, complete assistant content carrying signed
//! thinking and a tool call is cached per (credential and model, session). Unlike Kimi's
//! single entry, a session keeps up to 64 distinct turns; each request restores every
//! cached turn whose non-thinking parts match an unsigned assistant turn. Writes are
//! conditional on the generation the request read, so a slower request never
//! overwrites newer content.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::credential::Credential;
use crate::exec::ExecStream;
use crate::json as gj;
use bytes::Bytes;
use sha2::{Digest, Sha256};

const TTL: Duration = Duration::from_secs(3600);
const MAX_ENTRIES: usize = 10240;
const EVICT_BATCH: usize = 128;
const MAX_BYTES_PER_SESSION: usize = MAX_BYTES_PER_ENTRY;
const MAX_TURNS_PER_SESSION: usize = 64;
/// The most bytes of keys and content all sessions keep together.
const MAX_TOTAL_BYTES: usize = 256 << 20;
const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

use crate::replay::{Accumulator, MAX_BLOCKS_PER_ENTRY, MAX_BYTES_PER_ENTRY, ReplayTarget};

/// `claudeThinkingReplayJSONEqual`: both decode, and their Go encodings are equal.
fn json_equal(left: &[u8], right: &[u8]) -> bool {
    match (crate::json::canonical(left), crate::json::canonical(right)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

#[derive(Clone)]
struct Entry {
    contents: Vec<Arc<[u8]>>,
    at: Instant,
    generation: u64,
    deleted: bool,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.contents.iter().map(|c| c.len()).sum()
    }
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    total: usize,
    next_generation: u64,
    /// When the last expiry sweep ran (Go's ten-minute cache cleanup ticker).
    swept: Option<Instant>,
}

impl Inner {
    fn generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }

    fn put(&mut self, key: &str, entry: Entry) {
        self.total += key.len() + entry.bytes();
        if let Some(old) = self.entries.insert(key.to_owned(), entry) {
            self.total -= key.len() + old.bytes();
        }
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.entries.remove(key) {
            self.total -= key.len() + old.bytes();
        }
    }

    /// `purgeExpiredClaudeThinkingReplayCache`, run when Go's ten-minute cleanup would
    /// have: expired entries are removed, so their old generations stop accepting writes.
    // ponytail: swept lazily on cache access instead of by a background ticker; an idle
    // cache keeps expired content in memory until the next request.
    fn sweep(&mut self, now: Instant) {
        if self.swept.is_some_and(|at| now.duration_since(at) < SWEEP_INTERVAL) {
            return;
        }
        self.swept = Some(now);
        let expired: Vec<String> = self
            .entries
            .iter()
            .filter(|(_, e)| now.duration_since(e.at) > TTL)
            .map(|(k, _)| k.clone())
            .collect();
        for key in expired {
            self.remove(&key);
        }
    }

    /// `enforceClaudeThinkingReplayLimitsLocked`: drop the oldest 128 at a time.
    fn enforce(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.total > MAX_TOTAL_BYTES {
            let mut oldest: Vec<(Instant, String)> = self.entries.iter().map(|(k, e)| (e.at, k.clone())).collect();
            oldest.sort();
            for (_, key) in oldest.into_iter().take(EVICT_BATCH) {
                self.remove(&key);
            }
        }
    }
}

/// The generation a request read (Go `ClaudeThinkingReplaySnapshot`).
#[derive(Clone, Copy)]
struct Snapshot(u64);

/// Process-wide Claude replay cache.
#[derive(Default)]
pub(crate) struct ReplayCache(Mutex<Inner>);

/// The process's cache, shared by every executor like Go's package-level cache.
pub(crate) fn shared() -> Arc<ReplayCache> {
    static SHARED: std::sync::OnceLock<Arc<ReplayCache>> = std::sync::OnceLock::new();
    SHARED.get_or_init(Arc::default).clone()
}

impl ReplayCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `GetClaudeThinkingReplayWithSnapshotRequired`: a missing or expired entry is
    /// reserved as deleted so a conditional write can follow.
    fn get(&self, key: &str, now: Instant) -> (Vec<Arc<[u8]>>, Snapshot) {
        let mut inner = self.lock();
        inner.sweep(now);
        let live = inner
            .entries
            .get(key)
            .filter(|e| now.duration_since(e.at) <= TTL)
            .cloned();
        let mut entry = match live {
            Some(entry) => entry,
            None => {
                inner.remove(key);
                let generation = inner.generation();
                let reserved = Entry {
                    contents: Vec::new(),
                    at: now,
                    generation,
                    deleted: true,
                };
                inner.put(key, reserved.clone());
                inner.enforce();
                reserved
            }
        };
        entry.at = now;
        if let Some(stored) = inner.entries.get_mut(key) {
            stored.at = now;
        }
        let contents = if entry.deleted { Vec::new() } else { entry.contents };
        (contents, Snapshot(entry.generation))
    }

    /// `ReplaceClaudeThinkingReplayIfUnchanged` with `appendClaudeThinkingReplayContent`.
    fn append_if_unchanged(&self, key: &str, snapshot: Snapshot, content: &[u8]) -> bool {
        self.append_at(key, snapshot, content, Instant::now())
    }

    fn append_at(&self, key: &str, snapshot: Snapshot, content: &[u8], now: Instant) -> bool {
        if !valid_content(content) {
            return false;
        }
        let mut inner = self.lock();
        inner.sweep(now);
        let Some(entry) = inner.entries.get(key).filter(|e| e.generation == snapshot.0) else {
            return false;
        };
        let mut contents = if entry.deleted {
            Vec::new()
        } else {
            entry.contents.clone()
        };
        append_turn(&mut contents, content);
        let generation = inner.generation();
        inner.put(
            key,
            Entry {
                contents,
                at: now,
                generation,
                deleted: false,
            },
        );
        inner.enforce();
        true
    }

    /// `DeleteClaudeThinkingReplayIfUnchanged`: a tombstone with a new generation.
    fn delete_if_unchanged(&self, key: &str, snapshot: Snapshot) -> bool {
        let mut inner = self.lock();
        if inner.entries.get(key).is_none_or(|e| e.generation != snapshot.0) {
            return false;
        }
        let generation = inner.generation();
        inner.put(
            key,
            Entry {
                contents: Vec::new(),
                at: Instant::now(),
                generation,
                deleted: true,
            },
        );
        true
    }
}

/// `appendClaudeThinkingReplayContent`: a new turn unless an equal one is cached, oldest
/// turns dropped beyond 64 turns or 8 MiB.
fn append_turn<T: AsRef<[u8]> + for<'a> From<&'a [u8]>>(contents: &mut Vec<T>, content: &[u8]) {
    if contents.iter().any(|existing| json_equal(existing.as_ref(), content)) {
        return;
    }
    contents.push(T::from(content));
    while contents.len() > MAX_TURNS_PER_SESSION
        || contents.iter().map(|c| c.as_ref().len()).sum::<usize>() > MAX_BYTES_PER_SESSION
    {
        contents.remove(0);
    }
}

/// `validClaudeThinkingReplayContent`.
fn valid_content(content: &[u8]) -> bool {
    if content.is_empty() || content.len() > MAX_BYTES_PER_SESSION || !gj::valid(content) {
        return false;
    }
    let root = gj::parse(content);
    root.is_array() && (1..=MAX_BLOCKS_PER_ENTRY).contains(&root.array().len())
}

/// One request's replay scope (Go `claudeThinkingReplayScope` with a successful read).
pub(crate) struct Scope {
    cache: Arc<ReplayCache>,
    key: String,
    snapshot: Snapshot,
    pub(crate) applied: bool,
    /// A rejected replay was cleared; this attempt must not append to its old snapshot.
    recovered: AtomicBool,
}

impl Scope {
    /// `cacheClaudeThinkingReplayContent`: append replayable content, else clear.
    fn store(&self, content: &[u8]) {
        if crate::replay::replayable(content) {
            self.write(Some(content));
        } else {
            self.clear();
        }
    }

    /// `clearClaudeThinkingReplayContent`.
    pub(crate) fn clear(&self) {
        self.write(None);
    }

    /// Clears rejected history and prevents this response from writing to the old snapshot.
    pub(crate) fn recover(&self) {
        self.recovered.store(true, Ordering::Relaxed);
        self.clear();
    }

    /// Appends (`Some`) or deletes (`None`) only if the state read is still current.
    fn write(&self, content: Option<&[u8]>) {
        match content {
            Some(content) => {
                self.cache.append_if_unchanged(&self.key, self.snapshot, content);
            }
            None => {
                self.cache.delete_if_unchanged(&self.key, self.snapshot);
            }
        }
    }

    /// `cacheClaudeThinkingReplayResponse`: the `content` array of a buffered message,
    /// else the content a buffered SSE body completes.
    pub(crate) fn store_response(&self, response: &[u8]) {
        if self.recovered.load(Ordering::Relaxed) {
            return;
        }
        let content = gj::get(response, "content");
        if content.is_array() {
            self.store(content.raw());
            return;
        }
        let mut accumulator = Accumulator::default();
        accumulator.observe(response);
        if let Some(content) = accumulator.content() {
            self.store(&content);
        }
    }

    /// [`Self::store_response`] for a buffered message whose `content` array was read out of
    /// the body as the relay passed it on.
    pub(crate) fn store_content(&self, content: &[u8]) {
        if !self.recovered.load(Ordering::Relaxed) {
            self.store(content);
        }
    }

    /// The end `wrapClaudeThinkingReplayStream` handles for a streamed response the canonical
    /// ingress completed: its complete content is cached.
    pub(crate) fn store_events(&self, accumulator: &mut Accumulator) {
        if self.recovered.load(Ordering::Relaxed) {
            return;
        }
        if let Some(content) = accumulator.content() {
            self.store(&content);
        }
    }

    /// An upstream `error` event in a streamed response: applied replay is cleared, as
    /// `wrapClaudeThinkingReplayStream` does.
    pub(crate) fn upstream_error(&self) {
        if !self.recovered.load(Ordering::Relaxed) && self.applied {
            self.clear();
        }
    }

    /// `wrapClaudeThinkingReplayStream`.
    pub(crate) fn wrap(self, stream: ExecStream) -> ExecStream {
        if self.recovered.load(Ordering::Relaxed) {
            return stream;
        }
        crate::replay::wrap_stream(stream, self)
    }
}

impl ReplayTarget for Scope {
    fn store(&self, content: &[u8]) {
        Scope::store(self, content);
    }

    fn clear(&self) {
        Scope::clear(self);
    }

    fn applied(&self) -> bool {
        self.applied
    }
}

/// `claudeThinkingReplayModelFamily`: the base model, scoped to the credential.
fn model_family(credential: &Credential, api_key: &str, base_url: &str, base_model: &str) -> String {
    let base = base_model.trim();
    if base.is_empty() {
        return String::new();
    }
    let identity = [credential.id.trim(), base_url.trim(), api_key.trim()]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    if identity.is_empty() {
        return format!("claude:{base}");
    }
    let digest = Sha256::digest(identity.as_bytes());
    let prefix: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("claude:{prefix}:{base}")
}

/// What `claudeThinkingReplayEnabled` reads from the attempt.
pub(crate) struct Gate<'a> {
    pub credential: &'a Credential,
    pub api_key: &'a str,
    /// The credential's own `base_url` attribute (`claudeCreds`).
    pub base_url: &'a str,
    pub base_model: &'a str,
    pub is_compat: bool,
    pub oauth_token: bool,
}

/// `prepareClaudeThinkingReplayRequest` when `claudeThinkingReplayEnabled`: Claude
/// clients of an is-compat Claude API-key model. Restores every cached turn into the
/// request's Messages body and returns the body when a turn was restored. `None` when
/// replay does not apply or no session identity exists.
/// Whether thinking replay serves this credential and model, whatever the request.
pub(super) fn eligible(gate: &Gate<'_>) -> bool {
    gate.credential.provider.trim().eq_ignore_ascii_case("claude")
        && auth_kind_is_api_key(gate.credential)
        && gate.is_compat
        && !gate.api_key.trim().is_empty()
        && !gate.oauth_token
}

pub(super) fn prepare(
    cache: &Arc<ReplayCache>,
    gate: &Gate<'_>,
    req: &super::Input<'_>,
) -> Option<(Scope, Option<Bytes>)> {
    if req.client_format != crate::format::Format::Claude || !eligible(gate) {
        return None;
    }
    let family = model_family(gate.credential, gate.api_key, gate.base_url, gate.base_model);
    let session = crate::replay::session_key_of(req.headers, req.execution_session, req.principal, req.body);
    if family.is_empty() || session.trim().is_empty() {
        return None;
    }
    let key = crate::replay::key_digest(&format!("claude-thinking-replay\0{family}\0{}", session.trim()));
    let (contents, snapshot) = cache.get(&key, Instant::now());
    let body = crate::replay::restore_turns(req.body, &contents);
    let scope = Scope {
        cache: cache.clone(),
        key,
        snapshot,
        applied: body.is_some(),
        recovered: AtomicBool::new(false),
    };
    Some((scope, body.map(Bytes::from)))
}

/// `Auth.AuthKind() == AuthKindAPIKey`.
fn auth_kind_is_api_key(credential: &Credential) -> bool {
    crate::registry::dynamic::auth_kind(credential) == Some("apikey")
}

/// `shouldClearKimiThinkingReplayAfterError`: only an upstream 400 or 422 classified as
/// Go's plain `statusErr` rejects applied replay. Callers ask this of upstream responses
/// only: local validation errors are other Go types, and a Fast request's direct answer
/// (`claudeFastDirectResponseError`) unwraps to `RequestTerminatedError`, so both keep
/// the cache.
pub(crate) fn upstream_rejects(error: &crate::exec::ExecError) -> bool {
    !error.direct && matches!(error.status, 400 | 422)
}

#[cfg(test)]
mod tests;
