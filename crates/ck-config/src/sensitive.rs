//! Recognises secrets by the name of their field ([`name`]), and secrets and card numbers in
//! plain text. In text, only formats that are clear on sight count, so that honest text (a
//! name, a date, an id, a digest) is not refused:
//!
//! - `sk-` and `ghp_` keys with an unbroken part of 16 letters and digits;
//! - `Bearer` and a value of 16 characters or more that holds a digit;
//! - a JWT: two base64url JSON objects joined by a dot;
//! - a card number: 13 to 19 digits, plain or in the groups printed on a card, that start
//!   as an issued number does and pass the Luhn check.

use std::ops::Range;

/// Shortest value that counts as a key or token.
const VALUE: usize = 16;

/// Whether `text` holds a secret or a card number.
pub fn found(text: &str) -> bool {
    find(text.as_bytes(), 0, &mut Failed::default()).is_some()
}

/// Whether a field, header or query parameter of this name holds a secret.
pub fn name(name: &str) -> bool {
    let k = name.trim().to_ascii_lowercase().replace('-', "_");
    if ["tokens", "token_count", "token_limit", "token_usage"]
        .iter()
        .any(|s| k.contains(s))
    {
        return false;
    }
    matches!(
        k.as_str(),
        "authorization"
            | "secret"
            | "password"
            | "passwd"
            | "api_key"
            | "apikey"
            | "token"
            | "access_token"
            | "refresh_token"
            | "id_token"
            | "auth_token"
            | "session_token"
            | "api_token"
            | "client_secret"
            | "client_key"
    ) || ["_secret", "_password", "_api_key", "_token"]
        .iter()
        .any(|s| k.ends_with(s))
}

/// `text` with each secret and card number replaced by `***`, for a log line.
pub fn masked(text: String) -> String {
    let mut out = String::new();
    let (mut from, mut failed) = (0, Failed::default());
    while let Some(range) = find(text.as_bytes(), from, &mut failed) {
        out.push_str(&text[from..range.start]);
        out.push_str("***");
        from = range.end;
    }
    if from == 0 {
        return text;
    }
    out + &text[from..]
}

/// Where the last failed run of each format ends. A later start inside such a run fails
/// too, and is not scanned again: the time stays linear in the length of the text.
#[derive(Default)]
struct Failed {
    key: usize,
    jwt: usize,
}

/// The first match at or after `from`. A match starts where a word does and holds only
/// ASCII, so its ends are character boundaries.
fn find(text: &[u8], from: usize, failed: &mut Failed) -> Option<Range<usize>> {
    (from..text.len())
        .filter(|&i| text[i].is_ascii_alphanumeric() && (i == 0 || !text[i - 1].is_ascii_alphanumeric()))
        .find_map(|i| {
            let rest = &text[i..];
            let len = unless_failed(&mut failed.key, i, || key(rest))
                .or_else(|| bearer(rest))
                .or_else(|| unless_failed(&mut failed.jwt, i, || jwt(rest)))
                .or_else(|| card(rest))?;
            Some(i..i + len)
        })
}

/// `format` at `at`: its length, or the end of the run it failed on, which `failed` keeps.
fn unless_failed(
    failed: &mut usize,
    at: usize,
    format: impl FnOnce() -> Option<Result<usize, usize>>,
) -> Option<usize> {
    if at < *failed {
        return None;
    }
    match format()? {
        Ok(len) => Some(len),
        Err(run) => {
            *failed = at + run;
            None
        }
    }
}

#[cfg(test)]
thread_local!(static SCANNED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

/// How many leading bytes of `text` are letters, digits or one of `marks`.
fn run(text: &[u8], marks: &[u8]) -> usize {
    let len = text
        .iter()
        .take_while(|b| b.is_ascii_alphanumeric() || marks.contains(b))
        .count();
    #[cfg(test)]
    SCANNED.set(SCANNED.get() + len);
    len
}

/// `None` without the prefix; else the key's length, or `Err` with the run that is none.
fn key(text: &[u8]) -> Option<Result<usize, usize>> {
    let prefix = [&b"sk-"[..], b"ghp_"].into_iter().find(|p| text.starts_with(p))?.len();
    let end = prefix + run(&text[prefix..], b"-_");
    let found = text[prefix..end]
        .split(|b| matches!(b, b'-' | b'_'))
        .any(|part| part.len() >= VALUE && part.iter().any(u8::is_ascii_digit));
    Some(if found { Ok(end) } else { Err(end) })
}

fn bearer(text: &[u8]) -> Option<usize> {
    let (scheme, rest) = text.split_at_checked(6)?;
    if !scheme.eq_ignore_ascii_case(b"bearer") {
        return None;
    }
    let gap = rest.iter().take_while(|b| b.is_ascii_whitespace()).count();
    // Without a gap, the value's run would hold the later words and be read from each.
    if gap == 0 {
        return None;
    }
    let value = &rest[gap..][..run(&rest[gap..], b"._~+/=-")];
    (value.len() >= VALUE && value.iter().any(u8::is_ascii_digit)).then_some(6 + gap + value.len())
}

/// As [`key`], with the first part's run as the one that failed.
fn jwt(text: &[u8]) -> Option<Result<usize, usize>> {
    // base64url of `{"`, and a payload too short for any claim is not one.
    if !text.starts_with(b"eyJ") {
        return None;
    }
    let head = run(text, b"-_");
    let claims = || {
        let part = text[head..]
            .strip_prefix(b".")
            .filter(|part| part.starts_with(b"eyJ"))?;
        Some(run(part, b"-_")).filter(|&n| n >= 10)
    };
    let Some(claims) = Some(head).filter(|&n| n >= 10).and_then(|_| claims()) else {
        return Some(Err(head));
    };
    let end = head + 1 + claims;
    let signature = text[end..].strip_prefix(b".").map_or(0, |rest| 1 + run(rest, b"-_"));
    Some(Ok(end + signature))
}

fn card(text: &[u8]) -> Option<usize> {
    let (mut digits, mut groups, mut end) = (Vec::new(), Vec::new(), 0);
    loop {
        let group = &text[end..][..run(&text[end..], b"")];
        if !(1..=19).contains(&group.len()) || !group.iter().all(u8::is_ascii_digit) {
            return None;
        }
        digits.extend(group.iter().map(|b| b - b'0'));
        groups.push(group.len());
        end += group.len();
        if matches!(groups[..], [13..=19] | [4, 4, 4, 4] | [4, 4, 4, 4, 3] | [4, 6, 4 | 5])
            && issued(&digits)
            && luhn(&digits)
        {
            return Some(end);
        }
        if groups.len() == 5 || !matches!(text.get(end), Some(b' ' | b'-')) {
            return None;
        }
        end += 1;
    }
}

/// The first two digits the card networks issue. It leaves out Unix times in
/// milliseconds or finer, which start with 1, and digits that start with a year.
fn issued(digits: &[u8]) -> bool {
    matches!(digits[0] * 10 + digits[1], 22..=27 | 30 | 34..=58 | 60..=69)
}

fn luhn(digits: &[u8]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| match i % 2 {
            0 => u32::from(d),
            _ => u32::from(d * 2 / 10 + d * 2 % 10),
        })
        .sum();
    sum.is_multiple_of(10)
}

#[cfg(test)]
#[path = "sensitive_tests.rs"]
mod tests;
