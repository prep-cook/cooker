use ck_provider::json as gj;
use std::collections::HashMap;

/// Byte range of the JSON document `data` inside one output (-1: the whole output).
fn doc_range(out: &[u8], data: i64) -> Option<(usize, usize)> {
    if data < 0 {
        return Some((0, out.len()));
    }
    let mut start = 0;
    for (i, line) in out.split(|&c| c == b'\n').enumerate() {
        if i as i64 == data {
            let rest = line.strip_prefix(b"data:")?;
            let lead = rest.len() - rest.trim_ascii_start().len();
            let trimmed = rest.trim_ascii();
            let s = start + 5 + lead;
            return Some((s, s + trimmed.len()));
        }
        start += line.len() + 1;
    }
    None
}

/// Unix seconds of a `YYYY-MM-DDThh:mm:ss[.frac](Z|±hh:mm)` stamp.
fn parse_rfc3339(s: &[u8]) -> Option<i64> {
    let s = std::str::from_utf8(s).ok()?;
    let num = |r: std::ops::Range<usize>| s.get(r)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    let rest = s.get(19..)?;
    let rest = rest.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match rest {
        "Z" => 0,
        _ => {
            let sign = if rest.starts_with('-') { -1 } else { 1 };
            sign * (rest.get(1..3)?.parse::<i64>().ok()? * 3600 + rest.get(4..6)?.parse::<i64>().ok()? * 60)
        }
    };
    let (y, mo) = if mo <= 2 { (y - 1, mo + 12) } else { (y, mo) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * (mo - 3) + 2) / 5 + d - 719_469;
    Some(days * 86_400 + h * 3600 + mi * 60 + se - offset)
}

pub(super) struct Dyn {
    pub(super) out: usize,
    pub(super) data: i64,
    pub(super) path: String,
    pub(super) prefix: String,
    pub(super) time: bool,
}

/// Replaces each dynamic value with `"<dynN>"`, numbering distinct values in order of
/// appearance so repeated IDs must stay consistent. Returns shape errors.
pub(super) fn normalize(outputs: &mut [Vec<u8>], dynamics: &[Dyn], check: Option<(i64, i64)>) -> Vec<String> {
    let mut errors = vec![];
    let mut ids: HashMap<Vec<u8>, usize> = HashMap::new();
    for d in dynamics {
        let Some(out) = outputs.get_mut(d.out) else {
            errors.push(format!("missing output {}", d.out));
            continue;
        };
        let Some((s, e)) = doc_range(out, d.data) else {
            errors.push(format!("missing data line {} in output {}", d.data, d.out));
            continue;
        };
        let mut doc = out[s..e].to_vec();
        let value = gj::get(&doc, &d.path);
        if !value.exists() {
            errors.push(format!("dynamic path {} missing in output {}", d.path, d.out));
            continue;
        }
        if let Some((start, end)) = check {
            if d.time {
                let n = match value.kind {
                    gj::Kind::String => parse_rfc3339(&value.s).unwrap_or(0),
                    _ => value.int(),
                };
                if !((start - 2..=end + 2).contains(&n) || ((start - 2) * 1000..=(end + 2) * 1000).contains(&n)) {
                    errors.push(format!("{} = {n} is not a current timestamp", d.path));
                }
            } else if !d.prefix.is_empty() && !value.s.starts_with(d.prefix.as_bytes()) {
                errors.push(format!("{} = {} lacks prefix {}", d.path, value.str(), d.prefix));
            }
        }
        let next = ids.len();
        let n = *ids.entry(value.raw.to_vec()).or_insert(next);
        gj::set_raw(&mut doc, &d.path, format!("\"<dyn{n}>\""));
        out.splice(s..e, doc);
    }
    errors
}

#[test]
fn golden_rfc3339_parser_matches_unix_seconds() {
    assert_eq!(parse_rfc3339(b"1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_rfc3339(b"2023-11-14T22:13:20Z"), Some(1_700_000_000));
    assert_eq!(parse_rfc3339(b"2000-02-29T01:00:00+01:00"), Some(951_782_400));
    assert_eq!(parse_rfc3339(b"2025-08-15T02:52:03.884209Z"), Some(1_755_226_323));
}
