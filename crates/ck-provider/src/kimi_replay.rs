//! Kimi native reasoning replay for Claude-format requests (kimi_thinking_replay.go,
//! internal/cache/kimi_thinking_replay_cache.go): Kimi's cache, model family and request
//! preparation on top of the shared replay helpers (crate::replay).
//!
//! After a complete response with signed thinking and a tool call, the assistant content
//! is cached per (model family, session); the next request restores it into the matching
//! assistant turn. Writes are conditional on the generation read, so a slower request
//! never overwrites newer content.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::exec::{ExecError, ExecRequest};
use crate::json as gj;
use bytes::Bytes;

use crate::replay::{
    MAX_BLOCKS_PER_ENTRY, MAX_BYTES_PER_ENTRY, ReplayTarget, key_digest, replayable, restore_turn, session_key,
};

const TTL: Duration = Duration::from_secs(3600);
const MAX_ENTRIES: usize = 10240;
const EVICT_BATCH: usize = 128;
/// The most bytes of keys and content all entries keep together.
const MAX_TOTAL_BYTES: usize = 256 << 20;

#[derive(Clone)]
struct Entry {
    content: Option<Arc<[u8]>>,
    at: Instant,
    generation: u64,
}

impl Entry {
    fn bytes(&self) -> usize {
        self.content.as_ref().map_or(0, |c| c.len())
    }
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
    total: usize,
    next_generation: u64,
    last_purge: Option<Instant>,
}

/// Go's cache cleanup ticker interval (signature_cache.go startCacheCleanup).
const PURGE_INTERVAL: Duration = Duration::from_secs(600);

/// The replay cache. One per Kimi executor (Go keeps one per process).
#[derive(Default)]
pub(crate) struct ReplayCache {
    inner: Mutex<Inner>,
}

/// The cache state one request read: replace/delete only if it is still current.
#[derive(Debug, Clone, Copy)]
struct Snapshot {
    generation: u64,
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

    /// Drops expired entries at most once per cleanup interval, like Go's ticker, so a
    /// request whose snapshot outlived the TTL cannot write into a purged key.
    fn purge(&mut self, now: Instant) {
        let last = *self.last_purge.get_or_insert(now);
        if now.duration_since(last) < PURGE_INTERVAL {
            return;
        }
        self.last_purge = Some(now);
        let total = &mut self.total;
        self.entries.retain(|key, e| {
            let keep = now.duration_since(e.at) <= TTL;
            if !keep {
                *total -= key.len() + e.bytes();
            }
            keep
        });
    }

    fn enforce_limits(&mut self) {
        while self.entries.len() > MAX_ENTRIES || self.total > MAX_TOTAL_BYTES {
            if self.entries.is_empty() {
                self.total = 0;
                return;
            }
            let mut oldest: Vec<(Instant, String)> = self.entries.iter().map(|(k, e)| (e.at, k.clone())).collect();
            oldest.sort();
            for (_, key) in oldest.into_iter().take(EVICT_BATCH) {
                self.remove(&key);
            }
        }
    }
}

impl ReplayCache {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reads the entry, reserving a tombstone when absent so a later write can be
    /// conditional on this read (GetKimiThinkingReplayWithSnapshotRequired).
    fn get(&self, key: &str, now: Instant) -> (Option<Arc<[u8]>>, Snapshot) {
        let mut inner = self.lock();
        inner.purge(now);
        let expired = inner.entries.get(key).is_some_and(|e| now.duration_since(e.at) > TTL);
        if expired {
            inner.remove(key);
        }
        if !inner.entries.contains_key(key) {
            let generation = inner.generation();
            inner.put(
                key,
                Entry {
                    content: None,
                    at: now,
                    generation,
                },
            );
            inner.enforce_limits();
        }
        let Some(entry) = inner.entries.get_mut(key) else {
            return (None, Snapshot { generation: 0 });
        };
        entry.at = now;
        (
            entry.content.clone(),
            Snapshot {
                generation: entry.generation,
            },
        )
    }

    fn replace_if_unchanged(&self, key: &str, snapshot: Snapshot, content: &[u8]) -> bool {
        self.replace_at(key, snapshot, content, Instant::now())
    }

    fn replace_at(&self, key: &str, snapshot: Snapshot, content: &[u8], now: Instant) -> bool {
        if !valid_content(content) {
            return false;
        }
        let mut inner = self.lock();
        inner.purge(now);
        if inner
            .entries
            .get(key)
            .is_none_or(|e| e.generation != snapshot.generation)
        {
            return false;
        }
        let generation = inner.generation();
        inner.put(
            key,
            Entry {
                content: Some(Arc::from(content)),
                at: Instant::now(),
                generation,
            },
        );
        inner.enforce_limits();
        true
    }

    fn delete_if_unchanged(&self, key: &str, snapshot: Snapshot) -> bool {
        let mut inner = self.lock();
        inner.purge(Instant::now());
        if inner
            .entries
            .get(key)
            .is_none_or(|e| e.generation != snapshot.generation)
        {
            return false;
        }
        let generation = inner.generation();
        inner.put(
            key,
            Entry {
                content: None,
                at: Instant::now(),
                generation,
            },
        );
        true
    }
}

fn valid_content(content: &[u8]) -> bool {
    if content.is_empty() || content.len() > MAX_BYTES_PER_ENTRY || !gj::valid(content) {
        return false;
    }
    let root = gj::parse(content);
    root.is_array() && {
        let n = root.array().len();
        n > 0 && n <= MAX_BLOCKS_PER_ENTRY
    }
}

/// `kimiThinkingReplayModelFamily`: K3 variants share replay state.
pub(crate) fn model_family(model: &str) -> String {
    let base = crate::thinking::parse_suffix(model.trim()).model_name;
    match crate::kimi::normalize_upstream_model(&base).as_str() {
        "k3" | "k3-256k" => "k3".into(),
        other => other.into(),
    }
}

/// One request's replay scope; `read` holds the cache and the snapshot it returned once
/// the request has a key (Go `cacheReady`).
pub(crate) struct Scope {
    key: String,
    read: Option<(Arc<ReplayCache>, Snapshot)>,
    pub(crate) applied: bool,
}

impl Scope {
    /// Caches complete replayable content, or clears stale content otherwise.
    pub(crate) fn store(&self, content: &[u8]) {
        if replayable(content) {
            self.write(Some(content));
        } else {
            self.write(None);
        }
    }

    pub(crate) fn clear(&self) {
        self.write(None);
    }

    /// Replaces (`Some`) or deletes (`None`) the state this request read, only if it is
    /// still current.
    fn write(&self, content: Option<&[u8]>) {
        if self.key.is_empty() {
            return;
        }
        let Some((cache, snapshot)) = &self.read else {
            return;
        };
        match content {
            Some(content) => {
                cache.replace_if_unchanged(&self.key, *snapshot, content);
            }
            None => {
                cache.delete_if_unchanged(&self.key, *snapshot);
            }
        }
    }

    /// Caches the `content` array of a buffered Claude response.
    pub(crate) fn store_response(&self, response: &[u8]) {
        let content = gj::get(response, "content");
        if content.is_array() {
            self.store(content.raw());
        }
    }
}

/// `prepareKimiThinkingReplayRequest`: restores cached content into `req.body` when it
/// matches the latest assistant turn.
pub(crate) fn prepare(cache: &Arc<ReplayCache>, req: &mut ExecRequest) -> Scope {
    let family = model_family(&req.model);
    let session = session_key(req, &req.body);
    let key = if family.trim().is_empty() || session.trim().is_empty() {
        String::new()
    } else {
        key_digest(&format!("kimi-thinking-replay\0{}\0{}", family.trim(), session.trim()))
    };
    let (scope, restored) = restore(cache, key, &req.body);
    if let Some(body) = restored {
        req.body = body;
    }
    scope
}

pub(crate) fn prepare_contract(
    cache: &Arc<ReplayCache>,
    credential: &crate::credential::Credential,
    model: &str,
    client: &crate::types::Client<'_>,
    body: &[u8],
) -> (Scope, Option<Bytes>) {
    use sha2::{Digest, Sha256};
    let family = model_family(model);
    let session =
        crate::replay::session_key_of(client.headers, client.execution_session, &client.caller.principal, body);
    let key = if family.trim().is_empty() || session.trim().is_empty() {
        String::new()
    } else {
        // Execution-session keys alone are not an account or caller boundary.
        let owner = Sha256::digest(client.caller.principal.as_bytes());
        key_digest(&format!(
            "kimi-contract-replay\0{}\0{}\0{owner:x}\0{family}\0{session}",
            credential.id, client.caller.provider
        ))
    };
    restore(cache, key, body)
}

fn restore(cache: &Arc<ReplayCache>, key: String, original: &[u8]) -> (Scope, Option<Bytes>) {
    let mut scope = Scope {
        key,
        read: None,
        applied: false,
    };
    if scope.key.is_empty() {
        return (scope, None);
    }
    let (content, snapshot) = cache.get(&scope.key, Instant::now());
    scope.read = Some((cache.clone(), snapshot));
    let restored = content
        .and_then(|content| restore_turn(original, &content))
        .map(Bytes::from);
    scope.applied = restored.is_some();
    (scope, restored)
}

/// Go clears applied replay only for request rejections (status 400 and 422).
pub(crate) fn clears_after(error: &ExecError) -> bool {
    matches!(error.status, 400 | 422)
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

#[cfg(test)]
mod tests {
    use super::*;

    const CACHED: &str = r#"[{"type":"thinking","thinking":"plan","signature":"sig-1"},{"type":"text","text":"Calling."},{"type":"tool_use","id":"toolu_1","name":"read","input":{"path":"a"}}]"#;

    #[test]
    fn family_shares_k3_variants_only() {
        assert_eq!(model_family("kimi-k3"), "k3");
        assert_eq!(model_family("kimi-k3-256k(high)"), "k3");
        assert_eq!(model_family("kimi-k2.8"), "kimi-for-coding");
        assert_eq!(model_family("kimi-k2.5"), "k2.5");
    }

    #[test]
    fn conditional_writes_keep_newer_content() {
        let cache = ReplayCache::default();
        let now = Instant::now();
        let (_, first) = cache.get("k", now);
        let (_, second) = cache.get("k", now);
        assert!(cache.replace_if_unchanged("k", second, CACHED.as_bytes()));
        assert!(
            !cache.replace_if_unchanged("k", first, CACHED.as_bytes()),
            "stale snapshot loses"
        );
        let (content, third) = cache.get("k", now);
        assert_eq!(content.as_deref(), Some(CACHED.as_bytes()));
        assert!(cache.delete_if_unchanged("k", third));
        assert!(cache.get("k", now).0.is_none());
        assert!(cache.get("k", now + TTL + Duration::from_secs(1)).0.is_none());

        // A snapshot that outlives the TTL cannot write after the cleanup purged its key.
        let cache = ReplayCache::default();
        let (_, stale) = cache.get("k", now);
        let late = now + TTL + PURGE_INTERVAL + Duration::from_secs(1);
        assert!(!cache.replace_at("k", stale, CACHED.as_bytes(), late));
    }

    /// A multi-megabyte session id is kept as a digest, and the byte total counts the key.
    #[test]
    fn a_session_of_any_length_costs_a_fixed_key() {
        let fx = serde_json::json!({"request": {"body": "{}", "source": "claude", "model": "kimi-k3"}});
        let mut req = crate::kimi_fixture::request(&fx, "caller");
        req.body = Bytes::from(format!(r#"{{"prompt_cache_key":"{}"}}"#, "s".repeat(8 << 20)));
        let cache = Arc::new(ReplayCache::default());
        let scope = prepare(&cache, &mut req);
        assert_eq!(scope.key.len(), 64);
        assert_eq!(cache.lock().total, 64);
        scope.store(CACHED.as_bytes());
        assert_eq!(cache.lock().total, 64 + CACHED.len());
    }
}
