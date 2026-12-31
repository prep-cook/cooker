//! Encoding strings.

use super::*;

#[cfg(test)]
#[path = "encode_tests.rs"]
mod tests;

// ---------------------------------------------------------------------------------------
// Encoding

const HEX: &[u8; 16] = b"0123456789abcdef";

/// encoding/json string encoding. `html` escapes `<`, `>` and `&` like `json.Marshal`;
/// without it this matches an Encoder with `SetEscapeHTML(false)`.
pub fn marshal_str(dst: &mut Vec<u8>, s: &[u8], html: bool) {
    dst.push(b'"');
    let mut start = 0;
    let mut i = 0;
    while i < s.len() {
        let b = s[i];
        if b < 0x80 {
            let safe = b >= 0x20 && b != b'"' && b != b'\\' && !(html && matches!(b, b'<' | b'>' | b'&'));
            if safe {
                i += 1;
                continue;
            }
            dst.extend_from_slice(&s[start..i]);
            match b {
                b'\\' | b'"' => dst.extend_from_slice(&[b'\\', b]),
                8 => dst.extend_from_slice(b"\\b"),
                12 => dst.extend_from_slice(b"\\f"),
                b'\n' => dst.extend_from_slice(b"\\n"),
                b'\r' => dst.extend_from_slice(b"\\r"),
                b'\t' => dst.extend_from_slice(b"\\t"),
                _ => dst.extend_from_slice(&[
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX[usize::from(b >> 4)],
                    HEX[usize::from(b & 15)],
                ]),
            }
            i += 1;
            start = i;
            continue;
        }
        let (c, size) = decode_rune(&s[i..]);
        match c {
            None => {
                dst.extend_from_slice(&s[start..i]);
                dst.extend_from_slice(b"\\ufffd");
                i += size;
                start = i;
            }
            Some(c @ ('\u{2028}' | '\u{2029}')) => {
                dst.extend_from_slice(&s[start..i]);
                dst.extend_from_slice(b"\\u202");
                dst.push(HEX[(c as usize) & 15]);
                i += size;
                start = i;
            }
            Some(_) => i += size,
        }
    }
    dst.extend_from_slice(&s[start..]);
    dst.push(b'"');
}

/// encoding/json's compact as `json.Marshal` applies it to `RawMessage` values: drops
/// whitespace outside strings and, with `html`, escapes `<`, `>`, `&`, U+2028 and U+2029.
/// Input must already be valid JSON.
pub fn compact(src: &[u8], html: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut in_string = false;
    let mut escaped = false;
    let mut i = 0;
    while i < src.len() {
        let c = src[i];
        if html && matches!(c, b'<' | b'>' | b'&') {
            out.extend_from_slice(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[usize::from(c >> 4)],
                HEX[usize::from(c & 15)],
            ]);
            i += 1;
            continue;
        }
        if html && c == 0xE2 && i + 2 < src.len() && src[i + 1] == 0x80 && src[i + 2] & !1 == 0xA8 {
            out.extend_from_slice(b"\\u202");
            out.push(HEX[usize::from(src[i + 2] & 15)]);
            i += 3;
            continue;
        }
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            out.push(c);
        } else if c == b'"' {
            in_string = true;
            out.push(c);
        } else if !matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            out.push(c);
        }
        i += 1;
    }
    out
}

/// encoding/json's decoding of one raw string token (decode.go unquoteBytes): invalid
/// UTF-8 becomes U+FFFD per byte, and a `\u` surrogate consumes the next escape only when
/// the two form a valid pair. `None` for a token Go rejects. Use this rather than
/// [`Res::s`] (gjson's decoding) wherever Go decodes with encoding/json.
pub fn go_unquote(raw: &[u8]) -> Option<String> {
    let s = raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    let u4 = |s: &[u8]| -> Option<u32> {
        let hex = s.strip_prefix(b"\\u")?.get(..4)?;
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut out = String::with_capacity(s.len());
    let mut r = 0;
    loop {
        // Everything up to the next escape is copied at once.
        let rest = &s[r..];
        let run = &rest[..memchr::memchr(b'\\', rest).unwrap_or(rest.len())];
        // No early exit, so the check vectorises.
        if run.iter().fold(false, |bad, &c| bad | (c < b' ') | (c == b'"')) {
            return None;
        }
        match std::str::from_utf8(run) {
            Ok(text) => out.push_str(text),
            Err(_) => push_lossy(&mut out, run),
        }
        r += run.len();
        if r == s.len() {
            return Some(out);
        }
        let escaped = *s.get(r + 1)?;
        match escaped {
            b'"' | b'\\' | b'/' | b'\'' => out.push(escaped as char),
            b'b' => out.push('\u{8}'),
            b'f' => out.push('\u{c}'),
            b'n' => out.push('\n'),
            b'r' => out.push('\r'),
            b't' => out.push('\t'),
            b'u' => {
                let mut rune = u4(&s[r..])?;
                r += 6;
                if (0xD800..0xE000).contains(&rune) {
                    if let Some(low) = u4(&s[r..])
                        && (0xD800..0xDC00).contains(&rune)
                        && (0xDC00..0xE000).contains(&low)
                    {
                        r += 6;
                        out.push(char::from_u32(0x10000 + ((rune - 0xD800) << 10) + (low - 0xDC00))?);
                        continue;
                    }
                    rune = 0xFFFD;
                }
                out.push(char::from_u32(rune).unwrap_or('\u{FFFD}'));
                continue;
            }
            _ => return None,
        }
        r += 2;
    }
}

/// Appends `bytes` with one U+FFFD for each byte that is not part of a rune, as Go does.
fn push_lossy(out: &mut String, bytes: &[u8]) {
    for chunk in bytes.utf8_chunks() {
        out.push_str(chunk.valid());
        out.extend(std::iter::repeat_n('\u{FFFD}', chunk.invalid().len()));
    }
}

/// `json.Marshal(string)`.
pub fn quote(s: impl AsRef<[u8]>) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.as_ref().len() + 2);
    marshal_str(&mut out, s.as_ref(), true);
    out
}

/// `json.Marshal([]string)`; an empty slice is `[]` (Go's nil slice would be `null`).
pub fn quote_all<S: AsRef<[u8]>>(items: &[S]) -> Vec<u8> {
    let mut out = vec![b'['];
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        marshal_str(&mut out, item.as_ref(), true);
    }
    out.push(b']');
    out
}
