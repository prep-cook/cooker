//! Go's Merkle longest-common-prefix session matcher (sdk/cliproxy/session/lcp.go).
//!
//! Requests without an explicit session are reduced to protocol-independent canonical
//! turns, each turn to a bounded fingerprint, and the fingerprints to rolling Merkle
//! prefix keys. The matcher remembers which credential served each sequence, so a
//! conversation that grows, forks or is compacted keeps its credential and a stable
//! `lcp:v1:` session identity.
//!
//! Values are Go byte strings (`Vec<u8>`): fingerprints hash bytes, and samples cut
//! large values at byte offsets as Go does.

//!
//! This module extracts turns from protocol payloads
//! and builds the matcher's contract ([`Prepared`], [`Request`]), which ck-data-control's
//! `lcp` module owns with the matcher and the hash helpers [`sha_hex`] and [`field`].

use std::borrow::Cow;
use std::io::Write as _;
use std::sync::LazyLock;

use ck_data_control::lcp::{Fingerprint, MAX_TURNS, PROBE_WINDOW, Prepared, Request, field, hex_digest, sha_hex};
use sha2::{Digest, Sha256};

use crate::gostr::{GoStr, lower_bytes, trim_space};
use crate::json::{self, GoValue, Kind, Res};

mod turns;
use turns::*;

const TURN_VERSION: &str = "cpa-session-turn-v1";
const LARGE_PART: usize = 16 * 1024;
const SPARSE_BYTES: usize = 12 * 1024;
const MAX_PARTS: usize = 256;
// ponytail: requests nested deeper than this skip the matcher (see `Request::new`); far
// beyond any conversation. Iterative extraction would lift the ceiling.
const MAX_NESTING: usize = 128;

// Go RE2: `\d`, `\b` and `\s` are ASCII (`\s` is `[\t\n\f\r ]`, without `\v`); `(?i)`
// folds Unicode (the `k` of `think` also matches U+212A); `.` with `s` matches any rune,
// invalid bytes included.
static ISO8601: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?-u)\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?\b")
        .unwrap()
});
static UUID: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(
        r"(?-u)\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-5][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}\b",
    )
    .unwrap()
});
static THINK: LazyLock<regex::bytes::Regex> = LazyLock::new(|| {
    regex::bytes::Regex::new(r"(?i)[\t\n\x0C\r ]*<(?:think|thinking)>(?s-u:.)*?</(?:think|thinking)>[\t\n\x0C\r ]*")
        .unwrap()
});

/// Go `CanonicalPart`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Part {
    pub kind: String,
    pub mime: String,
    pub value: Vec<u8>,
    pub digest: String,
    pub original_size: i64,
    pub sampled: bool,
}

/// Go `CanonicalTurn`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Turn {
    pub role: String,
    pub parts: Vec<Part>,
}

/// Go `FastTurnFingerprint`.
pub fn fingerprint(turn: &Turn) -> Fingerprint {
    let turn = normalize_turn(turn);
    let mut hash = Sha256::new();
    field(&mut hash, TURN_VERSION.as_bytes());
    field(&mut hash, turn.role.as_bytes());
    for part in &turn.parts {
        field(&mut hash, part.kind.as_bytes());
        field(&mut hash, part.mime.as_bytes());
        let mut size = [0u8; 20];
        let mut rest = &mut size[..];
        write!(rest, "{}", part.original_size).expect("an i64 prints in at most 20 bytes");
        let unused = rest.len();
        field(&mut hash, &size[..20 - unused]);
        // A sampled system part's digest covers unmasked timestamps; the masked sample
        // stands in for it.
        if turn.role != "system" || !part.sampled {
            field(&mut hash, part.digest.as_bytes());
        }
        let large = part.original_size > LARGE_PART as i64 || part.value.len() > LARGE_PART;
        if !part.sampled && large {
            field(&mut hash, &sparse_sample(&part.value, SPARSE_BYTES));
        } else {
            field(&mut hash, &part.value);
        }
    }
    hash.finalize().into()
}

/// Go `ExtractCanonicalTurns`: `format` is the Go translator format name; empty infers
/// it from the payload.
pub fn extract(format: &str, payload: &[u8]) -> Vec<Turn> {
    if payload.is_empty() {
        return Vec::new();
    }
    let root = json::parse(payload);
    if !root.exists() {
        return Vec::new();
    }
    let format = match format.trim() {
        "" => infer_format(&root),
        f => f,
    };
    let is = |name: &str| format.go_eq_fold(name);
    let mut turns = Vec::new();
    if is("claude") {
        messages_turns(&mut turns, &root, true);
    } else if is("gemini") || is("antigravity") {
        gemini_turns(&mut turns, &root);
    } else if is("interactions") {
        interaction_turns(&mut turns, &root);
    } else if is("openai-response") || is("codex") {
        responses_turns(&mut turns, &root);
    } else {
        messages_turns(&mut turns, &root, false);
    }
    turns
        .iter()
        .map(normalize_turn)
        .filter(|t| !t.role.is_empty() && !t.parts.is_empty())
        .take(MAX_TURNS)
        .collect()
}

/// gjson `Result.String()`, trimmed and lowercased as Go's `strings.ToLower(strings.TrimSpace(..))`.
fn lower_trim(value: &Res<'_>) -> String {
    lower_bytes(trim_space(&value.bytes()))
}

fn is_reasoning(value: &Res<'_>) -> bool {
    if value.kind != Kind::Json || value.is_array() {
        return false;
    }
    let typ = lower_trim(&value.get("type"));
    if matches!(typ.as_str(), "thinking" | "reasoning" | "thought") || typ.contains("reasoning") {
        return true;
    }
    value.get("thought").kind == Kind::True
}

fn gemini_tool_kind(value: &Res<'_>) -> Option<&'static str> {
    if value.get("functionCall").exists() || value.get("function_call").exists() {
        return Some("tool:function_call");
    }
    if value.get("functionResponse").exists() || value.get("function_response").exists() {
        return Some("tool:function_response");
    }
    None
}

/// Go `canonicalRole`.
fn canonical_role(role: &[u8]) -> String {
    let role = lower_bytes(trim_space(role));
    match role.as_str() {
        "developer" => "system".into(),
        "model" | "ai" => "assistant".into(),
        "function" => "tool".into(),
        _ => role,
    }
}

/// Go `normalizeCanonicalTurn`.
fn normalize_turn(turn: &Turn) -> Turn {
    let role = canonical_role(turn.role.as_bytes());
    let mut parts = Vec::with_capacity(turn.parts.len());
    for part in &turn.parts {
        if part.value.is_empty() {
            continue;
        }
        let kind = lower_bytes(trim_space(part.kind.as_bytes()));
        let text = kind == "text";
        let value = if text && (role == "system" || !part.sampled) {
            normalize_text(&part.value, role == "system")
        } else {
            part.value.clone()
        };
        if value.is_empty() {
            continue;
        }
        let original_size = if text && !part.sampled {
            value.len() as i64
        } else if part.original_size <= 0 {
            part.value.len() as i64
        } else {
            part.original_size
        };
        parts.push(Part {
            kind,
            mime: lower_bytes(trim_space(part.mime.as_bytes())),
            value,
            digest: part.digest.clone(),
            original_size,
            sampled: part.sampled,
        });
    }
    let mut parts = limit_parts(Vec::new(), parts);
    // Parallel tool calls in any order fingerprint the same.
    let tool_indexes: Vec<usize> = parts
        .iter()
        .enumerate()
        .filter(|(_, p)| p.kind.starts_with("tool:") || p.kind.contains("function_call"))
        .map(|(i, _)| i)
        .collect();
    if tool_indexes.len() > 1 {
        let mut tools: Vec<Part> = tool_indexes.iter().map(|&i| parts[i].clone()).collect();
        tools.sort_by(|a, b| a.value.cmp(&b.value).then_with(|| a.digest.cmp(&b.digest)));
        for (i, tool) in tool_indexes.into_iter().zip(tools) {
            parts[i] = tool;
        }
    }
    Turn { role, parts }
}

/// Go `normalizeText`: newlines unified, think blocks dropped, system timestamps and
/// UUIDs masked, then trimmed.
fn normalize_text(value: &[u8], mask_system_dynamics: bool) -> Vec<u8> {
    let mut value = Cow::Borrowed(value);
    if value.contains(&b'\r') {
        let mut out = Vec::with_capacity(value.len());
        let mut i = 0;
        while i < value.len() {
            if value[i] == b'\r' {
                out.push(b'\n');
                if value.get(i + 1) == Some(&b'\n') {
                    i += 1;
                }
            } else {
                out.push(value[i]);
            }
            i += 1;
        }
        value = Cow::Owned(out);
    }
    let value = THINK.replace_all(&value, regex::bytes::NoExpand(b" "));
    if !mask_system_dynamics {
        return trim_space(&value).to_vec();
    }
    let value = ISO8601.replace_all(&value, regex::bytes::NoExpand(b"<timestamp>"));
    trim_space(&UUID.replace_all(&value, regex::bytes::NoExpand(b"<uuid>"))).to_vec()
}

/// Go `sparseSample`: head, middle and tail thirds of `limit` bytes.
fn sparse_sample(value: &[u8], limit: usize) -> Vec<u8> {
    if value.len() <= limit {
        return value.to_vec();
    }
    let head = limit / 3;
    let middle = limit / 3;
    let tail = limit - head - middle;
    let middle_start = (value.len() - middle) / 2;
    let mut out = Vec::with_capacity(limit);
    out.extend_from_slice(&value[..head]);
    out.extend_from_slice(&value[middle_start..middle_start + middle]);
    out.extend_from_slice(&value[value.len() - tail..]);
    out
}

/// Go `PrepareExt`: what a request contributes to matching (old `Prepared::new`, a free
/// function now that [`Prepared`] belongs to ck-data-control).
pub fn prepare(turns: &[Turn]) -> Prepared {
    let kept = turns.len().min(MAX_TURNS);
    let fingerprints: Vec<Fingerprint> = turns[..kept].iter().map(fingerprint).collect();
    // A turn past the cap still counts in the tail window or as a system turn.
    let digest_of = |i: usize| fingerprints.get(i).copied().unwrap_or_else(|| fingerprint(&turns[i]));
    let tails = (turns.len().saturating_sub(PROBE_WINDOW)..turns.len())
        .map(digest_of)
        .collect();
    let environment = environment_digest(turns, digest_of);
    Prepared {
        fingerprints,
        min_prefix: turns
            .iter()
            .position(|t| canonical_role(t.role.as_bytes()) != "system")
            .map_or(0, |i| i + 1),
        tails,
        environment,
    }
}

/// Go `EnvironmentDigest`: every system turn's fingerprint, none without a system turn.
fn environment_digest(turns: &[Turn], digest_of: impl Fn(usize) -> Fingerprint) -> Option<Fingerprint> {
    let mut hash = Sha256::new();
    let mut any = false;
    for (i, turn) in turns.iter().enumerate() {
        if canonical_role(turn.role.as_bytes()) == "system" {
            any = true;
            field(&mut hash, &hex_digest(&digest_of(i)));
        }
    }
    any.then(|| hash.finalize().into())
}

/// What a request without an explicit session brings to selection (old `Request::new`).
/// `None` when Go skips the matcher: an anonymous caller (no caller scope) or no
/// usable turns (empty, or system turns only). Also `None` for a body nested deeper
/// than [`MAX_NESTING`], which Go walks on its growable stack: extraction recurses
/// once per level, and a native stack would overflow and abort the server.
pub fn lcp_request(format: &str, body: &[u8], caller: &str) -> Option<Request> {
    let caller_scope = crate::session::caller_scope(caller);
    if caller_scope.is_empty() || nests_deeper(body, MAX_NESTING) {
        return None;
    }
    Request::from_parts(caller_scope, prepare(&extract(format, body)))
}

/// Whether `body` has more than `limit` arrays and objects open at once (brackets
/// inside strings do not count).
fn nests_deeper(body: &[u8], limit: usize) -> bool {
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for &c in body {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > limit {
                    return true;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

#[cfg(test)]
#[path = "lcp_tests.rs"]
mod tests;
