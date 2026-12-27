//! Session identity (sdk/cliproxy/session/info.go and identity.go, plus the affinity
//! fallbacks in sdk/cliproxy/auth/selector.go).
//!
//! [`extract_session_info`] resolves the explicit identity a client sent (Claude Code,
//! Codex, Antigravity, OpenCode, pi, task, conversation and thread headers, then body
//! fields) with its parent, fork and subagent relationships. [`session_ids`] adds Go's
//! fallbacks for affinity: the execution session, the context-derived identity
//! ([`derive_id`]) and the first-messages hash.
//!
//! The server sets [`crate::types::Attempt::session`] to [`extract_session_id`]'s result, so
//! executors read Go's `ExtractSessionID` from there. A value `derived:<id>` carries
//! Go's `derived_session_id` metadata `<id>`.
//!
//! With session affinity on, a request from an authenticated caller without an
//! explicit session is bound by its conversation prefix first (Go's Merkle LCP
//! matcher, ported in ck-data-control's `lcp` module); these fallbacks apply when that
//! matcher has nothing to work with.

use crate::gostr::GoStr;
use std::collections::BTreeMap;

use crate::format::Format;
use http::HeaderMap;
use sha2::{Digest, Sha256};

use crate::json::{self, GoValue, Kind, Res};

pub mod lcp;
mod resolve;

pub use resolve::{Session, resolve};

mod body;
use body::*;
mod families;
use families::*;
mod extract;
pub use extract::extract_session_info;
mod explicit;
use explicit::*;
pub use explicit::{
    Meta, cpa_session_id, explicit_session_ids, extract_session_id, has_explicit_session, is_subagent_session,
    session_ids,
};
mod transcript;
use transcript::*;
mod hash;
use hash::*;
pub use hash::{derive_id, derived_id};

/// Go `SessionInfo`, minus the fields only Home and LCP fill.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub parent_session_id: String,
    pub agent_name: String,
    pub client_type: &'static str,
    pub is_fork: bool,
    pub is_subagent: bool,
    /// Where the session came from, for the usage record (not in Go): `header` (a
    /// client session header), `metadata` (a session in Claude `metadata.user_id`),
    /// `user_id` (a plain `metadata.user_id`, which names a user rather than one
    /// conversation), `body` (another body field) or `execution` (the execution
    /// session).
    pub source: &'static str,
}

/// Go `NormalizeExplicitID`: printable, trimmed, at most 256 bytes.
pub fn normalize_explicit_id(raw: &str) -> String {
    if raw.chars().any(char::is_control) {
        return String::new();
    }
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 256 {
        return String::new();
    }
    raw.to_owned()
}

/// Go `BoundSessionIdentity`: identifiers over 256 bytes become a 190-byte UTF-8 safe
/// prefix, `#`, and the SHA-256 of the whole identifier.
pub fn bound_session_identity(id: &str) -> String {
    if id.len() <= 256 {
        return id.to_owned();
    }
    let hash = hex(&Sha256::digest(id.as_bytes()));
    let mut end = (255 - 1 - hash.len()).min(id.len());
    while !id.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}#{hash}", &id[..end])
}

/// Go `knownSessionPrefixes` (sdk/cliproxy/session/identity.go), stripped iteratively.
const KNOWN_SESSION_PREFIXES: [&str; 20] = [
    "lcp:v1:",
    "lcp:",
    "ctx:v1:",
    "ctx:",
    "codex:",
    "claude:",
    "header:",
    "session:",
    "affinity:",
    "slot:",
    "task:",
    "conv:",
    "thread:",
    "clientreq:",
    "geminicache:",
    "pck:",
    "user:",
    "execution:",
    "agy:",
    "derived:",
];

fn is_canonical_uuid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

/// Go `NormalizeToCanonicalUUID`: a lowercase UUID as is (after stripping known
/// session prefixes, or after one generic `prefix:`), otherwise an RFC 9562 UUIDv8
/// projected from SHA-256. Empty when nothing identifying remains.
pub fn normalize_to_canonical_uuid(raw: &str) -> String {
    let mut clean = raw.trim();
    if clean.is_empty() {
        return String::new();
    }
    if is_canonical_uuid(clean) {
        return clean.to_ascii_lowercase();
    }
    while let Some(rest) = KNOWN_SESSION_PREFIXES.iter().find_map(|p| clean.strip_prefix(p)) {
        clean = rest.trim();
    }
    if clean.is_empty() {
        return String::new();
    }
    if is_canonical_uuid(clean) {
        return clean.to_ascii_lowercase();
    }
    if let Some(idx) = clean.find(':').filter(|i| *i > 0) {
        let candidate = clean[idx + 1..].trim();
        if is_canonical_uuid(candidate) {
            return candidate.to_ascii_lowercase();
        }
    }
    let mut hasher = Sha256::new();
    hasher.update(b"cpa:canonical-uuid:v1\0");
    hasher.update(clean.as_bytes());
    let mut u: [u8; 16] = hasher.finalize()[..16].try_into().expect("16 bytes");
    u[6] = (u[6] & 0x0f) | 0x80;
    u[8] = (u[8] & 0x3f) | 0x80;
    let h = hex(&u);
    format!("{}-{}-{}-{}-{}", &h[..8], &h[8..12], &h[12..16], &h[16..20], &h[20..])
}

/// Go `CallerScope`: an irreversible namespace for a downstream client key.
pub fn caller_scope(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"cli-proxy-api:caller-scope:v1\0");
    hasher.update(value.as_bytes());
    hex(&hasher.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::cpa_session_id;

    /// Go `ensureCanonicalSessionMetadata` + `syncMetadataSessionToContext`: every
    /// `ExtractSessionID` result reaches `$CPA-SESSION-ID`, the first-messages hash included,
    /// bounded like `BoundSessionIdentity`.
    #[test]
    fn cpa_session_id_is_the_bound_canonical_session() {
        assert_eq!(cpa_session_id(Some("claude:s1")).as_deref(), Some("claude:s1"));
        assert_eq!(
            cpa_session_id(Some("execution:ws-1")).as_deref(),
            Some("execution:ws-1")
        );
        assert_eq!(
            cpa_session_id(Some("derived:ctx:v1:ab")).as_deref(),
            Some("derived:ctx:v1:ab")
        );
        assert_eq!(
            cpa_session_id(Some("msg:2f68951593d97234")).as_deref(),
            Some("msg:2f68951593d97234")
        );
        assert_eq!(cpa_session_id(Some("  ")), None);
        let long = format!("header:{}", "x".repeat(300));
        let bounded = cpa_session_id(Some(&long)).unwrap();
        assert_eq!(bounded.len(), 255);
        assert_eq!(bounded, super::bound_session_identity(&long));
        assert_eq!(cpa_session_id(None), None);
    }

    /// Allocations on this thread (see [`crate::alloc_count`]).
    fn allocated(f: impl FnOnce()) -> usize {
        let before = crate::alloc_count::bytes();
        f();
        crate::alloc_count::bytes() - before
    }

    /// The index borrows raw slices and decodes on lookup, so a large escaped `system`
    /// string and many top-level keys session extraction never asks for cost no memory:
    /// building the index and the extractors' lookups allocate exactly what they do on a
    /// body with only the queried keys. The previous index decoded every member (the
    /// escaped string included) and stored each key.
    #[test]
    fn body_index_allocates_nothing_for_unrelated_keys() {
        use crate::json;
        let small = r#"{"metadata":{"user_id":"u1"},"model":"m"}"#.to_owned();
        let mut big = String::from(r#"{"metadata":{"user_id":"u1"},"model":"m","system":""#);
        big.push_str(&r#"line \"quoted\" \u00e9\n"#.repeat(50_000));
        big.push('"');
        for i in 0..2_000 {
            big.push_str(&format!(r#","unrelated_{i}":{{"x":"\u0041{i}"}}"#));
        }
        big.push('}');
        assert!(json::valid(big.as_bytes()));
        let lookups = |payload: &str| {
            let body = super::Body::new(payload.as_bytes());
            assert!(body.index.is_some());
            assert_eq!(body.root("metadata.user_id"), "u1");
            assert_eq!(body.first(super::PARENT_PATHS), "");
            assert_eq!(body.first(&["conversation_id", "chat_id"]), "");
        };
        let (small_bytes, big_bytes) = (allocated(|| lookups(&small)), allocated(|| lookups(&big)));
        assert_eq!(big_bytes, small_bytes, "allocations independent of unrelated members");
    }

    /// The keys of the extractors' path lists are indexed, so none of them scans the body.
    #[test]
    fn every_extraction_path_is_indexed() {
        for path in super::PARENT_PATHS.iter().chain(super::FORK_PATHS) {
            let mut keys = path.split('.');
            let first = keys.next().unwrap();
            assert!(super::INDEXED_KEYS.contains(&first), "{path}");
            if matches!(first, "metadata" | "extra_body") {
                assert!(super::INDEXED_KEYS.contains(&keys.next().unwrap()), "{path}");
            }
        }
    }

    /// An escaped top-level key and a large history: hundreds of path lookups answer
    /// from the index, at the root and below `metadata` and `request`.
    #[test]
    fn an_escaped_key_keeps_the_index_of_a_large_body() {
        let history = vec![r#"{"role":"user","content":"hello"}"#; 100_000].join(",");
        let payload = format!(
            r#"{{"\u0078":1,"messages":[{history}],"metadata":{{"task\u005fid":"t1"}},"request":{{"metadata":{{}}}}}}"#
        );
        let body = super::Body::new(payload.as_bytes());
        assert!(body.index.is_some());
        assert_eq!(body.root("metadata.task_id"), "t1");
        assert_eq!(body.req("metadata.task_id"), "");
        let (format, headers) = (super::Format::OpenAI, super::HeaderMap::new());
        let resolved = super::resolve(format, &headers, payload.as_bytes(), None, "k");
        assert_eq!(resolved.id.as_deref(), Some("task:t1"));
    }

    /// `Body` answers lookups for absent top-level keys without scanning. gjson matches
    /// unescaped keys, so an escaped key must still be found, a key nested under another
    /// must not count as top-level, and an invalid body keeps gjson's own scan.
    #[test]
    fn body_key_shortcut_keeps_gjson_matches() {
        let id = |payload: &str| super::Body::new(payload.as_bytes()).first(&["conversation_id", "chat_id"]);
        assert_eq!(id(r#"{"messages":[],"conversation_id":"c1"}"#), "c1");
        assert_eq!(id(r#"{"messages":[],"conversation_\u0069d":"c2"}"#), "c2");
        assert_eq!(
            id(r#"{"messages":[{"conversation_id":"nested"}],"chat_id":"c3"}"#),
            "c3"
        );
        assert_eq!(id(r#"{"metadata":{"conversation_id":"m"}}"#), "");
        // Not valid JSON (a trailing comma): no index, gjson's scan still finds it.
        assert_eq!(id(r#"{"messages":[1,],"conversation_id":"c4"}"#), "c4");
        let nested = super::Body::new(br#"{"request":{"conversation_id":"r1"}}"#);
        assert!(nested.nested);
        assert_eq!(nested.first(&["conversation_id"]), "r1");
        let body = super::Body::new(br#"{"metadata":{"user_id":"u1"}}"#);
        assert_eq!(body.root("metadata.user_id"), "u1");
        assert!(body.index.is_some());
        // Every lookup agrees with a plain gjson lookup on the whole document, including
        // duplicate keys (gjson moves on to the next one when the first lacks the rest),
        // a string where an object was expected, and a key after a long `messages`.
        let long = format!(
            r#"{{"messages":[{{"content":"{}"}}],"metadata":{{"user_id":"u3"}}}}"#,
            "x".repeat(5000)
        );
        let payloads = [
            r#"{"metadata":{"a":1},"metadata":{"user_id":"u2"}}"#,
            r#"{"metadata":"{\"user_id\":\"s\"}","x":{"user_id":"no"}}"#,
            r#"{"metadata":{"user_id":{"x":1}},"prompt_cache_key":17,"thread_id":true}"#,
            r#"{"request":{"metadata":{"user_id":"r2"}},"contents":[]}"#,
            " {\n \"metadata\" :\t{ \"user_id\" : \"w\" } , \"thread_id\" : 5 , \"prompt_cache_key\" : null } ",
            long.as_str(),
        ];
        let paths = [
            "metadata",
            "metadata.user_id",
            "metadata.user_id.x",
            "prompt_cache_key",
            "thread_id",
            "request",
            "request.metadata.user_id",
            "contents",
            "missing",
            "metadata.missing",
        ];
        for payload in payloads {
            let body = super::Body::new(payload.as_bytes());
            assert!(body.index.is_some(), "{payload}");
            for path in paths {
                let (fast, slow) = (body.get(path), crate::json::get(payload.as_bytes(), path));
                assert_eq!(
                    (fast.exists(), fast.str()),
                    (slow.exists(), slow.str()),
                    "{path} in {payload}"
                );
            }
        }
    }
}
