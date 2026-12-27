//! RFC 3339 timestamps.

/// [`parse_rfc3339_unix`] for a protobuf JSON `Timestamp`, which is strict RFC 3339: a
/// two-digit hour, no comma and an offset below 24 hours.
pub fn parse_rfc3339_strict(s: &[u8]) -> Option<i64> {
    let day_offset = s.len() >= 6 && matches!(&s[s.len() - 6..][..3], b"+24" | b"-24");
    if s.get(13) != Some(&b':') || s.contains(&b',') || day_offset {
        return None;
    }
    parse_rfc3339_unix(s)
}

/// `time.Parse(time.RFC3339Nano, s).Unix()`: `YYYY-MM-DDThh:mm:ss[.frac]` with `Z` or
/// `±hh:mm`. The hour may have one digit and the fraction may use a comma, as Go's general
/// layout parser allows.
pub fn parse_rfc3339_unix(s: &[u8]) -> Option<i64> {
    fn num(s: &[u8], at: &mut usize, min: usize, max: usize) -> Option<i64> {
        let start = *at;
        while *at < s.len() && *at - start < max && s[*at].is_ascii_digit() {
            *at += 1;
        }
        if *at - start < min {
            return None;
        }
        std::str::from_utf8(&s[start..*at]).ok()?.parse().ok()
    }
    fn lit(s: &[u8], at: &mut usize, c: u8) -> Option<()> {
        (s.get(*at) == Some(&c)).then(|| *at += 1)
    }
    let mut at = 0;
    let year = num(s, &mut at, 4, 4)?;
    lit(s, &mut at, b'-')?;
    let month = num(s, &mut at, 2, 2)?;
    lit(s, &mut at, b'-')?;
    let day = num(s, &mut at, 2, 2)?;
    lit(s, &mut at, b'T')?;
    let hour = num(s, &mut at, 1, 2)?;
    lit(s, &mut at, b':')?;
    let min = num(s, &mut at, 2, 2)?;
    lit(s, &mut at, b':')?;
    let sec = num(s, &mut at, 2, 2)?;
    if matches!(s.get(at), Some(b'.' | b',')) && s.get(at + 1).is_some_and(u8::is_ascii_digit) {
        at += 1;
        while s.get(at).is_some_and(u8::is_ascii_digit) {
            at += 1;
        }
    }
    let offset = match s.get(at) {
        Some(b'Z') => {
            at += 1;
            0
        }
        Some(&sign @ (b'+' | b'-')) => {
            at += 1;
            let hh = num(s, &mut at, 2, 2)?;
            lit(s, &mut at, b':')?;
            let mm = num(s, &mut at, 2, 2)?;
            // Go's fast path stops at 23; its general layout parser accepts 24.
            if hh > 24 || mm > 59 {
                return None;
            }
            let off = (hh * 60 + mm) * 60;
            if sign == b'-' { -off } else { off }
        }
        _ => return None,
    };
    if at != s.len() || !(1..=12).contains(&month) || hour > 23 || min > 59 || sec > 59 {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month as usize - 1];
    if day < 1 || day > days_in {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + hour * 3600 + min * 60 + sec - offset)
}
