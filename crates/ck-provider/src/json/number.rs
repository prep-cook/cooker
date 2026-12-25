//! Go compatible number parsing and formatting.

use super::*;

pub(super) fn safe_int(f: f64) -> Option<i64> {
    if f < -9007199254740991.0 || f > 9007199254740991.0 {
        return None;
    }
    Some(go_f64_to_i64(f))
}

/// Go's `int64(f)` on amd64: truncation, and the minimum value when out of range or NaN.
pub(super) fn go_f64_to_i64(f: f64) -> i64 {
    if f.is_nan() || f >= 9.223_372_036_854_776e18 || f < -9.223_372_036_854_776e18 {
        i64::MIN
    } else {
        f as i64
    }
}

pub(super) fn parse_uint(s: &[u8]) -> Option<u64> {
    if s.is_empty() || !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    Some(
        s.iter()
            .fold(0u64, |n, c| n.wrapping_mul(10).wrapping_add(u64::from(c - b'0'))),
    )
}

pub(super) fn parse_int(s: &[u8]) -> Option<i64> {
    let (neg, digits) = match s.strip_prefix(b"-") {
        Some(rest) => (true, rest),
        None => (false, s),
    };
    let n = parse_uint(digits)? as i64;
    Some(if neg { n.wrapping_neg() } else { n })
}

/// Go's `uint64(f)` on amd64: signed conversion below 2^63, offset conversion above.
pub(super) fn go_f64_to_u64(f: f64) -> u64 {
    const CUTOFF: f64 = 9_223_372_036_854_775_808.0;
    if f < CUTOFF {
        go_f64_to_i64(f) as u64
    } else {
        go_f64_to_i64(f - CUTOFF) as u64 | (1 << 63)
    }
}

/// `strconv.ParseFloat(s, 64)` with the error ignored (0 on syntax errors, ±Inf on
/// overflow).
pub fn parse_float(s: &[u8]) -> f64 {
    go_parse_float(s).unwrap_or_else(|value| value)
}

/// `strconv.ParseFloat(s, 64)`: `Err` carries the value Go returns with the error (±Inf
/// on overflow, 0 on syntax errors). Accepts Go's signs, `inf`/`infinity`/`nan`,
/// digit-separating underscores and hexadecimal floats (`0x1.8p3`).
pub fn go_parse_float(s: &[u8]) -> Result<f64, f64> {
    let Ok(text) = std::str::from_utf8(s) else {
        return Err(0.0);
    };
    let (negative, body) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let sign = if negative { -1.0 } else { 1.0 };
    if body.eq_ignore_ascii_case("inf") || body.eq_ignore_ascii_case("infinity") {
        return Ok(sign * f64::INFINITY);
    }
    if text.eq_ignore_ascii_case("nan") {
        // math.NaN(): Go's NaN bits differ from Rust's f64::NAN (0x7FF8000000000000).
        return Ok(f64::from_bits(0x7FF8_0000_0000_0001));
    }
    let bytes = body.as_bytes();
    if bytes.len() > 2 && bytes[0] == b'0' && bytes[1] | 0x20 == b'x' {
        if text.contains('_') && !underscore_ok(text.as_bytes()) {
            return Err(0.0);
        }
        return parse_hex_float(&bytes[2..], negative);
    }
    if !bytes
        .iter()
        .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'e' | b'E' | b'+' | b'-' | b'_'))
    {
        return Err(0.0);
    }
    let cleaned;
    let digits = if text.contains('_') {
        if !underscore_ok(text.as_bytes()) {
            return Err(0.0);
        }
        cleaned = text.replace('_', "");
        cleaned.as_str()
    } else {
        text
    };
    match digits.parse::<f64>() {
        Ok(f) if f.is_infinite() => Err(f),
        Ok(f) => Ok(f),
        Err(_) => Err(0.0),
    }
}

/// strconv's readFloat + atofHex for the digits after `0x` (underscores already checked).
fn parse_hex_float(s: &[u8], negative: bool) -> Result<f64, f64> {
    const MANT_BITS: u32 = 52;
    const BIAS: i64 = -1023;
    let (mut mantissa, mut nd, mut nd_mant, mut dp) = (0u64, 0i64, 0i64, 0i64);
    let (mut saw_dot, mut saw_digits, mut trunc) = (false, false, false);
    let mut i = 0;
    while i < s.len() {
        let c = s[i];
        let digit = match c {
            b'_' => {
                i += 1;
                continue;
            }
            b'.' if saw_dot => break,
            b'.' => {
                saw_dot = true;
                dp = nd;
                i += 1;
                continue;
            }
            b'0'..=b'9' => u64::from(c - b'0'),
            _ if (b'a'..=b'f').contains(&(c | 0x20)) => u64::from((c | 0x20) - b'a' + 10),
            _ => break,
        };
        saw_digits = true;
        if c == b'0' && nd == 0 {
            dp -= 1;
        } else {
            nd += 1;
            if nd_mant < 16 {
                mantissa = mantissa * 16 + digit;
                nd_mant += 1;
            } else if c != b'0' {
                trunc = true;
            }
        }
        i += 1;
    }
    if !saw_digits {
        return Err(0.0);
    }
    if !saw_dot {
        dp = nd;
    }
    dp *= 4;
    nd_mant *= 4;
    if i >= s.len() || s[i] | 0x20 != b'p' {
        return Err(0.0);
    }
    i += 1;
    let mut exp_sign = 1;
    match s.get(i) {
        Some(b'+') => i += 1,
        Some(b'-') => {
            exp_sign = -1;
            i += 1;
        }
        _ => {}
    }
    if !s.get(i).is_some_and(u8::is_ascii_digit) {
        return Err(0.0);
    }
    let mut e = 0i64;
    while i < s.len() && (s[i].is_ascii_digit() || s[i] == b'_') {
        if s[i] != b'_' && e < 10000 {
            e = e * 10 + i64::from(s[i] - b'0');
        }
        i += 1;
    }
    if i != s.len() {
        return Err(0.0);
    }
    dp += e * exp_sign;
    let mut exp = if mantissa != 0 { dp - nd_mant } else { 0 };

    // atofHex
    let max_exp = (1i64 << 11) + BIAS - 2;
    let min_exp = BIAS + 1;
    exp += i64::from(MANT_BITS);
    while mantissa != 0 && mantissa >> (MANT_BITS + 2) == 0 {
        mantissa <<= 1;
        exp -= 1;
    }
    if trunc {
        mantissa |= 1;
    }
    while mantissa >> (1 + MANT_BITS + 2) != 0 {
        mantissa = mantissa >> 1 | mantissa & 1;
        exp += 1;
    }
    while mantissa > 1 && exp < min_exp - 2 {
        mantissa = mantissa >> 1 | mantissa & 1;
        exp += 1;
    }
    let mut round = mantissa & 3;
    mantissa >>= 2;
    round |= mantissa & 1;
    exp += 2;
    if round == 3 {
        mantissa += 1;
        if mantissa == 1 << (1 + MANT_BITS) {
            mantissa >>= 1;
            exp += 1;
        }
    }
    if mantissa >> MANT_BITS == 0 {
        exp = BIAS;
    }
    let overflow = exp > max_exp;
    if overflow {
        mantissa = 1 << MANT_BITS;
        exp = max_exp + 1;
    }
    let mut bits = mantissa & ((1 << MANT_BITS) - 1);
    bits |= (((exp - BIAS) & ((1 << 11) - 1)) as u64) << MANT_BITS;
    if negative {
        bits |= 1 << 63;
    }
    let f = f64::from_bits(bits);
    if overflow { Err(f) } else { Ok(f) }
}

/// strconv's underscoreOK: underscores only between digits (a base prefix counts as a
/// digit).
fn underscore_ok(s: &[u8]) -> bool {
    let s = s.strip_prefix(b"-").or_else(|| s.strip_prefix(b"+")).unwrap_or(s);
    let mut saw = b'^';
    let mut i = 0;
    let mut hex = false;
    if s.len() >= 2 && s[0] == b'0' && matches!(s[1] | 0x20, b'b' | b'o' | b'x') {
        i = 2;
        saw = b'0';
        hex = s[1] | 0x20 == b'x';
    }
    for &c in &s[i..] {
        if c.is_ascii_digit() || (hex && (b'a'..=b'f').contains(&(c | 0x20))) {
            saw = b'0';
        } else if c == b'_' {
            if saw != b'0' {
                return false;
            }
            saw = b'_';
        } else {
            if saw == b'_' {
                return false;
            }
            saw = b'!';
        }
    }
    saw != b'_'
}

/// Go's shortest digits for a finite non-zero `f` (Ryū, an exact tie rounded half to
/// even; Rust's `Display` rounds it up): the significant digits and the decimal point's
/// position, `f = ±0.digits × 10^point`.
fn shortest(f: f64) -> (String, i32) {
    let mut buf = ryu::Buffer::new();
    let text = buf.format_finite(f.abs());
    let (mantissa, exp) = text.split_once('e').unwrap_or((text, "0"));
    let exp: i32 = exp.parse().unwrap_or_default();
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{int}{frac}");
    let lead = digits.len() - digits.trim_start_matches('0').len();
    let digits = digits.trim_matches('0').to_owned();
    (digits, int.len() as i32 + exp - lead as i32)
}

/// `strconv.FormatFloat(f, 'f', -1, 64)`.
pub fn fmt_float(f: f64) -> String {
    if f.is_infinite() {
        return if f > 0.0 { "+Inf".into() } else { "-Inf".into() };
    }
    if f == 0.0 || f.is_nan() {
        return format!("{f}");
    }
    let (digits, point) = shortest(f);
    let sign = if f < 0.0 { "-" } else { "" };
    let len = digits.len() as i32;
    if point <= 0 {
        format!("{sign}0.{}{digits}", "0".repeat(-point as usize))
    } else if point >= len {
        format!("{sign}{digits}{}", "0".repeat((point - len) as usize))
    } else {
        let (int, frac) = digits.split_at(point as usize);
        format!("{sign}{int}.{frac}")
    }
}

/// encoding/json's float64 encoding (shortest digits, exponent form outside
/// [1e-6, 1e21)). `None` for NaN and infinities, which Marshal rejects.
pub fn json_float(f: f64) -> Option<String> {
    if !f.is_finite() {
        return None;
    }
    let abs = f.abs();
    if abs != 0.0 && !(1e-6..1e21).contains(&abs) {
        let (digits, point) = shortest(f);
        let sign = if f < 0.0 { "-" } else { "" };
        let (first, rest) = digits.split_at(1);
        let dot = if rest.is_empty() { "" } else { "." };
        let exp = point - 1;
        return Some(if exp < 0 {
            format!("{sign}{first}{dot}{rest}e-{}", -exp)
        } else {
            format!("{sign}{first}{dot}{rest}e+{exp:02}")
        });
    }
    Some(fmt_float(f))
}

pub(super) fn tonum(json: &[u8]) -> &[u8] {
    for i in 1..json.len() {
        let c = json[i];
        if c <= b'-' {
            if c <= b' ' || c == b',' {
                return &json[..i];
            }
        } else if c == b']' || c == b'}' {
            return &json[..i];
        }
    }
    json
}

pub(super) fn tolit(json: &[u8]) -> &[u8] {
    for i in 1..json.len() {
        if !json[i].is_ascii_lowercase() {
            return &json[..i];
        }
    }
    json
}

pub(super) fn tostr(json: &[u8]) -> (&[u8], Cow<'_, [u8]>) {
    let mut i = 1;
    while i < json.len() {
        if json[i] > b'\\' {
            i += 1;
            continue;
        }
        if json[i] == b'"' {
            return (&json[..i + 1], Cow::Borrowed(&json[1..i]));
        }
        if json[i] == b'\\' {
            i += 1;
            while i < json.len() {
                if json[i] > b'\\' {
                    i += 1;
                    continue;
                }
                if json[i] == b'"' {
                    if json[i - 1] == b'\\' && backslashes_before(json, i, 1).is_multiple_of(2) {
                        i += 1;
                        continue;
                    }
                    return (&json[..i + 1], Cow::Owned(unescape(&json[1..i])));
                }
                i += 1;
            }
            let raw = if i + 1 < json.len() { &json[..i + 1] } else { &json[..i] };
            return (raw, Cow::Owned(unescape(&json[1..i.min(json.len())])));
        }
        i += 1;
    }
    (json, Cow::Borrowed(&json[1.min(json.len())..]))
}
