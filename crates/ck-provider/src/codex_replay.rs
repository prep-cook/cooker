//! Codex reasoning replay for Claude clients (codex_executor_reasoning.go and
//! internal/cache/codex_reasoning_replay_cache.go).
//!
//! Claude clients drop Codex's encrypted reasoning and tool-call items from history.
//! After each completed turn the executor caches those items per (model, Claude Code
//! agent or session), behind a marker that fingerprints the request input and the
//! assistant message, and re-inserts them before the matching turn of later requests.
//! An upstream `thinking_signature_invalid` rejection clears the entry.

use ck_config::gostr::GoStr;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::gostr::trim_space;
use crate::json::{self as gj, Kind, Res};
use sha2::{Digest, Sha256};

mod turns;
pub(crate) use turns::assistant_fingerprint;
use turns::insert_turns;

/// `CodexReasoningReplayTurnType`: the internal turn-boundary marker.
pub(crate) const TURN_TYPE: &str = "cpa_codex_replay_turn";
const TTL: Duration = Duration::from_secs(3600);
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MAX_BYTES: usize = 64 << 20;
const EVICT_TO_BYTES: usize = 56 << 20;
const MAX_ENTRIES: usize = 10240;
const MAX_TURNS_PER_ENTRY: usize = 256;
const MAX_BYTES_PER_ENTRY: usize = 16 << 20;
const EVICT_BATCH: usize = 128;

/// `strings.TrimSpace(r.String())`.
fn text(r: &Res<'_>) -> String {
    String::from_utf8_lossy(trim_space(&r.bytes())).into_owned()
}

pub(crate) fn field(item: &Res<'_>, key: &str) -> String {
    text(&item.get(key))
}

fn item_type(item: &[u8]) -> String {
    text(&gj::get(item, "type"))
}

// ------------------------------------------------------------------------------- cache

type Item = Arc<[u8]>;

struct Entry {
    items: Arc<Vec<Item>>,
    bytes: usize,
    touched: Instant,
}

#[derive(Default)]
struct State {
    entries: HashMap<String, Entry>,
    bytes: usize,
    swept: Option<Instant>,
}

impl State {
    fn remove(&mut self, key: &str) -> Option<Entry> {
        let entry = self.entries.remove(key)?;
        self.bytes -= entry.bytes;
        Some(entry)
    }

    // Sweep on access so an idle cache does not need a timer.
    fn sweep(&mut self, now: Instant) {
        if self.swept.is_some_and(|last| now - last < SWEEP_INTERVAL) {
            return;
        }
        self.swept = Some(now);
        self.entries.retain(|_, entry| {
            if now - entry.touched <= TTL {
                return true;
            }
            self.bytes -= entry.bytes;
            false
        });
    }

    fn put(&mut self, key: String, items: Vec<Item>, touched: Instant) {
        let bytes = items.iter().map(|item| item.len()).sum();
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                items: Arc::new(items),
                bytes,
                touched,
            },
        );
        let batch = if self.entries.len() > MAX_ENTRIES {
            EVICT_BATCH
        } else {
            0
        };
        // Leave room for more writes before sorting the entries again.
        let byte_target = if self.bytes > MAX_BYTES {
            EVICT_TO_BYTES
        } else {
            MAX_BYTES
        };
        if batch != 0 || self.bytes > byte_target {
            let mut oldest: Vec<_> = self.entries.iter().map(|(k, e)| (e.touched, k.clone())).collect();
            oldest.sort_unstable();
            for (index, (_, key)) in oldest.into_iter().enumerate() {
                if index >= batch && self.bytes <= byte_target {
                    break;
                }
                self.remove(&key);
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct Cache {
    state: Mutex<State>,
}

fn cache_key(model: &str, session: &str) -> Option<String> {
    let (model, session) = (model.trim(), session.trim());
    (!model.is_empty() && !session.is_empty()).then(|| format!("codex-reasoning-replay\0{model}\0{session}"))
}

impl Cache {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn get(&self, model: &str, session: &str) -> Option<Arc<Vec<Item>>> {
        let key = cache_key(model, session)?;
        let mut state = self.lock();
        let now = Instant::now();
        state.sweep(now);
        let entry = state.entries.get_mut(&key)?;
        if now - entry.touched > TTL {
            state.remove(&key);
            return None;
        }
        entry.touched = now;
        Some(Arc::clone(&entry.items))
    }

    pub(crate) fn append(&self, model: &str, session: &str, items: &[Vec<u8>]) -> bool {
        let Some(key) = cache_key(model, session) else {
            return false;
        };
        let Some(normalized) = normalize_turn(items) else {
            return false;
        };
        let mut state = self.lock();
        let now = Instant::now();
        state.sweep(now);
        // A reader holding the old snapshot only forces a copy of the item references.
        let existing = state
            .remove(&key)
            .filter(|entry| now - entry.touched <= TTL)
            .map(|entry| Arc::unwrap_or_clone(entry.items))
            .unwrap_or_default();
        state.put(key, append_turn(existing, normalized), now);
        true
    }

    fn delete(&self, model: &str, session: &str) {
        if let Some(key) = cache_key(model, session) {
            self.lock().remove(&key);
        }
    }
}

/// `normalizeCodexReasoningReplayItems`: `None` when nothing replayable remains.
fn normalize_turn(items: &[Vec<u8>]) -> Option<Vec<Item>> {
    let normalized = trim(items.iter().filter_map(|i| normalize(i).map(Item::from)).collect());
    (!normalized.is_empty()).then_some(normalized)
}

/// `appendCodexReasoningReplayTurn`: a turn whose marker id is already stored is not
/// appended again.
fn append_turn(mut existing: Vec<Item>, turn: Vec<Item>) -> Vec<Item> {
    if existing.first().is_some_and(|i| item_type(i) != TURN_TYPE) {
        existing.clear();
    }
    let turn_id = turn
        .first()
        .filter(|i| item_type(i) == TURN_TYPE)
        .map(|i| text(&gj::get(i, "id")))
        .unwrap_or_default();
    let known = !turn_id.is_empty()
        && existing
            .iter()
            .any(|i| item_type(i) == TURN_TYPE && text(&gj::get(i, "id")) == turn_id);
    if !known {
        existing.extend(turn);
    }
    trim(existing)
}

/// `trimCodexReasoningReplayItems`: oldest turns go until the entry fits.
fn trim(mut items: Vec<Item>) -> Vec<Item> {
    loop {
        let mut starts = vec![0];
        let mut total = 0;
        for (index, item) in items.iter().enumerate() {
            total += item.len();
            if index > 0 && item_type(item) == TURN_TYPE {
                starts.push(index);
            }
        }
        if starts.len() <= MAX_TURNS_PER_ENTRY && total <= MAX_BYTES_PER_ENTRY {
            return items;
        }
        if starts.len() <= 1 {
            return Vec::new();
        }
        items.drain(..starts[1]);
    }
}

/// `normalizeCodexReasoningReplayItem`: the minimal shape Responses input replay accepts.
fn normalize(item: &[u8]) -> Option<Vec<u8>> {
    let r = gj::parse(item);
    match item_type(item).as_str() {
        TURN_TYPE => {
            let id = field(&r, "id");
            if id.is_empty() {
                return None;
            }
            let mut out = format!(r#"{{"type":"{TURN_TYPE}"}}"#).into_bytes();
            gj::set_str(&mut out, "id", &id);
            for key in ["assistant_fingerprint", "request_fingerprint"] {
                let value = field(&r, key);
                if !value.is_empty() {
                    gj::set_str(&mut out, key, &value);
                }
            }
            let call_ids = r.get("call_ids");
            if call_ids.is_array() {
                for id in call_ids.array() {
                    let id = text(&id);
                    if !id.is_empty() {
                        gj::set_str(&mut out, "call_ids.-1", &id);
                    }
                }
            }
            Some(out)
        }
        "reasoning" => {
            let encrypted = r.get("encrypted_content");
            if encrypted.kind != Kind::String {
                return None;
            }
            let value = encrypted.bytes();
            if trim_space(&value) != &value[..] || !crate::signature::is_valid_gpt_reasoning_signature(&value[..]) {
                return None;
            }
            let mut out = br#"{"type":"reasoning","summary":[],"content":null}"#.to_vec();
            gj::set_str(&mut out, "encrypted_content", &value[..]);
            Some(out)
        }
        "function_call" => {
            let (call_id, name) = (field(&r, "call_id"), field(&r, "name"));
            let arguments = r.get("arguments");
            if call_id.is_empty() || name.is_empty() || arguments.kind != Kind::String {
                return None;
            }
            let mut out = br#"{"type":"function_call"}"#.to_vec();
            gj::set_str(&mut out, "call_id", &call_id);
            gj::set_str(&mut out, "name", &name);
            gj::set_str(&mut out, "arguments", &arguments.bytes()[..]);
            Some(out)
        }
        "custom_tool_call" => {
            let (call_id, name) = (field(&r, "call_id"), field(&r, "name"));
            let input = r.get("input");
            if call_id.is_empty() || name.is_empty() || !input.exists() {
                return None;
            }
            let mut out = br#"{"type":"custom_tool_call","status":"completed"}"#.to_vec();
            let status = field(&r, "status");
            if !status.is_empty() {
                gj::set_str(&mut out, "status", &status);
            }
            gj::set_str(&mut out, "call_id", &call_id);
            gj::set_str(&mut out, "name", &name);
            if input.kind == Kind::String {
                gj::set_str(&mut out, "input", &input.bytes()[..]);
            } else {
                gj::set_raw(&mut out, "input", input.raw());
            }
            Some(out)
        }
        _ => None,
    }
}

// ------------------------------------------------------------------------------- scope

/// Where one request's replay lives (`codexReasoningReplayScope`). The session is namespaced
/// by the turn's owner (`codex_shape::replay_owner`), so one session id never reaches the
/// turns of another caller or upstream credential.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Scope {
    model: String,
    session: String,
    pub(crate) request_fingerprint: String,
}

impl Scope {
    pub(crate) fn valid(&self) -> bool {
        !self.model.trim().is_empty() && !self.session.trim().is_empty()
    }

    /// The scope of an upstream request for `session`, owned by `owner`: `body` holds its
    /// `model` and `input` its items. `model` is the upstream model, used when the body
    /// names none.
    pub(crate) fn of(model: &str, body: &[u8], input: &[u8], session: &str, owner: &str) -> Self {
        let session = session.trim();
        // No turn is cached or replayed without a session, so there is nothing to hash.
        if session.is_empty() {
            return Self::default();
        }
        let mut named = text(&gj::get(body, "model"));
        if named.is_empty() {
            named = crate::thinking::parse_suffix(model).model_name;
        }
        let items = gj::get(input, "input").array();
        Self {
            model: named,
            session: format!("{owner}\0{session}"),
            request_fingerprint: prefix_fingerprint(&items, items.len()),
        }
    }
}

/// Inserts the cached turns of `scope` into the `input` of `body`.
pub(crate) fn insert(cache: &Cache, scope: &Scope, body: Vec<u8>) -> Vec<u8> {
    if !scope.valid() {
        return body;
    }
    let Some(items) = cache.get(&scope.model, &scope.session) else {
        return body;
    };
    match insert_turns(&body, &items).filter(|updated| std::str::from_utf8(updated).is_ok()) {
        Some(updated) => updated,
        None => body,
    }
}

/// Caches a turn (`codex_shape::replay_turn`).
pub(crate) fn keep(cache: &Cache, scope: &Scope, turn: &[Vec<u8>]) {
    cache.append(&scope.model, &scope.session, turn);
}

/// Discard replay when the upstream refuses its signature.
pub(crate) fn clear_on_invalid_signature(cache: &Cache, scope: &Scope, status: u16, body: &[u8]) {
    if scope.valid()
        && (crate::reasoning_recover::codex_refusal(status, body)
            || crate::codex_response::classification(status, &String::from_utf8_lossy(body))
                .is_some_and(|(code, _)| code == "thinking_signature_invalid"))
    {
        cache.delete(&scope.model, &scope.session);
    }
}

// --------------------------------------------------------------------------- insertion

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `codexReplayInputPrefixFingerprint`.
fn prefix_fingerprint(items: &[Res<'_>], end: usize) -> String {
    let mut hasher = Sha256::new();
    for item in items.iter().take(end) {
        hasher.update(b"\0item\0");
        hasher.update(item.raw());
    }
    hex(&hasher.finalize())
}

/// `codexReplayPrefixFingerprints`: every prefix fingerprint from one hashing pass,
/// extended on demand.
struct Prefixes<'r, 'a> {
    items: &'r [Res<'a>],
    hasher: Sha256,
    sums: Vec<String>,
}

impl<'r, 'a> Prefixes<'r, 'a> {
    fn new(items: &'r [Res<'a>]) -> Self {
        let hasher = Sha256::new();
        let first = hex(&hasher.clone().finalize());
        Self {
            items,
            hasher,
            sums: vec![first],
        }
    }

    fn at(&mut self, end: usize) -> &str {
        while self.sums.len() <= end {
            let next = self.sums.len() - 1;
            self.hasher.update(b"\0item\0");
            self.hasher.update(self.items[next].raw());
            self.sums.push(hex(&self.hasher.clone().finalize()));
        }
        &self.sums[end]
    }
}

/// `shortenCodexReplayCallIDIfNeeded`.
fn shorten(id: String) -> String {
    const LIMIT: usize = 64;
    if id.len() <= LIMIT {
        return id;
    }
    let sum = Sha256::digest(id.as_bytes());
    let suffix = format!("_{}", hex(&sum[..8]));
    format!("{}{suffix}", &id[..LIMIT - suffix.len()])
}

#[cfg(test)]
#[path = "codex_replay_tests.rs"]
mod tests;
