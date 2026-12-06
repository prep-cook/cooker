// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/lcp.rs (:23-34, :36-38 matcher constants; :79-89 sha_hex, field; :687-697 Prepared; :714-719 usable; :736-780 matcher helpers; :786-790 Request; :807-818 namespace, prepared)
//! The pure contract of Go's Merkle longest-common-prefix session matcher
//! (sdk/cliproxy/session/lcp.go): what a request without an explicit session brings to
//! selection ([`Request`], [`Prepared`]) and the hash helpers the matcher keys its state with.
//!
//! The protocol extraction that builds the contract (canonical turns, fingerprints,
//! `Prepared::new`, `environment_digest`, `Request::new`) lives in ck-provider's
//! `session::lcp` and hashes with [`sha_hex`] and [`field`] from here, so the Go-compatible
//! hash bytes have one implementation (slice-2-plan §2.4). The matcher itself joins this
//! module with the scheduler split (slice-2-plan §2.1, track S).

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

pub fn sha_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// Go `writeFingerprintField`.
pub fn field(hash: &mut Sha256, value: &[u8]) {
    hash.update(value.len().to_string().as_bytes());
    hash.update(b":");
    hash.update(value);
    hash.update(b"\0");
}

/// Go `PrepareExt`: what a request contributes to matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prepared {
    /// One per turn, at most 4096.
    pub fingerprints: Vec<String>,
    /// The first prefix that includes a non-system turn (0: none).
    pub min_prefix: usize,
    /// The fingerprints of the last 32 turns.
    pub tails: Vec<String>,
    /// Go `EnvironmentDigest` over the system turns.
    pub environment: String,
}

impl Prepared {
    /// Go's guard before matching or binding.
    pub fn usable(&self) -> bool {
        !self.fingerprints.is_empty() && self.min_prefix > 0 && self.min_prefix <= self.fingerprints.len()
    }
}

/// Go `fallbackEnvironmentDigest` and `environmentDigest`: the leading system-turn
/// fingerprints.
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn fallback_environment(fingerprints: &[String], min_prefix: usize) -> String {
    if min_prefix <= 1 || fingerprints.is_empty() {
        return String::new();
    }
    let mut hash = Sha256::new();
    for fp in &fingerprints[..(min_prefix - 1).min(fingerprints.len())] {
        field(&mut hash, fp.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn last_window(fingerprints: &[String]) -> Vec<String> {
    fingerprints[fingerprints.len().saturating_sub(PROBE_WINDOW)..].to_vec()
}

/// Go `rollingPrefixKeys`: `n:hex` where each hash chains the previous one.
#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn rolling_prefix_keys(fingerprints: &[String]) -> Vec<String> {
    let mut previous = [0u8; 32];
    fingerprints
        .iter()
        .enumerate()
        .map(|(i, fp)| {
            let mut hash = Sha256::new();
            hash.update(previous);
            hash.update(b"\0");
            hash.update(fp.as_bytes());
            previous = hash.finalize().into();
            let hex: String = previous.iter().map(|b| format!("{b:02x}")).collect();
            format!("{}:{hex}", i + 1)
        })
        .collect()
}

#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn sequence_key(fingerprints: &[String]) -> String {
    rolling_prefix_keys(fingerprints).pop().unwrap_or_default()
}

#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn session_id(namespace: &str, first_prefix: &str) -> String {
    let seed = format!("cli-proxy-api:lcp-session:v1\0{namespace}\0{first_prefix}");
    format!("lcp:v1:{}", sha_hex(seed.as_bytes()))
}

#[allow(dead_code, reason = "read by the matcher, which track S adds (slice-2-plan §2.1)")]
pub(crate) fn compaction_session_id(namespace: &str, parent: &str, sequence: &str) -> String {
    let seed = format!("cli-proxy-api:lcp-compaction-session:v1\0{namespace}\0{parent}\0{sequence}");
    format!("lcp:v1:{}", sha_hex(seed.as_bytes()))
}

/// What a request without an explicit session brings to selection (Go `pickLCP`'s
/// inputs): its caller scope and prepared turns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    caller_scope: String,
    prepared: Prepared,
}

impl Request {
    /// The contract ck-provider's `lcp_request` builds (old `Request::new` after its checks).
    /// `None` when Go skips the matcher: no caller scope (an anonymous caller) or no usable
    /// turns. New: the old constructor extracted the turns itself, which is ck-provider's.
    pub fn from_parts(caller_scope: String, prepared: Prepared) -> Option<Self> {
        (!caller_scope.is_empty() && prepared.usable()).then_some(Self { caller_scope, prepared })
    }

    /// Go `lcpAffinityNamespace`. With session affinity on, Go always selects through
    /// the mixed-provider picker, so the provider is `mixed`.
    pub fn namespace(&self, model: &str) -> String {
        format!("lcp:v1::mixed::{}::{}", canonical_model(model), self.caller_scope)
    }

    pub fn prepared(&self) -> &Prepared {
        &self.prepared
    }
}

// Source: prep-cook/cooker 546ca49d crates/ck-server/src/scheduling/lcp.rs (Match, Limits,
// Matcher and helpers :850-1741, unchanged).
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

    /// Group IDs (creation order) whose group satisfies `keep`.
    fn ordered_ids(&self, keep: impl Fn(&Group) -> bool) -> Vec<u64> {
        let mut ids: Vec<u64> = self.groups.iter().filter(|(_, g)| keep(g)).map(|(id, _)| *id).collect();
        ids.sort_unstable();
        ids
    }

    /// Go `prepareLocked`: an expiry sweep every 128 operations.
    fn tick(&mut self, now: Instant) {
        self.operations += 1;
        if self.operations.is_multiple_of(128) {
            let expired = self.ordered_ids(|g| now >= g.expires);
            expired.into_iter().for_each(|id| {
                self.remove_group(id);
            });
        }
    }

    fn next_access(&mut self) -> u64 {
        self.access += 1;
        self.access
    }

    fn move_to_back(&mut self, id: u64) {
        let seq = self.next_lru;
        self.next_lru += 1;
        if let Some(group) = self.groups.get_mut(&id) {
            self.lru.remove(&group.lru);
            group.lru = seq;
            self.lru.insert(seq, id);
        }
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

    fn new_id(&mut self) -> u64 {
        self.next_group += 1;
        self.next_group
    }

    /// Go `addGroupLocked`: indexes the group, then evicts least recently used groups
    /// past the bounds. Returns the group's access generation.
    fn add_group(&mut self, id: u64, mut group: Group) -> u64 {
        if group.prefix_keys.is_empty() {
            group.prefix_keys = rolling_prefix_keys(&group.fingerprints);
        }
        let ns = self.namespaces.entry(group.namespace.clone()).or_default();
        ns.groups.insert(group.key.clone(), id);
        for prefix in &group.prefix_keys {
            ns.prefixes
                .entry(prefix.clone())
                .or_default()
                .insert(group.key.clone(), id);
        }
        if let Some(tail) = tail_key(group.tail_window()) {
            ns.tails.entry(tail).or_default().insert(id);
        }
        group.last_access = self.next_access();
        group.lru = self.next_lru;
        self.lru.insert(self.next_lru, id);
        self.next_lru += 1;
        self.group_count += 1;
        self.prefix_count += group.prefix_keys.len();
        let access = group.last_access;
        self.groups.insert(id, group);
        while self.group_count > self.limits.max_groups || self.prefix_count > self.limits.max_prefixes {
            let Some((_, &oldest)) = self.lru.first_key_value() else {
                break;
            };
            self.remove_group(oldest);
        }
        access
    }

    /// Go `removeGroupLocked`.
    fn remove_group(&mut self, id: u64) -> Option<Group> {
        let group = self.groups.remove(&id)?;
        if let Some(ns) = self.namespaces.get_mut(&group.namespace) {
            if ns.groups.get(&group.key) == Some(&id) {
                ns.groups.remove(&group.key);
            }
            for prefix in &group.prefix_keys {
                if let Some(bucket) = ns.prefixes.get_mut(prefix) {
                    bucket.remove(&group.key);
                    if bucket.is_empty() {
                        ns.prefixes.remove(prefix);
                    }
                }
            }
            if let Some(tail) = tail_key(group.tail_window())
                && let Some(bucket) = ns.tails.get_mut(&tail)
            {
                bucket.remove(&id);
                if bucket.is_empty() {
                    ns.tails.remove(&tail);
                }
            }
            if ns.groups.is_empty() {
                self.namespaces.remove(&group.namespace);
            }
        }
        self.lru.remove(&group.lru);
        self.group_count = self.group_count.saturating_sub(1);
        self.prefix_count = self.prefix_count.saturating_sub(group.prefix_keys.len());
        Some(group)
    }

    /// Go `matchCompactionLocked`: the one lineage leaf whose tail the request's tail
    /// continues after its history was summarized or truncated.
    #[allow(clippy::too_many_arguments)]
    fn match_compaction(
        &mut self,
        namespace: &str,
        fingerprints: &[String],
        tails: &[String],
        environment: &str,
        min_prefix: usize,
        best_len: usize,
        now: Instant,
        refresh: bool,
    ) -> Option<Match> {
        let owned;
        let candidate_tail = if tails.is_empty() {
            owned = last_window(fingerprints);
            &owned[..]
        } else {
            tails
        };
        let n = candidate_tail.len();
        if n < MIN_COMPACTION_OVERLAP {
            return None;
        }
        let mut candidates: Vec<u64> = Vec::new();
        let mut best_overlap = 0;
        let mut overflow = false;
        for end in (MIN_COMPACTION_OVERLAP - 1..n).rev() {
            let key = format!("{}\0{}", candidate_tail[end - 1], candidate_tail[end]);
            let ns = self.namespaces.get_mut(namespace)?;
            let Some(bucket) = ns.tails.get_mut(&key) else { continue };
            // Lazily prune expired groups from the bucket.
            let groups = &self.groups;
            bucket.retain(|id| groups.get(id).is_some_and(|g| now < g.expires));
            if bucket.is_empty() {
                ns.tails.remove(&key);
                continue;
            }
            if bucket.len() > MAX_TAILS_PER_KEY {
                overflow = true;
                continue;
            }
            for id in bucket.iter() {
                let group = &groups[id];
                if group.environment != environment {
                    continue;
                }
                let parent_tail = group.tail_window();
                let t_len = parent_tail.len();
                if t_len < MIN_COMPACTION_OVERLAP {
                    continue;
                }
                let overlap = overlap(candidate_tail, parent_tail, end, t_len - 1);
                if overlap >= MIN_COMPACTION_OVERLAP
                    && is_compaction_overlap(
                        fingerprints.len(),
                        n,
                        end,
                        group.fingerprints.len(),
                        t_len,
                        t_len - 1,
                        overlap,
                        min_prefix,
                        best_len,
                    )
                {
                    if overlap > best_overlap {
                        best_overlap = overlap;
                        candidates = vec![*id];
                    } else if overlap == best_overlap && !candidates.iter().any(|c| groups[c].session == group.session)
                    {
                        candidates.push(*id);
                    }
                }
            }
        }
        if overflow || candidates.is_empty() {
            return None;
        }
        let leaves: Vec<u64> = candidates
            .iter()
            .copied()
            .filter(|c1| {
                let s1 = &self.groups[c1].session;
                !candidates.iter().any(|c2| {
                    let s2 = &self.groups[c2].session;
                    s1 != s2 && self.is_ancestor(namespace, s1, s2)
                })
            })
            .collect();
        // Several unrelated lineages with the same overlap are ambiguous.
        let [id] = leaves[..] else { return None };
        let access = self.match_access(id, now, refresh);
        let group = &self.groups[&id];
        let (auth, parent) = (group.auth.clone(), group.session.clone());
        Some(Match {
            auth,
            session: compaction_session_id(namespace, &parent, &sequence_key(fingerprints)),
            parent,
            prefix_length: best_overlap,
            fork: false,
            compaction: true,
            node_kind: "compaction".into(),
            access,
            group: id,
        })
    }

    /// Go `isAncestorSession`: walks parent links (at most 32) from `descendant`.
    fn is_ancestor(&self, namespace: &str, ancestor: &str, descendant: &str) -> bool {
        let Some(ns) = self.namespaces.get(namespace) else {
            return false;
        };
        if ancestor.is_empty() || descendant.is_empty() || ancestor == descendant {
            return false;
        }
        let mut ids: Vec<u64> = ns.groups.values().copied().collect();
        ids.sort_unstable();
        let mut current = descendant.to_owned();
        for _ in 0..32 {
            let parent = ids
                .iter()
                .filter_map(|id| self.groups.get(id))
                .find(|g| g.session == current && !g.parent.is_empty())
                .map(|g| g.parent.clone());
            let Some(parent) = parent else { return false };
            if parent == ancestor {
                return true;
            }
            current = parent;
        }
        false
    }
}

/// Go `calculateOverlap`: the common run ending at both positions, at most 32.
fn overlap(candidate: &[String], parent: &[String], candidate_end: usize, parent_end: usize) -> usize {
    let mut overlap = 0;
    while overlap < PROBE_WINDOW
        && candidate_end >= overlap
        && parent_end >= overlap
        && candidate[candidate_end - overlap] == parent[parent_end - overlap]
    {
        overlap += 1;
    }
    overlap
}

/// Go `isCompactionOverlap`, in Go's signed arithmetic.
#[allow(clippy::too_many_arguments)]
fn is_compaction_overlap(
    full_candidate: usize,
    candidate_tail: usize,
    candidate_end: usize,
    full_parent: usize,
    parent_tail: usize,
    parent_end: usize,
    overlap: usize,
    min_prefix: usize,
    best_len: usize,
) -> bool {
    let [
        full_candidate,
        candidate_tail,
        candidate_end,
        full_parent,
        parent_tail,
        parent_end,
        overlap,
        min_prefix,
        best_len,
    ] = [
        full_candidate,
        candidate_tail,
        candidate_end,
        full_parent,
        parent_tail,
        parent_end,
        overlap,
        min_prefix,
        best_len,
    ]
    .map(|v| v as i64);
    let candidate_start_in_tail = candidate_end - overlap + 1;
    let parent_start = full_parent - 1 - (parent_tail - 1 - parent_end) - overlap + 1;
    let allowed_start = min_prefix.max(best_len + 1);
    if candidate_start_in_tail > 0 {
        let candidate_start = full_candidate - 1 - (candidate_tail - 1 - candidate_end) - overlap + 1;
        if candidate_start > allowed_start {
            return false;
        }
    }
    // History was reduced: early candidate turns were summarized, or early parent turns
    // were truncated away.
    candidate_end - overlap + 1 > 0 || parent_start > 0
}

mod matching;

#[cfg(test)]
#[path = "lcp_tests.rs"]
mod tests;
