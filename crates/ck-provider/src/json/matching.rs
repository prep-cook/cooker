//! Wildcard matching.

/// utf8.DecodeRune: `(rune, size)`, `(None, 1)` for an invalid sequence, `(None, 0)` at
/// end of input.
pub fn decode_rune(s: &[u8]) -> (Option<char>, usize) {
    if s.is_empty() {
        return (None, 0);
    }
    let n = match s[0] {
        0x00..=0x7F => return (Some(s[0] as char), 1),
        0xC2..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF4 => 4,
        _ => return (None, 1),
    };
    match s.get(..n).map(std::str::from_utf8) {
        Some(Ok(text)) => (text.chars().next(), n),
        _ => (None, 1),
    }
}

/// Go's rune view: invalid bytes decode as U+FFFD with size 1, empty input as size 0.
pub(super) fn rune(s: &[u8]) -> (char, usize) {
    match decode_rune(s) {
        (Some(c), n) => (c, n),
        (None, 0) => ('\0', 0),
        (None, n) => ('\u{FFFD}', n),
    }
}

fn last_rune(s: &[u8]) -> (char, usize) {
    if s.is_empty() {
        return ('\u{FFFD}', 0);
    }
    let start = s.len().saturating_sub(4);
    for i in (start..s.len()).rev() {
        if s[i] & 0xC0 != 0x80 {
            return match decode_rune(&s[i..]) {
                (Some(c), n) if i + n == s.len() => (c, n),
                _ => ('\u{FFFD}', 1),
            };
        }
    }
    ('\u{FFFD}', 1)
}

/// tidwall/match.MatchLimit with gjson's limit of 10000 comparisons per input byte.
pub(super) fn match_limit(s: &[u8], pattern: &[u8]) -> bool {
    #[derive(PartialEq)]
    enum R {
        No,
        Match,
        Stop,
    }
    fn trim_suffix<'s, 'p>(mut s: &'s [u8], mut pat: &'p [u8]) -> (&'s [u8], &'p [u8], bool) {
        let mut matched = true;
        while !s.is_empty() && pat.len() > 1 {
            let (pc, mut ps) = last_rune(pat);
            let mut esc = false;
            let mut i = 0;
            loop {
                if pat[pat.len() - ps - i - 1] != b'\\' {
                    if i & 1 == 1 {
                        esc = true;
                        ps += 1;
                    }
                    break;
                }
                i += 1;
            }
            if pc == '*' && !esc {
                matched = true;
                break;
            }
            let (sc, ss) = last_rune(s);
            if !((pc == '?' && !esc) || pc == sc) {
                matched = false;
                break;
            }
            s = &s[..s.len() - ss];
            pat = &pat[..pat.len() - ps];
        }
        (s, pat, matched)
    }
    fn go(mut s: &[u8], mut pat: &[u8], slen: usize, counter: &mut usize) -> R {
        if *counter > slen * 10000 {
            return R::Stop;
        }
        *counter += 1;
        while !pat.is_empty() {
            let mut wild = false;
            let (mut pc, mut ps) = rune(pat);
            let (sc, ss) = rune(s);
            match pc {
                '?' => {
                    if ss == 0 {
                        return R::No;
                    }
                }
                '*' => {
                    while pat.len() > 1 && pat[1] == b'*' {
                        pat = &pat[1..];
                    }
                    if pat.len() == 1 {
                        return R::Match;
                    }
                    let (s2, p2, ok) = trim_suffix(s, pat);
                    if !ok {
                        return R::No;
                    }
                    s = s2;
                    pat = p2;
                    if pat.len() == 1 {
                        return R::Match;
                    }
                    let r = go(s, &pat[1..], slen, counter);
                    if r != R::No {
                        return r;
                    }
                    if s.is_empty() {
                        return R::No;
                    }
                    wild = true;
                }
                _ => {
                    if ss == 0 {
                        return R::No;
                    }
                    if pc == '\\' {
                        pat = &pat[ps..];
                        (pc, ps) = rune(pat);
                        if ps == 0 {
                            return R::No;
                        }
                    }
                    if sc != pc {
                        return R::No;
                    }
                }
            }
            s = &s[ss..];
            if !wild {
                pat = &pat[ps..];
            }
        }
        if s.is_empty() { R::Match } else { R::No }
    }
    if pattern == b"*" {
        return true;
    }
    let mut counter = 0;
    go(s, pattern, s.len(), &mut counter) == R::Match
}
