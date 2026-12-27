//! Claude-compatible thinking replay (claude_thinking_replay.go,
//! internal/cache/claude_thinking_replay_cache.go).
//!
//! For is-compat Claude API-key models, complete assistant content carrying signed
//! thinking and a tool call is cached per (credential and model, session). Unlike Kimi's
//! single entry, a session keeps up to 64 distinct turns; each request restores every
//! cached turn whose non-thinking parts match an unsigned assistant turn. Writes are
//! conditional on the generation the request read, so a slower request never
//! overwrites newer content.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::credential::Credential;
use crate::json as gj;
use crate::replay::store::{Snapshot, Store};
use crate::replay::{Accumulator, MAX_BLOCKS_PER_ENTRY, MAX_BYTES_PER_ENTRY};
use bytes::Bytes;
use sha2::{Digest, Sha256};

const MAX_BYTES_PER_SESSION: usize = MAX_BYTES_PER_ENTRY;
const MAX_TURNS_PER_SESSION: usize = 64;

#[derive(Default)]
pub(crate) struct ReplayCache(Store<Vec<Arc<[u8]>>>);

/// The process's cache, shared by every executor like Go's package-level cache.
pub(crate) fn shared() -> Arc<ReplayCache> {
    static SHARED: std::sync::OnceLock<Arc<ReplayCache>> = std::sync::OnceLock::new();
    SHARED.get_or_init(Arc::default).clone()
}

impl ReplayCache {
    fn get(&self, key: &str, now: Instant) -> (Vec<Arc<[u8]>>, Snapshot) {
        self.0.get(key, now)
    }

    fn append_if_unchanged(&self, key: &str, snapshot: Snapshot, content: &[u8]) -> bool {
        self.append_at(key, snapshot, content, Instant::now())
    }

    fn append_at(&self, key: &str, snapshot: Snapshot, content: &[u8], now: Instant) -> bool {
        if !valid_content(content) {
            return false;
        }
        self.0.update(key, snapshot, now, |contents| {
            append_turn(contents, content);
            contents.iter().map(|c| c.len()).sum()
        })
    }

    fn delete_if_unchanged(&self, key: &str, snapshot: Snapshot) -> bool {
        self.0.delete_without_sweep(key, snapshot)
    }
}

/// `appendClaudeThinkingReplayContent`: a new turn unless an equal one is cached, oldest
/// turns dropped beyond 64 turns or 8 MiB.
fn append_turn(contents: &mut Vec<Arc<[u8]>>, content: &[u8]) {
    if !contents.is_empty()
        && let Some(new) = gj::canonical(content)
        && contents
            .iter()
            .any(|existing| gj::canonical(existing).is_some_and(|old| old == new))
    {
        return;
    }
    contents.push(Arc::from(content));
    while contents.len() > MAX_TURNS_PER_SESSION
        || contents.iter().map(|c| c.len()).sum::<usize>() > MAX_BYTES_PER_SESSION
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

    /// `cacheClaudeThinkingReplayResponse` for a buffered message whose `content` array was
    /// read out of the body as the relay passed it on.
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
