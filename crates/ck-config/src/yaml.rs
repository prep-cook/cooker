//! YAML text read into values as yaml.v3 reads it.

use super::*;

/// `text` parsed as serde_yaml_ng does, except for plain scalars it reads otherwise
/// than yaml.v3: an integer beyond int64 and uint64, which serde_yaml_ng refuses when
/// it fits 128 bits (yaml.v3 reads a decimal one as a float and any other, `0x…` or
/// `0o…`, as text), and a number with underscores (`1_000`) or a leading zero (`007`,
/// `08`), which serde_yaml_ng reads as text and yaml.v3 as a number. Those scalars are
/// read as yaml.v3 reads them, and a timestamp (`2001-12-14`), which yaml.v3 reads into
/// an untyped value as a `time.Time`, is its RFC 3339 text tagged [`TIMESTAMP_TAG`]. A
/// string setting still gets the scalar's text from the literal walk, which reads `text`
/// itself; such a mapping key stays text, as yaml.v3 reads it into a string-keyed map.
pub fn parse_yaml(text: &str) -> Result<Value, serde_yaml_ng::Error> {
    // serde_yaml_ng, like libyaml with its encoding set, reads a leading BOM as part of
    // the first line, which then fails a second top-level key; yaml.v3 skips it.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let parse = |text: &str| serde_yaml_ng::from_str::<Value>(text);
    // Without an underscore or a leading zero, only a failed parse needs a second look;
    // it keeps its error when no scalar is rewritten.
    let err = if may_resolve(text) {
        None
    } else {
        match parse(text) {
            Ok(value) if !needs_scan(&value) => return Ok(value),
            Ok(_) => None,
            Err(err) => Some(err),
        }
    };
    let as_is = |err: Option<serde_yaml_ng::Error>| err.map_or_else(|| parse(text), Err);
    let Ok(scalars) = binary::plain_scalars(text) else {
        return as_is(err);
    };
    // One pass over the scalars, then one parse.
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for plain in scalars.into_iter().filter(|p| p.timestamp_tag.is_none()) {
        let read = std::str::from_utf8(&plain.value)
            .ok()
            .and_then(|s| go_read(s, plain.key));
        let (Some(read), Some(before)) = (read, text.get(last..plain.span.start)) else {
            continue;
        };
        out.push_str(before);
        out.push_str(&read);
        last = plain.span.end;
    }
    if last == 0 {
        return as_is(err);
    }
    out.push_str(&text[last.min(text.len())..]);
    parse(&out)
}

/// `value` as serde_yaml_ng writes it, except that a string [`parse_yaml`] would read
/// back as a number or timestamp when written plain (`1_000`, `0_8`, `0b-1`,
/// `2001-12-14`) is double-quoted, as yaml.v3 quotes it, and a [`TIMESTAMP_TAG`] value
/// is its text, plain, as yaml.v3 writes a `time.Time`. serde_yaml_ng quotes only the
/// strings it reads as something else itself.
pub fn yaml_string(value: &Value) -> Result<String, serde_yaml_ng::Error> {
    let text = serde_yaml_ng::to_string(value)?;
    // A number serde_yaml_ng writes has no underscore or leading zero, so each scalar
    // flagged here is a string. It quotes a string beyond 64 bits (`'18446744073709551616'`)
    // itself.
    if !may_resolve(&text) && !needs_scan(value) {
        return Ok(text);
    }
    let Ok(scalars) = binary::plain_scalars(&text) else {
        return Ok(text);
    };
    let mut out = String::with_capacity(text.len() + 2);
    let mut last = 0;
    for plain in scalars {
        if let Some(tag) = plain.timestamp_tag {
            out.push_str(&text[last..tag]);
            out.push_str(&text[plain.span.clone()]);
            last = plain.span.end;
            continue;
        }
        // A key is checked as a value: yaml.v3 reads a plain `1_000:` key as a number,
        // which in an untyped map is no longer the string key it was.
        let flagged = std::str::from_utf8(&plain.value).ok().and_then(|s| go_read(s, false));
        if flagged.is_none() {
            continue;
        }
        // The flagged spellings hold only ASCII letters, digits, spaces and `_.,:+-`.
        out.push_str(&text[last..plain.span.start]);
        out.push('"');
        out.push_str(&text[plain.span.clone()]);
        out.push('"');
        last = plain.span.end;
    }
    out.push_str(&text[last..]);
    Ok(out)
}

/// Whether `text` may hold a plain scalar with an underscore or a leading zero, which
/// [`go_read`] rewrites without a parse error to point at it.
fn may_resolve(text: &str) -> bool {
    let zero = |w: &[u8]| w[0] == b'0' && (w[1].is_ascii_digit() || matches!(w[1], b'b' | b'o' | b'X' | b'O' | b'B'));
    text.contains('_')
        || text.as_bytes().starts_with(b"0")
        || text
            .as_bytes()
            .windows(3)
            .any(|w| zero(&w[1..]) && !(w[0].is_ascii_alphanumeric() || w[0] == b'.'))
}

/// Whether `value` holds a string, key or value, that may be a plain timestamp, a
/// [`TIMESTAMP_TAG`] value, or an integer past int64, which `+` makes a float in Go.
fn needs_scan(value: &Value) -> bool {
    match value {
        Value::String(s) => timestamp::go_timestamp(s).is_some(),
        Value::Number(n) => n.as_i64().is_none() && n.as_u64().is_some(),
        Value::Sequence(items) => items.iter().any(needs_scan),
        Value::Mapping(m) => m.iter().any(|(k, v)| needs_scan(k) || needs_scan(v)),
        Value::Tagged(t) => t.tag == timestamp::TAG || needs_scan(&t.value),
        _ => false,
    }
}

/// What [`parse_yaml`] writes for a plain scalar so that serde_yaml_ng reads it as
/// yaml.v3 does; `None` where they agree. A mapping key keeps its text unless
/// serde_yaml_ng would refuse it.
fn go_read(scalar: &str, key: bool) -> Option<String> {
    if !key && let Some(time) = timestamp::go_timestamp(scalar) {
        // Verbatim, so a `%TAG !` directive cannot redefine it.
        return Some(format!("!<{}> {time}", timestamp::TAG));
    }
    let unsigned = scalar.strip_prefix(['+', '-']).unwrap_or(scalar).as_bytes();
    let leading_zero = unsigned.first() == Some(&b'0')
        && unsigned
            .get(1)
            .is_some_and(|b| b.is_ascii_digit() || matches!(b, b'b' | b'o' | b'X' | b'O' | b'B'));
    if scalar.contains('_') || leading_zero {
        // A `0o` or `0b` integer beyond 64 bits that Go reads as text.
        (!key)
            .then(|| go_resolved(scalar))
            .flatten()
            .or_else(|| go_big_integer(scalar, key))
    } else {
        go_big_integer(scalar, key)
    }
}

/// yaml.v3's reading of a plain scalar with underscores or a leading zero (its
/// `resolve`), written so that serde_yaml_ng reads the same; `None` where yaml.v3 reads
/// text or a timestamp (`0001-01-01`), which serde_yaml_ng reads as text. A scalar that
/// starts with a digit or sign drops its underscores and reads as an integer (`0x`,
/// `0o`, `0b` or a leading `0` for octal), else as a float in YAML's float syntax; one
/// that starts with `.` reads as a float when each underscore sits between digits.
fn go_resolved(text: &str) -> Option<String> {
    let plain = text.replace('_', "");
    let float = |s: &str| {
        let f = go_yaml_float(s)?;
        Some(format!("{f:e}"))
    };
    match text.as_bytes().first()? {
        b'.' => {
            let bytes = text.as_bytes();
            let between_digits = bytes.iter().enumerate().all(|(i, &b)| {
                b != b'_'
                    || (i > 0 && bytes[i - 1].is_ascii_digit() && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
            });
            if between_digits { float(&plain) } else { None }
        }
        b'0'..=b'9' | b'+' | b'-' => {
            let negative = plain.starts_with('-');
            let signed = plain.starts_with(['+', '-']);
            let unsigned = plain.strip_prefix(['+', '-']).unwrap_or(&plain);
            let (radix, digits) = match unsigned.get(..2) {
                Some("0x" | "0X") => (16, &unsigned[2..]),
                Some("0o" | "0O") => (8, &unsigned[2..]),
                Some("0b" | "0B") => (2, &unsigned[2..]),
                _ if unsigned.len() > 1 && unsigned.starts_with('0') => (8, &unsigned[1..]),
                _ => (10, unsigned),
            };
            if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) {
                // Go's ParseInt, then ParseUint (which takes no sign).
                if let Ok(n) = u64::from_str_radix(digits, radix) {
                    if negative && n <= 1 << 63 {
                        return Some(format!("-{n}"));
                    }
                    if !negative && (n <= i64::MAX as u64 || !signed) {
                        return Some(n.to_string());
                    }
                    // `+0x…`, `+0o…` or `+0b…` past int64: ParseInt overflows and
                    // ParseUint takes no sign, so Go reads text; serde_yaml_ng a u64.
                    if !negative && unsigned.as_bytes().get(1).is_some_and(u8::is_ascii_alphabetic) {
                        return Some(format!("'{text}'"));
                    }
                }
            }
            if let Some(f) = float(&plain) {
                return Some(f);
            }
            // Go's last resort: `0b` or `0o` then ParseInt of the rest, which takes a
            // sign (`0b-1` is -1), then ParseUint.
            let (radix, rest) = match plain.get(..2)? {
                "0b" => (2, &plain[2..]),
                "0o" => (8, &plain[2..]),
                _ => return None,
            };
            let n = i64::from_str_radix(rest, radix).map(|n| n.to_string());
            let unsigned = || {
                (!rest.starts_with('+'))
                    .then(|| u64::from_str_radix(rest, radix).ok())
                    .flatten()
            };
            n.ok().or_else(|| unsigned().map(|n| n.to_string()))
        }
        _ => None,
    }
}

/// `s` as a float when it has yaml.v3's float syntax and Go parses it in range.
fn go_yaml_float(s: &str) -> Option<f64> {
    let digits = |s: &str| s.len() - s.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let rest = s.strip_prefix(['+', '-']).unwrap_or(s);
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let mantissa_ok = match mantissa.split_once('.') {
        Some(("", frac)) => !frac.is_empty() && digits(frac) == frac.len(),
        Some((int, frac)) => !int.is_empty() && digits(int) == int.len() && digits(frac) == frac.len(),
        None => !mantissa.is_empty() && digits(mantissa) == mantissa.len(),
    };
    let exponent_ok = exponent.is_none_or(|e| {
        let e = e.strip_prefix(['+', '-']).unwrap_or(e);
        !e.is_empty() && digits(e) == e.len()
    });
    if !(mantissa_ok && exponent_ok) {
        return None;
    }
    s.parse::<f64>().ok().filter(|f| f.is_finite())
}

/// yaml.v3's reading of a plain integer beyond int64 and uint64 that serde_yaml_ng
/// refuses (one that fits u128, or i128 when negative, and is not a decimal with a
/// leading zero), written so that serde_yaml_ng reads the same: a decimal one as its
/// float, any other quoted. A value with a `+` past int64 reads so too: Go's ParseUint
/// takes no sign, where serde_yaml_ng reads a u64. `None` for any other scalar, which
/// serde_yaml_ng reads.
fn go_big_integer(text: &str, key: bool) -> Option<String> {
    let negative = text.starts_with('-');
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (radix, digits) = match unsigned.get(..2) {
        Some("0x" | "0X") => (16, &unsigned[2..]),
        Some("0o" | "0O") => (8, &unsigned[2..]),
        Some("0b" | "0B") => (2, &unsigned[2..]),
        _ => (10, unsigned),
    };
    if digits.is_empty() || (radix == 10 && digits.len() > 1 && digits.starts_with('0')) {
        return None;
    }
    let magnitude = u128::from_str_radix(digits, radix).ok()?;
    if negative && magnitude > 1 << 127 {
        return None;
    }
    let fits = if negative {
        i64::from_str_radix(&format!("-{digits}"), radix).is_ok()
    } else if text.starts_with('+') && !key {
        i64::from_str_radix(digits, radix).is_ok()
    } else {
        u64::from_str_radix(digits, radix).is_ok()
    };
    if fits {
        return None;
    }
    Some(if radix == 10 {
        format!("{:e}", text.parse::<f64>().ok()?)
    } else {
        format!("'{text}'")
    })
}

/// A config text with its tagged scalars as yaml.v3 decodes them (`!!binary` values
/// base64-decoded, aliases of them included), merges not yet expanded. The management
/// document reads config text through here and the loader through [`config_value`], so
/// a view or a save candidate sees the tagged values the loader sees.
pub fn yaml_value(text: &str) -> anyhow::Result<Value> {
    let mut value = parse_yaml(text)?;
    timestamp::refuse_wide_offsets(&value)?;
    binary::decode(text, &mut value, None)?;
    Ok(value)
}

/// [`yaml_value`] as Go's typed decode reads it into the config: a plain scalar in a Go
/// string setting is its text (`1.50`, `0x1F`, `true`), where serde_yaml_ng reads a
/// number or boolean. The management views keep [`yaml_value`]'s YAML types, as Go's
/// read the file's nodes.
pub fn config_value(text: &str) -> anyhow::Result<Value> {
    let mut value = parse_yaml(text)?;
    timestamp::refuse_wide_offsets(&value)?;
    binary::decode(text, &mut value, Some(&[]))?;
    Ok(value)
}

/// yaml.v3's error for a merge value that is not a mapping or a list of mappings.
pub(super) const MERGE_NOT_MAPS: &str = "yaml: map merge requires map or sequence of maps as the value";

/// Go `expandConfigAliases` plus yaml.v3's merge rules: `<<` keys expand bottom-up
/// (nested merges first); explicit keys win, then earlier merged mappings. A merge
/// value that is not a mapping or a list of mappings is yaml.v3's decode error, even in
/// a merge source an explicit key or an earlier source shadows, which yaml.v3 never
/// decodes.
/// (Aliases are already expanded by the parser.) The parsed value no longer says whether
/// a key was quoted or a merge operand an alias, so [`yaml_value`] refuses a quoted
/// `<<` key (yaml.v3 reads it as a plain key) and fails an alias of a sequence as a
/// merge operand. A JSON management body, which is not read through it, keeps `<<`
/// literal until the completed candidate is expanded, as Go's save ends up writing it plain.
pub fn expand_merges(value: &mut Value) -> anyhow::Result<()> {
    match value {
        Value::Mapping(map) => {
            for (_, child) in map.iter_mut() {
                expand_merges(child)?;
            }
            if let Some(merge) = map.shift_remove("<<") {
                let sources: Vec<Mapping> = match untagged(merge) {
                    Value::Mapping(m) => vec![m],
                    Value::Sequence(items) => items
                        .into_iter()
                        .map(|item| match untagged(item) {
                            Value::Mapping(m) => Ok(m),
                            _ => Err(anyhow::anyhow!(MERGE_NOT_MAPS)),
                        })
                        .collect::<anyhow::Result<_>>()?,
                    _ => bail!(MERGE_NOT_MAPS),
                };
                for source in sources {
                    for (key, item) in source {
                        map.entry(key).or_insert(item);
                    }
                }
            }
        }
        Value::Sequence(items) => {
            for item in items {
                expand_merges(item)?;
            }
        }
        Value::Tagged(tagged) => expand_merges(&mut tagged.value)?,
        _ => {}
    }
    Ok(())
}

/// A merge operand without its local tags: yaml.v3 merges a tagged mapping by its kind.
fn untagged(value: Value) -> Value {
    match value {
        Value::Tagged(tagged) => untagged(tagged.value),
        other => other,
    }
}

#[cfg(test)]
mod tests;
