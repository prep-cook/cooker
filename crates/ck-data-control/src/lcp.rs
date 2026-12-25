//! The pure contract of Go's Merkle longest-common-prefix session matcher
//! (sdk/cliproxy/session/lcp.go): what a request without an explicit session brings to
//! selection ([`Request`], [`Prepared`]) and the hash helpers the matcher keys its state with.
//!
//! The protocol extraction that builds the contract (canonical turns, fingerprints,
//! `Prepared::new`, `environment_digest`, `Request::new`) lives in ck-provider's
//! `session::lcp` and hashes with [`sha_hex`] and [`field`] from here, so the Go-compatible
//! hash bytes have one implementation.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use ck_quota::upstream::canonical_model;

pub const DEFAULT_MAX_TURNS: usize = 1024;
// ponytail: Go's caps, which bound entries, not bytes. With session affinity on and four
// interleaved agent sessions sending no session ID (counting allocator, 2026-10-06, MB of
// 1,024 kB), 150-turn conversations at one request every 3 s held 57.7 MB of heap after
// an hour and then 60.7 to 67.0 MB (the 1 h TTL), and 300-turn conversations at one
// request a second held 82.2 MB from 40 minutes on, under these caps. Each turn binds a
// new group, so prefix entries grow with the square of a conversation's length, and every
// fingerprint and prefix key is a 64-character hex string. Keeping 32-byte digests would
// cut that without moving the caps; lower caps would be a difference from Go.
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) const DEFAULT_MAX_GROUPS: usize = 4096;
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) const DEFAULT_MAX_PREFIXES: usize = 262_144;
pub const MAX_TURNS: usize = 4096;
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) const MIN_COMPACTION_OVERLAP: usize = 2;
pub const PROBE_WINDOW: usize = 32;
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) const MAX_TAILS_PER_KEY: usize = 16;

mod compaction;
mod groups;
mod keys;
pub use keys::*;

/// Go `MerklePrefixMatch` (and `MerklePrefixBindResult`, which has no credential or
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
    group: u64,
}

impl Match {
    /// The session hierarchy Go's selector writes into the request metadata after a
    /// pick (`node_kind`, `is_fork`, `is_compaction`): a plain hit carries none.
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

/// Go `MerklePrefixMatcherConfig`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Limits {
    pub ttl: Duration,
    pub max_turns: usize,
    pub max_groups: usize,
    pub max_prefixes: usize,
}

struct Group {
    key: String,
    namespace: String,
    auth: String,
    session: String,
    parent: String,
    min_prefix: usize,
    fork: bool,
    compaction: bool,
    node_kind: String,
    environment: String,
    fingerprints: Vec<String>,
    tails: Vec<String>,
    prefix_keys: Vec<String>,
    expires: Instant,
    last_access: u64,
    lru: u64,
}

impl Group {
    /// The tail window indexed for compaction (Go falls back to all fingerprints).
    fn tail_window(&self) -> &[String] {
        if self.tails.is_empty() {
            &self.fingerprints
        } else {
            &self.tails
        }
    }
}

fn tail_key(tails: &[String]) -> Option<String> {
    let n = tails.len();
    (n >= MIN_COMPACTION_OVERLAP).then(|| format!("{}\0{}", tails[n - 2], tails[n - 1]))
}

#[derive(Default)]
struct Namespace {
    /// Sequence key to group.
    groups: HashMap<String, u64>,
    /// Prefix key to the groups (by sequence key) whose trajectory has that prefix.
    prefixes: HashMap<String, HashMap<String, u64>>,
    /// The last two tail fingerprints to the groups ending with them.
    tails: HashMap<String, BTreeSet<u64>>,
}

/// Go `MerklePrefixMatcher`: bounded (by groups and prefix entries, least recently used
/// first), expiring after the TTL, with no background task. Callers serialize access.
pub struct Matcher {
    limits: Limits,
    namespaces: HashMap<String, Namespace>,
    groups: HashMap<u64, Group>,
    /// LRU order: sequence number to group.
    lru: BTreeMap<u64, u64>,
    next_group: u64,
    next_lru: u64,
    group_count: usize,
    prefix_count: usize,
    /// Monotonic across `clear`, so a pre-clear generation never evicts a newer binding.
    access: u64,
    operations: u64,
}

impl Default for Matcher {
    fn default() -> Self {
        Self::new(Limits::default())
    }
}

impl Matcher {
    /// Go `NewMerklePrefixMatcherWithConfig`, defaults included.
    pub fn new(limits: Limits) -> Self {
        let mut limits = limits;
        if limits.ttl.is_zero() {
            limits.ttl = Duration::from_secs(3600);
        }
        if limits.max_turns == 0 {
            limits.max_turns = DEFAULT_MAX_TURNS;
        }
        if limits.max_groups == 0 {
            limits.max_groups = DEFAULT_MAX_GROUPS;
        }
        if limits.max_prefixes == 0 {
            limits.max_prefixes = DEFAULT_MAX_PREFIXES;
        }
        limits.max_prefixes = limits.max_prefixes.max(limits.max_turns);
        Self {
            limits,
            namespaces: HashMap::new(),
            groups: HashMap::new(),
            lru: BTreeMap::new(),
            next_group: 0,
            next_lru: 0,
            group_count: 0,
            prefix_count: 0,
            access: 0,
            operations: 0,
        }
    }

    /// A fresh matcher on `limits` that keeps counting access generations, so a lease
    /// picked before the change never evicts a binding made after it.
    pub fn reset(&mut self, limits: Limits) {
        let (access, next_group) = (self.access, self.next_group);
        *self = Self::new(limits);
        (self.access, self.next_group) = (access, next_group);
    }

    pub fn limits(&self) -> Limits {
        self.limits
    }

    /// Go's public-method defaults for missing tails and environment, then
    /// `sanitizeFingerprints` (at most `max_turns` fingerprints).
    fn context<'p>(&self, prepared: &'p Prepared) -> Option<(&'p [String], Vec<String>, String)> {
        let tails = if prepared.tails.is_empty() {
            last_window(&prepared.fingerprints)
        } else {
            prepared.tails.clone()
        };
        let environment = if prepared.environment.is_empty() {
            fallback_environment(&prepared.fingerprints, prepared.min_prefix)
        } else {
            prepared.environment.clone()
        };
        if !prepared.usable() {
            return None;
        }
        let fingerprints = &prepared.fingerprints[..prepared.fingerprints.len().min(self.limits.max_turns)];
        (prepared.min_prefix <= fingerprints.len()).then_some((fingerprints, tails, environment))
    }

    /// Go `BindFingerprintsWithContext`: records the sequence for `auth`; the result
    /// carries its session identity. `None` when nothing could be bound.
    pub fn bind(&mut self, namespace: &str, prepared: &Prepared, auth: &str, now: Instant) -> Option<Match> {
        let auth = auth.trim();
        if namespace.trim().is_empty() || auth.is_empty() {
            return None;
        }
        let (fingerprints, tails, environment) = self.context(prepared)?;
        self.tick(now);
        let bound = self.bind_locked(
            namespace,
            fingerprints,
            tails,
            environment,
            prepared.min_prefix,
            auth,
            now,
        );
        (!bound.session.is_empty()).then_some(bound)
    }

    /// Go `TouchFingerprintsWithContext`: refreshes the sequence if `auth` still owns it,
    /// or binds a new extension. False when another credential took it over.
    pub fn touch(&mut self, namespace: &str, prepared: &Prepared, auth: &str, now: Instant) -> bool {
        let auth = auth.trim();
        if namespace.trim().is_empty() || auth.is_empty() {
            return false;
        }
        let Some((fingerprints, tails, environment)) = self.context(prepared) else {
            return false;
        };
        self.tick(now);
        self.touch_locked(
            namespace,
            fingerprints,
            tails,
            environment,
            prepared.min_prefix,
            auth,
            now,
        )
    }

    /// Go `RemoveFingerprintsBefore`: drops the exact sequence bound to `auth` unless it
    /// was refreshed after `generation` (0: unconditionally).
    pub fn remove(
        &mut self,
        namespace: &str,
        fingerprints: &[String],
        auth: &str,
        generation: u64,
        now: Instant,
    ) -> bool {
        if namespace.is_empty() || auth.is_empty() || fingerprints.is_empty() {
            return false;
        }
        let fingerprints = &fingerprints[..fingerprints.len().min(self.limits.max_turns)];
        self.tick(now);
        let Some(ns) = self.namespaces.get(namespace) else {
            return false;
        };
        let Some(&id) = ns.groups.get(&sequence_key(fingerprints)) else {
            return false;
        };
        let group = &self.groups[&id];
        if group.auth != auth || (generation > 0 && group.last_access > generation) {
            return false;
        }
        self.remove_group(id);
        true
    }

    /// Go `InvalidateAuth`.
    pub fn invalidate(&mut self, auth: &str) {
        if auth.is_empty() {
            return;
        }
        let ids: Vec<u64> = self.ordered_ids(|g| g.auth == auth);
        ids.into_iter().for_each(|id| {
            self.remove_group(id);
        });
    }

    /// Drops the bindings of credentials `keep` rejects (removed credentials).
    pub fn retain(&mut self, keep: impl Fn(&str) -> bool) {
        let ids = self.ordered_ids(|g| !keep(&g.auth));
        ids.into_iter().for_each(|id| {
            self.remove_group(id);
        });
    }

    /// Go `Clear`; the access counter keeps counting.
    pub fn clear(&mut self) {
        self.namespaces.clear();
        self.groups.clear();
        self.lru.clear();
        self.group_count = 0;
        self.prefix_count = 0;
    }

    /// Go `LookupSession`: the credentials bound to an LCP session (sorted) and its
    /// namespace, without refreshing anything; expired groups are dropped.
    pub fn lookup(&mut self, session: &str, now: Instant) -> Option<(Vec<String>, String)> {
        if session.is_empty() {
            return None;
        }
        let expired = self.ordered_ids(|g| g.session == session && now >= g.expires);
        expired.into_iter().for_each(|id| {
            self.remove_group(id);
        });
        let active = self.ordered_ids(|g| g.session == session);
        let namespace = self.groups.get(active.first()?)?.namespace.clone();
        let mut auths: Vec<String> = active
            .iter()
            .map(|id| self.groups[id].auth.clone())
            .filter(|a| !a.is_empty())
            .collect();
        auths.sort();
        auths.dedup();
        (!auths.is_empty()).then_some((auths, namespace))
    }

    /// Go `touchLocked`.
    #[allow(clippy::too_many_arguments)]
    fn touch_locked(
        &mut self,
        namespace: &str,
        fingerprints: &[String],
        tails: Vec<String>,
        environment: String,
        min_prefix: usize,
        auth: &str,
        now: Instant,
    ) -> bool {
        let key = sequence_key(fingerprints);
        let existing = self
            .namespaces
            .entry(namespace.to_owned())
            .or_default()
            .groups
            .get(&key)
            .copied();
        let Some(id) = existing else {
            self.bind_locked(namespace, fingerprints, tails, environment, min_prefix, auth, now);
            return true;
        };
        if now >= self.groups[&id].expires {
            self.remove_group(id);
            self.bind_locked(namespace, fingerprints, tails, environment, min_prefix, auth, now);
            return true;
        }
        let group = self.groups.get_mut(&id).expect("indexed group");
        if group.auth != auth {
            if group.auth.is_empty() {
                group.auth = auth.to_owned();
            } else {
                // A delayed success never overwrites a failover's newer binding.
                return false;
            }
        }
        let access = self.next_access();
        let ttl = self.limits.ttl;
        let group = self.groups.get_mut(&id).expect("indexed group");
        group.expires = now + ttl;
        group.last_access = access;
        group.environment = environment;
        if !tails.is_empty() && group.tails != tails {
            let mut group = self.remove_group(id).expect("indexed group");
            group.tails = tails;
            self.add_group(id, group);
        }
        self.move_to_back(id);
        true
    }

    /// Go `bindLocked`.
    #[allow(clippy::too_many_arguments)]
    fn bind_locked(
        &mut self,
        namespace: &str,
        fingerprints: &[String],
        mut tails: Vec<String>,
        mut environment: String,
        min_prefix: usize,
        auth: &str,
        now: Instant,
    ) -> Match {
        if tails.is_empty() {
            tails = last_window(fingerprints);
        }
        if environment.is_empty() {
            environment = fallback_environment(fingerprints, min_prefix);
        }
        let key = sequence_key(fingerprints);
        let existing = self
            .namespaces
            .entry(namespace.to_owned())
            .or_default()
            .groups
            .get(&key)
            .copied();
        if let Some(id) = existing {
            let live = now < self.groups[&id].expires;
            let old = self.remove_group(id).expect("indexed group");
            if live {
                // Rebinding keeps the sequence's identity and lineage.
                let access = self.next_access();
                let group = Group {
                    key,
                    namespace: namespace.to_owned(),
                    auth: auth.to_owned(),
                    session: old.session.clone(),
                    parent: old.parent.clone(),
                    min_prefix,
                    fork: old.fork,
                    compaction: old.compaction,
                    node_kind: old.node_kind.clone(),
                    environment,
                    fingerprints: fingerprints.to_vec(),
                    tails,
                    prefix_keys: old.prefix_keys,
                    expires: now + self.limits.ttl,
                    last_access: access,
                    lru: 0,
                };
                let id = self.new_id();
                let access = self.add_group(id, group);
                return Match {
                    session: old.session,
                    parent: old.parent,
                    fork: old.fork,
                    compaction: old.compaction,
                    node_kind: old.node_kind,
                    access,
                    ..Match::default()
                };
            }
        }
        let mut auth = auth.to_owned();
        let found = self.match_locked(namespace, fingerprints, &tails, &environment, min_prefix, now, true);
        let mut bound = Match::default();
        if let Some(found) = found {
            if found.compaction && !found.auth.is_empty() && auth.is_empty() {
                auth = found.auth.clone();
            }
            bound = Match {
                auth: String::new(),
                prefix_length: 0,
                ..found
            };
        }
        let prefix_keys = rolling_prefix_keys(fingerprints);
        if bound.session.is_empty() {
            let first = match prefix_keys.len() {
                0 => String::new(),
                n => prefix_keys[if min_prefix > 0 && min_prefix <= n {
                    min_prefix - 1
                } else {
                    0
                }]
                .clone(),
            };
            bound.session = session_id(namespace, &first);
        }
        let access = self.next_access();
        let group = Group {
            key,
            namespace: namespace.to_owned(),
            auth,
            session: bound.session.clone(),
            parent: bound.parent.clone(),
            min_prefix,
            fork: bound.fork,
            compaction: bound.compaction,
            node_kind: bound.node_kind.clone(),
            environment,
            fingerprints: fingerprints.to_vec(),
            tails,
            prefix_keys,
            expires: now + self.limits.ttl,
            last_access: access,
            lru: 0,
        };
        let id = self.new_id();
        bound.access = self.add_group(id, group);
        bound
    }
}

mod matching;

#[cfg(test)]
#[path = "lcp_tests.rs"]
mod tests;
