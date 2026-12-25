//! Scanning one value out of a document.

use super::*;

/// Count of consecutive backslashes ending at `i - 2`, stopping above `floor` (Go loops
/// with `j > floor - 1`). Callers already know `json[i - 1]` is a backslash.
pub(super) fn backslashes_before(json: &[u8], i: usize, floor: usize) -> usize {
    let mut n = 0;
    let mut j = i as isize - 2;
    while j >= floor as isize {
        if json[j as usize] != b'\\' {
            break;
        }
        n += 1;
        j -= 1;
    }
    n
}

pub(super) fn squash(json: &[u8]) -> &[u8] {
    let (mut i, mut depth) = if json[0] != b'"' { (1, 1) } else { (0, 0) };
    while i < json.len() {
        match json[i] {
            b'"' => {
                i += 1;
                let s2 = i;
                while i < json.len() {
                    if json[i] > b'\\' {
                        i += 1;
                        continue;
                    }
                    if json[i] == b'"' {
                        if json[i - 1] == b'\\' && backslashes_before(json, i, s2).is_multiple_of(2) {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                if depth == 0 {
                    if i >= json.len() {
                        return json;
                    }
                    return &json[..i + 1];
                }
            }
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => {
                depth -= 1;
                if depth == 0 {
                    return &json[..i + 1];
                }
            }
            _ => {}
        }
        i += 1;
    }
    json
}

fn rune_at(hex: &[u8]) -> u32 {
    std::str::from_utf8(&hex[..4])
        .ok()
        .filter(|h| !h.starts_with(['+', '-']))
        .and_then(|h| u32::from_str_radix(h, 16).ok())
        .unwrap_or(0)
}

/// gjson's unescape: stops at the first control byte or bad escape, decodes `\u`
/// surrogate pairs and writes U+FFFD for lone surrogates.
pub fn unescape(json: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(json.len());
    let mut i = 0;
    while i < json.len() {
        let c = json[i];
        if c < b' ' {
            return out;
        }
        if c != b'\\' {
            out.push(c);
            i += 1;
            continue;
        }
        i += 1;
        if i >= json.len() {
            return out;
        }
        match json[i] {
            b'\\' => out.push(b'\\'),
            b'/' => out.push(b'/'),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'"' => out.push(b'"'),
            b'u' => {
                if i + 5 > json.len() {
                    return out;
                }
                let mut r = rune_at(&json[i + 1..]);
                i += 5;
                if (0xD800..0xE000).contains(&r) && json.len() - i >= 6 && json[i] == b'\\' && json[i + 1] == b'u' {
                    let r2 = rune_at(&json[i + 2..]);
                    r = if (0xD800..0xDC00).contains(&r) && (0xDC00..0xE000).contains(&r2) {
                        0x10000 + ((r - 0xD800) << 10) + (r2 - 0xDC00)
                    } else {
                        0xFFFD
                    };
                    i += 6;
                }
                let ch = char::from_u32(r).unwrap_or('\u{FFFD}');
                let mut buf = [0; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                continue;
            }
            _ => return out,
        }
        i += 1;
    }
    out
}

/// Returns `(next, value_end, escaped, ok)` for a string whose opening quote is at
/// `i - 1`; the raw value is `json[i - 1..value_end]`.
pub(super) fn parse_string(json: &[u8], i: usize) -> (usize, usize, bool, bool) {
    // memchr jumps over the string body; prompts make these strings hundreds of KB.
    let Some(k) = memchr::memchr2(b'"', b'\\', &json[i.min(json.len())..]) else {
        return (json.len().max(i), json.len(), false, false);
    };
    let mut i = i + k;
    if json[i] == b'"' {
        return (i + 1, i + 1, false, true);
    }
    i += 1;
    match closing_quote(json, i, 1) {
        Some(q) => (q + 1, q + 1, true, true),
        None => (json.len(), json.len(), false, false),
    }
}

/// The first `"` at or after `i` not escaped by a backslash (counted back to `floor`).
fn closing_quote(json: &[u8], mut i: usize, floor: usize) -> Option<usize> {
    while i < json.len() {
        i += memchr::memchr(b'"', &json[i..])?;
        if json[i - 1] == b'\\' && backslashes_before(json, i, floor).is_multiple_of(2) {
            i += 1;
            continue;
        }
        return Some(i);
    }
    None
}

pub(super) fn parse_number(json: &[u8], mut i: usize) -> (usize, usize) {
    i += 1;
    while i < json.len() {
        if json[i] <= b' ' || matches!(json[i], b',' | b']' | b'}') {
            return (i, i);
        }
        i += 1;
    }
    (i, json.len())
}

pub(super) fn parse_literal(json: &[u8], mut i: usize) -> (usize, usize) {
    i += 1;
    while i < json.len() {
        if !json[i].is_ascii_lowercase() {
            return (i, i);
        }
        i += 1;
    }
    (i, json.len())
}

fn vchar(c: u8) -> u8 {
    match c {
        b'"' => 2,
        b'{' | b'(' | b'[' => 3,
        b'}' | b')' | b']' => 1,
        _ => 0,
    }
}

/// Returns `(next, end)`; the value is `json[i..end]`.
pub(super) fn parse_squash(json: &[u8], i: usize) -> (usize, usize) {
    let s = i;
    let mut i = i + 1;
    let mut depth: i32 = 1;
    while i < json.len() {
        let c = vchar(json[i]);
        if c == 0 {
            i += 1;
            continue;
        }
        if c == 2 {
            i += 1;
            i = closing_quote(json, i, i).unwrap_or(json.len());
        } else {
            depth += i32::from(c) - 2;
            if depth == 0 {
                i += 1;
                return (i, i);
            }
        }
        i += 1;
    }
    let _ = s;
    (i, json.len())
}

pub(super) fn string_res(json: &[u8], start: usize, end: usize, esc: bool) -> Res<'_> {
    let raw = &json[start..end];
    let inner = &raw[1..raw.len() - 1];
    Res {
        kind: Kind::String,
        raw: Cow::Borrowed(raw),
        s: if esc {
            Cow::Owned(unescape(inner))
        } else {
            Cow::Borrowed(inner)
        },
        index: start,
        ..Res::default()
    }
}

pub(super) fn number_res(json: &[u8], start: usize, end: usize) -> Res<'_> {
    let raw = &json[start..end];
    Res {
        kind: Kind::Number,
        raw: Cow::Borrowed(raw),
        num: parse_float(raw),
        index: start,
        ..Res::default()
    }
}

pub(super) fn literal_res(json: &[u8], start: usize, end: usize) -> Res<'_> {
    Res {
        kind: match json[start] {
            b't' => Kind::True,
            b'f' => Kind::False,
            _ => Kind::Null,
        },
        raw: Cow::Borrowed(&json[start..end]),
        index: start,
        ..Res::default()
    }
}

pub(super) fn json_res(json: &[u8], start: usize, end: usize) -> Res<'_> {
    Res {
        kind: Kind::Json,
        raw: Cow::Borrowed(&json[start..end]),
        index: start,
        ..Res::default()
    }
}

fn unindexed(r: Res<'_>) -> Res<'_> {
    Res { index: 0, ..r }
}

pub(super) fn parse_any(json: &[u8], mut i: usize, hit: bool) -> (usize, Res<'_>, bool) {
    while i < json.len() {
        let c = json[i];
        if c == b'{' || c == b'[' {
            let (next, end) = parse_squash(json, i);
            let res = if hit { json_res(json, i, end) } else { Res::default() };
            return (next, res, true);
        }
        if c <= b' ' {
            i += 1;
            continue;
        }
        let mut num = false;
        match c {
            b'"' => {
                let start = i;
                let (next, end, esc, ok) = parse_string(json, i + 1);
                if !ok {
                    return (next, Res::default(), false);
                }
                // Go's parseAny only assigns indexes to containers.
                let res = if hit {
                    unindexed(string_res(json, start, end, esc))
                } else {
                    Res::default()
                };
                return (next, res, true);
            }
            b'n' if i + 1 < json.len() && json[i + 1] != b'u' => num = true,
            b'n' | b't' | b'f' => {
                let start = i;
                let (next, end) = parse_literal(json, i);
                i = next;
                if hit {
                    return (i, unindexed(literal_res(json, start, end)), true);
                }
            }
            b'+' | b'-' | b'0'..=b'9' | b'i' | b'I' | b'N' => num = true,
            _ => {}
        }
        if num {
            let start = i;
            let (next, end) = parse_number(json, i);
            let res = if hit {
                unindexed(number_res(json, start, end))
            } else {
                Res::default()
            };
            return (next, res, true);
        }
        i += 1;
    }
    (i, Res::default(), false)
}
