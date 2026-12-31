//! Decoding a string token by runs, against decoding it one rune at a time.

use super::*;

/// [`go_unquote`] one rune at a time.
fn by_rune(raw: &[u8]) -> Option<String> {
    let s = raw.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    let u4 = |s: &[u8]| -> Option<u32> {
        let hex = s.strip_prefix(b"\\u")?.get(..4)?;
        if !hex.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u32::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut out = String::new();
    let mut r = 0;
    while r < s.len() {
        let c = s[r];
        if c == b'\\' {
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
        } else if c == b'"' || c < b' ' {
            return None;
        } else {
            let (ch, n) = decode_rune(&s[r..]);
            out.push(ch.unwrap_or('\u{FFFD}'));
            r += n;
        }
    }
    Some(out)
}

/// Random strings of the bytes that matter to the decoding: escapes, quotes, control
/// bytes, and whole, cut and invalid UTF-8.
#[test]
fn unquoting_by_runs_matches_unquoting_by_rune() {
    const PIECES: &[&[u8]] = &[
        b"a",
        b"plain text ",
        b"\\",
        b"\"",
        b"u",
        b"n",
        b"'",
        b"/",
        b"x",
        b"0041",
        b"d800",
        b"dc00",
        b"\\u",
        b"\\n",
        b"\\\\",
        b"\x01",
        b"\x1f",
        b"\x7f",
        b"\xc3\xa9",
        b"\xc3",
        b"\x80",
        b"\xe2\x80\xa8",
        b"\xe0\xa0",
        b"\xed\xa0\x80",
        b"\xf0\x9f\x98\x80",
        b"\xf0\x9f",
        b"\xc0\xaf",
        b"\xf5",
        b"\xff",
    ];
    let mut rng = fastrand::Rng::with_seed(0x0117);
    let mut accepted = 0;
    for _ in 0..100_000 {
        let mut raw = b"\"".to_vec();
        for _ in 0..rng.usize(..10) {
            raw.extend_from_slice(PIECES[rng.usize(..PIECES.len())]);
        }
        if rng.u8(..20) != 0 {
            raw.push(b'"');
        }
        let expected = by_rune(&raw);
        accepted += usize::from(expected.is_some());
        assert_eq!(go_unquote(&raw), expected, "{raw:?}");
    }
    assert!(accepted > 30_000, "{accepted}");
}
