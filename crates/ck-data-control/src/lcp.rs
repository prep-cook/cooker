//! The Merkle longest-common-prefix session matcher: what a request without an explicit
//! session brings to selection ([`Request`], [`Prepared`]), the [`Matcher`], and the hash
//! helpers it keys its state with. Its tests replay recordings of Go's matcher
//! (sdk/cliproxy/session/lcp.go), so both hash the same bytes.
//!
//! The extraction of the turns from a request (canonical turns, fingerprints, the
//! environment digest) lives in ck-provider's `session::lcp` and hashes with [`sha_hex`],
//! [`field`] and [`hex_digest`] from here.

use std::collections::BTreeMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use ck_quota::upstream::canonical_model;

pub const DEFAULT_MAX_TURNS: usize = 1024;
// Keep ten bindings per conversation for at least 20,000 open conversations.
pub(crate) const DEFAULT_MAX_GROUPS: usize = 220_000;
pub(crate) const DEFAULT_MAX_PREFIXES: usize = 3_000_000;
pub const MAX_TURNS: usize = 4096;
pub(crate) const MIN_COMPACTION_OVERLAP: usize = 2;
pub const PROBE_WINDOW: usize = 32;
pub(crate) const MAX_TAILS_PER_KEY: usize = 16;

mod compaction;
mod groups;
mod keys;
mod matching;
mod ranks;
mod trie;
pub use keys::*;
use trie::Trie;

/// What a request matched, or what [`Matcher::bind`] recorded (without the credential and
/// prefix length).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Match {
    pub auth: String,
    pub session: String,
    pub parent: String,
    pub prefix_length: usize,
    pub fork: bool,
    pub compaction: bool,
    pub node_kind: String,
    /// The access generation that guards later removal.
    pub access: u64,
    group: Id,
}

impl Match {
    /// The request's place in the session hierarchy (node kind, fork, compaction): a plain
    /// hit carries none.
    pub fn node(&self) -> (&'static str, bool, bool) {
        if self.fork {
            ("fork", true, false)
        } else if self.compaction {
            ("compaction", false, true)
        } else {
            ("", false, false)
        }
    }
}

/// The matcher's bounds; zero takes the default.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub ttl: Duration,
    pub max_turns: usize,
    pub max_groups: usize,
    pub max_prefixes: usize,
}

type Id = u32;

struct Binding {
    namespace: Arc<str>,
    auth: Box<str>,
    session: Arc<str>,
    parent: Arc<str>,
    fork: bool,
    compaction: bool,
    environment: Option<Fingerprint>,
    kind: NodeKind,
}

#[derive(Clone, Copy)]
enum NodeKind {
    Plain,
    Fork,
    Compaction,
}

impl NodeKind {
    fn from_match(found: &Match) -> Self {
        match found.node_kind.as_str() {
            "fork" => Self::Fork,
            "compaction" => Self::Compaction,
            _ => Self::Plain,
        }
    }
}

impl Binding {
    fn kind(&self) -> &'static str {
        match self.kind {
            NodeKind::Compaction => "compaction",
            NodeKind::Fork => "fork",
            NodeKind::Plain => "",
        }
    }
}

struct Group {
    binding: Arc<Binding>,
    expires: Instant,
    last_access: u64,
    born: u64,
    turns: u32,
    min_prefix: u32,
    prev: Id,
    next: Id,
    expiry_prev: Id,
    expiry_next: Id,
}

struct Trajectory<'a> {
    fingerprints: &'a [Fingerprint],
    tails: &'a [Fingerprint],
    environment: Option<Fingerprint>,
    min_prefix: usize,
}

impl Trajectory<'_> {
    fn extra_tail(&self) -> &[Fingerprint] {
        if self.tails == last_window(self.fingerprints) {
            &[]
        } else {
            self.tails
        }
    }
}

type TailKey = [Fingerprint; MIN_COMPACTION_OVERLAP];

/// Expiring message affinity, with no storage allocated before the first binding.
pub struct Matcher {
    limits: Limits,
    store: Option<Box<Store>>,
    access: u64,
}

#[derive(Default)]
struct Store {
    namespaces: BTreeMap<Arc<str>, Id>,
    trie: Trie,
    ranks: BTreeMap<(Id, u32), Box<ranks::Rank>>,
    rank_rows: usize,
    // Hashes only narrow the search; matching checks the full tail pair.
    tails: ranks::BirthIndex<u64>,
    // Only tails that cannot be read from the shared path need a separate copy.
    extra_tails: BTreeMap<Id, Box<[Fingerprint]>>,
    tail_hash: RandomState,
    children: ranks::BirthIndex<(Id, Arc<str>)>,
    first_expiry: Id,
    last_expiry: Id,
    oldest: Id,
    newest: Id,
    group_count: usize,
    prefix_count: usize,
    bytes: usize,
    access: u64,
    operations: u8,
    sweep_at: Option<Instant>,
}

impl Default for Matcher {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Matcher {
    pub fn new(mut limits: Limits) -> Self {
        if limits.ttl.is_zero() {
            limits.ttl = Duration::from_secs(3600);
        }
        limits.max_turns = if limits.max_turns == 0 {
            DEFAULT_MAX_TURNS
        } else {
            limits.max_turns.min(MAX_TURNS)
        };
        if limits.max_groups == 0 {
            limits.max_groups = DEFAULT_MAX_GROUPS;
        }
        if limits.max_prefixes == 0 {
            limits.max_prefixes = DEFAULT_MAX_PREFIXES;
        }
        limits.max_prefixes = limits.max_prefixes.max(limits.max_turns);
        Self {
            limits,
            store: None,
            access: 0,
        }
    }

    /// A fresh matcher on `limits` that keeps counting access generations, so a lease
    /// picked before the change never evicts a binding made after it.
    pub fn reset(&mut self, limits: Limits) {
        let access = self.store.as_ref().map_or(self.access, |store| store.access);
        *self = Self::new(limits);
        self.access = access;
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    fn store_mut(&mut self) -> &mut Store {
        self.store.get_or_insert_with(|| {
            Box::new(Store {
                access: self.access,
                ..Store::default()
            })
        })
    }

    fn context<'p>(&self, prepared: &'p Prepared) -> Option<Trajectory<'p>> {
        let fingerprints = &prepared.fingerprints[..prepared.fingerprints.len().min(self.limits.max_turns)];
        let min_prefix = prepared.min_prefix;
        if min_prefix == 0 || min_prefix > fingerprints.len() {
            return None;
        }
        let tails = if prepared.tails.is_empty() {
            last_window(&prepared.fingerprints)
        } else {
            &prepared.tails
        };
        let environment = prepared
            .environment
            .or_else(|| fallback_environment(&prepared.fingerprints, min_prefix));
        Some(Trajectory {
            fingerprints,
            tails,
            environment,
            min_prefix,
        })
    }

    /// Records the sequence for `auth` and returns its session identity.
    pub fn bind(&mut self, namespace: &str, prepared: &Prepared, auth: &str, now: Instant) -> Option<Match> {
        let auth = auth.trim();
        if namespace.trim().is_empty() || auth.is_empty() {
            return None;
        }
        let trajectory = self.context(prepared)?;
        let limits = self.limits;
        let store = self.store_mut();
        store.tick(now);
        Some(store.bind(namespace, &trajectory, auth, now, limits))
    }

    /// Refreshes the sequence if `auth` still owns it,
    /// or binds a new extension. False when another credential took it over.
    pub fn touch(&mut self, namespace: &str, prepared: &Prepared, auth: &str, now: Instant) -> bool {
        let auth = auth.trim();
        if namespace.trim().is_empty() || auth.is_empty() {
            return false;
        }
        let Some(trajectory) = self.context(prepared) else {
            return false;
        };
        let limits = self.limits;
        let store = self.store_mut();
        store.tick(now);
        if let Some((root, id)) = store.exact(namespace, trajectory.fingerprints)
            && store.live_since(now) < store.group(id).expires
        {
            return store.touch(root, id, &trajectory, auth, now, limits);
        }
        store.bind(namespace, &trajectory, auth, now, limits);
        true
    }

    /// Drops the exact sequence bound to `auth` unless it
    /// was refreshed after `generation` (0: unconditionally).
    pub fn remove(
        &mut self,
        namespace: &str,
        fingerprints: &[Fingerprint],
        auth: &str,
        generation: u64,
        now: Instant,
    ) -> bool {
        if namespace.is_empty() || auth.is_empty() || fingerprints.is_empty() {
            return false;
        }
        let Some(store) = self.store.as_mut() else { return false };
        let fingerprints = &fingerprints[..fingerprints.len().min(self.limits.max_turns)];
        store.tick(now);
        let Some((_, id)) = store.exact(namespace, fingerprints) else {
            return false;
        };
        let group = store.group(id);
        if store.sweep_at.is_some_and(|at| group.expires <= at)
            || group.binding.auth.as_ref() != auth
            || (generation > 0 && group.last_access > generation)
        {
            return false;
        }
        store.remove_group(id);
        true
    }

    /// Drops the bindings of credentials `keep` rejects (removed credentials).
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        if let Some(store) = &mut self.store {
            store.retain(|group| keep(&group.binding.auth));
        }
    }
}

#[cfg(test)]
#[path = "lcp_tests.rs"]
mod tests;
