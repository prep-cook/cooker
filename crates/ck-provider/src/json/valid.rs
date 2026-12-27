//! Validating a document as Go does.

/// Arrays and objects open at once in the deepest JSON a client or an upstream may send. The
/// ingress scanner and [`valid_nested`] refuse deeper text themselves; code that recurses per
/// level before either has read its input asks [`too_deep`] first.
pub const MAX_NESTING: usize = 128;

/// Whether `text` nests deeper than [`MAX_NESTING`]. Brackets in strings do not count, and
/// text that is not JSON gets an answer too.
pub fn too_deep(text: &[u8]) -> bool {
    let (mut depth, mut i) = (0usize, 0);
    while let Some(&c) = text.get(i) {
        i += 1;
        match c {
            b'"' => loop {
                let rest = text.get(i..).unwrap_or_default();
                let Some(at) = memchr::memchr2(b'"', b'\\', rest) else {
                    return false;
                };
                i += at + 1;
                if rest[at] == b'"' {
                    break;
                }
                // The escaped byte.
                i += 1;
            },
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_NESTING {
                    return true;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// Validate JSON at any depth: the check does not recurse. A string inside a request, such as
/// the arguments of a tool call, may nest deeper than the request itself.
pub fn valid(data: &[u8]) -> bool {
    valid_at_depth::<{ usize::MAX }>(data)
}

/// Validate JSON nested at most [`MAX_NESTING`] deep, for text that is walked recursively.
pub fn valid_nested(data: &[u8]) -> bool {
    valid_at_depth::<MAX_NESTING>(data)
}

/// Validate JSON with the standard 10,000-container nesting limit.
pub fn std_valid(data: &[u8]) -> bool {
    valid_at_depth::<10_000>(data)
}

/// The first index at or after `i` holding a byte a JSON string scan must look at (a
/// control character, `"` or `\\`), or `d.len()`: memchr2 finds the next `"` or `\\`,
/// then one vectorised pass looks for a control character before it.
fn skip_plain(d: &[u8], i: usize) -> usize {
    let rest = &d[i.min(d.len())..];
    let end = memchr::memchr2(b'"', b'\\', rest).unwrap_or(rest.len());
    let span = &rest[..end];
    // No early exit, so the check vectorises; the position is only needed on failure.
    if span.iter().fold(false, |any, &b| any | (b < b' ')) {
        return i + span.iter().position(|&b| b < b' ').unwrap_or(end);
    }
    i + end
}

fn valid_at_depth<const MAX_DEPTH: usize>(data: &[u8]) -> bool {
    any::<MAX_DEPTH>(data, 0).is_some_and(|end| data[end..].iter().all(|&c| ws(c)))
}

fn ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

fn skip_space(d: &[u8], mut i: usize) -> usize {
    while i < d.len() && ws(d[i]) {
        i += 1;
    }
    i
}

/// Keep shallow documents off the heap without recursing on deeply nested input.
fn any<const MAX_DEPTH: usize>(d: &[u8], mut i: usize) -> Option<usize> {
    let mut stack = [b'['; 32];
    let mut overflow = Vec::new();
    let mut depth = 0usize;
    'value: loop {
        i = skip_space(d, i);
        i = match *d.get(i)? {
            open @ (b'{' | b'[') => {
                if depth == MAX_DEPTH {
                    return None;
                }
                let object = open == b'{';
                let at = if object {
                    skip_to(d, i + 1, b"}\"")?
                } else {
                    skip_space(d, i + 1)
                };
                if *d.get(at)? == if object { b'}' } else { b']' } {
                    at + 1
                } else {
                    if let Some(slot) = stack.get_mut(depth) {
                        *slot = open;
                    } else {
                        overflow.push(open);
                    }
                    depth += 1;
                    i = if object { member_value(d, at)? } else { at };
                    continue 'value;
                }
            }
            b'"' => string(d, i + 1)?,
            b'-' | b'0'..=b'9' => number(d, i + 1)?,
            b't' => lit(d, i + 1, b"rue")?,
            b'f' => lit(d, i + 1, b"alse")?,
            b'n' => lit(d, i + 1, b"ull")?,
            _ => return None,
        };
        // A value ended at `i`: close every container it completes.
        while let Some(top) = depth.checked_sub(1) {
            let open = overflow.last().copied().unwrap_or_else(|| stack[top]);
            i = skip_to(d, i, if open == b'{' { b",}" } else { b",]" })?;
            if d[i] == b',' {
                i += 1;
                if open == b'{' {
                    i = member_value(d, skip_to(d, i, b"\"")?)?;
                }
                continue 'value;
            }
            i += 1;
            depth = top;
            if depth >= stack.len() {
                overflow.pop();
            }
        }
        return Some(i);
    }
}

fn member_value(d: &[u8], quote: usize) -> Option<usize> {
    let colon = skip_to(d, string(d, quote + 1)?, b":")?;
    Some(colon + 1)
}

fn lit(d: &[u8], i: usize, rest: &[u8]) -> Option<usize> {
    d.get(i..i + rest.len()).filter(|s| *s == rest).map(|_| i + rest.len())
}

fn skip_to(d: &[u8], mut i: usize, want: &[u8]) -> Option<usize> {
    while i < d.len() {
        if ws(d[i]) {
            i += 1;
        } else if want.contains(&d[i]) {
            return Some(i);
        } else {
            return None;
        }
    }
    None
}

fn string(d: &[u8], mut i: usize) -> Option<usize> {
    while i < d.len() {
        i = skip_plain(d, i);
        let Some(&c) = d.get(i) else { break };
        match c {
            c if c < b' ' => return None,
            b'\\' => {
                i += 1;
                match *d.get(i)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                    b'u' => {
                        for _ in 0..4 {
                            i += 1;
                            if !d.get(i)?.is_ascii_hexdigit() {
                                return None;
                            }
                        }
                    }
                    _ => return None,
                }
            }
            b'"' => return Some(i + 1),
            _ => {}
        }
        i += 1;
    }
    None
}

fn number(d: &[u8], i: usize) -> Option<usize> {
    let mut i = i - 1;
    if d[i] == b'-' {
        i += 1;
        if !d.get(i)?.is_ascii_digit() {
            return None;
        }
    }
    if d[i] == b'0' {
        i += 1;
    } else {
        while i < d.len() && d[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == d.len() {
        return Some(i);
    }
    if d[i] == b'.' {
        i += 1;
        if !d.get(i)?.is_ascii_digit() {
            return None;
        }
        while i < d.len() && d[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i == d.len() {
        return Some(i);
    }
    if d[i] == b'e' || d[i] == b'E' {
        i += 1;
        if matches!(d.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !d.get(i)?.is_ascii_digit() {
            return None;
        }
        while i < d.len() && d[i].is_ascii_digit() {
            i += 1;
        }
    }
    Some(i)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validation_keeps_container_types_across_the_stack_boundary() {
        let mixed = format!("{}0{}", "[{\"k\":".repeat(40), "}]".repeat(40));
        assert!(valid(mixed.as_bytes()));
        let wrong_close = mixed.replacen('}', "]", 1);
        assert!(!valid(wrong_close.as_bytes()));
    }

    #[test]
    fn std_valid_matches_go_grammar_and_depth() {
        for ok in ["{}", " [1, -0.5e+3, \"a\\u00e9\", true, null, {\"k\": []}] "] {
            assert!(std_valid(ok.as_bytes()), "{ok}");
        }
        for bad in [
            "",
            "{",
            "[1,]",
            "{\"a\"}",
            "01",
            "1.",
            "\"\u{1}\"",
            "nul",
            "[1] x",
            "{\"a\":1,}",
        ] {
            assert!(!std_valid(bad.as_bytes()), "{bad}");
        }
        assert!(std_valid(b"{\"a\":\"\xff\"}"), "string bytes are not checked for UTF-8");
        let deep = |n| format!("{}0{}", "[".repeat(n), "]".repeat(n));
        assert!(std_valid(deep(10_000).as_bytes()));
        assert!(!std_valid(deep(10_001).as_bytes()));
        for (text, ok) in [
            (deep(MAX_NESTING), true),
            (deep(MAX_NESTING + 1), false),
            (deep(1_000_000), false),
        ] {
            assert_eq!(valid_nested(text.as_bytes()), ok);
            assert!(valid(text.as_bytes()));
        }
        let empty_object = format!("{}{{}}{}", "[".repeat(10_000), "]".repeat(10_000));
        assert!(!std_valid(empty_object.as_bytes()));
        assert!(!std_valid("[".repeat(1_000_000).as_bytes()));
    }
}
