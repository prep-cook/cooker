//! Claude tool ids.

use super::*;

// ---------------------------------------------------------------------------------------
// Tool IDs (util/claude_tool_id.go)

/// Replaces every rune outside `[a-zA-Z0-9_-]` (each invalid byte counts as one) with `_`.
fn sanitize(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        let (c, n) = gj::decode_rune(&s[i..]);
        match c {
            Some(c) if c.is_ascii_alphanumeric() || c == '_' || c == '-' => out.push(c as u8),
            _ => out.push(b'_'),
        }
        i += n;
    }
    out
}

static TOOL_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn sanitize_claude_tool_id(id: &[u8]) -> Vec<u8> {
    let s = sanitize(id);
    if s.is_empty() {
        let n = TOOL_ID_COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        return format!("toolu_{}_{n}", now_nanos()).into_bytes();
    }
    s
}
