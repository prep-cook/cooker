//! Fingerprint and session keys, and the request that carries the prepared turns.

use std::fmt::Arguments;
use std::io::Write as _;

use super::*;

/// A SHA-256 digest: of a turn, of an environment, or one link of the prefix chain.
pub type Fingerprint = [u8; 32];

pub fn sha_hex(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

/// A digest in lowercase hex, the form that later hashes and session identities take in.
pub fn hex_digest(digest: &Fingerprint) -> [u8; 64] {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    std::array::from_fn(|i| {
        let byte = digest[i / 2];
        DIGITS[usize::from(if i.is_multiple_of(2) { byte >> 4 } else { byte & 0x0f })]
    })
}

/// Go `writeFingerprintField`.
pub fn field(hash: &mut Sha256, value: &[u8]) {
    write!(hash, "{}:", value.len()).expect("hashing cannot fail");
    hash.update(value);
    hash.update(b"\0");
}

/// Go `PrepareExt`: what a request contributes to matching.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prepared {
    /// One per turn, at most 4096.
    pub fingerprints: Vec<Fingerprint>,
    /// The first prefix that includes a non-system turn (0: none).
    pub min_prefix: usize,
    /// The fingerprints of the last 32 turns.
    pub tails: Vec<Fingerprint>,
    /// Go `EnvironmentDigest` over the system turns; `None` without one.
    pub environment: Option<Fingerprint>,
}

impl Prepared {
    /// Go's guard before matching or binding.
    pub fn usable(&self) -> bool {
        !self.fingerprints.is_empty() && self.min_prefix > 0 && self.min_prefix <= self.fingerprints.len()
    }
}

/// Go `fallbackEnvironmentDigest` and `environmentDigest`: the leading system-turn
/// fingerprints.
pub(crate) fn fallback_environment(fingerprints: &[Fingerprint], min_prefix: usize) -> Option<Fingerprint> {
    if min_prefix <= 1 || fingerprints.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    for fp in &fingerprints[..(min_prefix - 1).min(fingerprints.len())] {
        field(&mut hash, &hex_digest(fp));
    }
    Some(hash.finalize().into())
}

pub(crate) fn last_window(fingerprints: &[Fingerprint]) -> Vec<Fingerprint> {
    fingerprints[fingerprints.len().saturating_sub(PROBE_WINDOW)..].to_vec()
}

/// The key of one prefix of a trajectory: how many turns it spans and the hash chain over
/// them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub(crate) struct PrefixKey {
    pub(crate) turns: usize,
    pub(crate) hash: Fingerprint,
}

/// Go `rollingPrefixKeys`: each hash chains the previous one with the next turn.
fn chain(fingerprints: &[Fingerprint]) -> impl Iterator<Item = PrefixKey> {
    let mut previous = [0u8; 32];
    fingerprints.iter().enumerate().map(move |(i, fp)| {
        let mut hash = Sha256::new();
        hash.update(previous);
        hash.update(b"\0");
        hash.update(hex_digest(fp));
        previous = hash.finalize().into();
        PrefixKey {
            turns: i + 1,
            hash: previous,
        }
    })
}

/// The key of every prefix, shortest first.
pub(crate) fn rolling_prefix_keys(fingerprints: &[Fingerprint]) -> Vec<PrefixKey> {
    chain(fingerprints).collect()
}

/// The key of the whole sequence.
pub(crate) fn sequence_key(fingerprints: &[Fingerprint]) -> PrefixKey {
    chain(fingerprints).last().unwrap_or_default()
}

/// A session identity: the SHA-256 of `seed` followed by `key` written as `turns:hex`.
fn identity(seed: Arguments<'_>, key: PrefixKey) -> String {
    let mut hash = Sha256::new();
    write!(hash, "{seed}{}:", key.turns).expect("hashing cannot fail");
    hash.update(hex_digest(&key.hash));
    format!("lcp:v1:{:x}", hash.finalize())
}

pub(crate) fn session_id(namespace: &str, first_prefix: PrefixKey) -> String {
    identity(
        format_args!("cli-proxy-api:lcp-session:v1\0{namespace}\0"),
        first_prefix,
    )
}

pub(crate) fn compaction_session_id(namespace: &str, parent: &str, sequence: PrefixKey) -> String {
    identity(
        format_args!("cli-proxy-api:lcp-compaction-session:v1\0{namespace}\0{parent}\0"),
        sequence,
    )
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
