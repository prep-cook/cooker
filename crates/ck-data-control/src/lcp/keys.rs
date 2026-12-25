//! Fingerprint and session keys, and the request that carries the prepared turns.

use super::*;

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
