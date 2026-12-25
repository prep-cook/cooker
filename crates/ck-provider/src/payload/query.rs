//! Query path segments and query matching.

use super::*;

pub(super) fn join(path: &str, part: &str) -> String {
    match (path.is_empty(), part.is_empty()) {
        (true, _) => part.to_owned(),
        (_, true) => path.to_owned(),
        _ => format!("{path}.{part}"),
    }
}

/// Splits on `.` outside parentheses and quotes; `\` escapes the next byte.
pub(super) fn split_path(path: &str) -> Vec<&str> {
    let bytes = path.as_bytes();
    let (mut parts, mut start, mut depth, mut quote, mut escaped) = (Vec::new(), 0, 0usize, 0u8, false);
    for (i, &c) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth = depth.saturating_sub(1);
        } else if c == b'.' && depth == 0 {
            parts.push(&path[start..i]);
            start = i + 1;
        }
    }
    parts.push(&path[start..]);
    parts
}

/// `#(query)` or `#(query)#` → the query and whether all matches are wanted.
pub(super) fn query_part(part: &str) -> Option<(&str, bool)> {
    if !part.starts_with("#(") {
        return None;
    }
    let bytes = part.as_bytes();
    let (mut quote, mut escaped, mut depth) = (0u8, false, 1usize);
    let mut close = None;
    for (i, &c) in bytes.iter().enumerate().skip(2) {
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if c == b'(' {
            depth += 1;
        } else if c == b')' {
            depth -= 1;
            if depth == 0 {
                close = Some(i);
                break;
            }
        }
    }
    let close = close?;
    let suffix = &part[close + 1..];
    (suffix.is_empty() || suffix == "#").then(|| (part[2..close].trim(), suffix == "#"))
}

/// Splits on `operator` outside quotes.
pub(super) fn split_logical<'q>(query: &'q str, operator: &str) -> Vec<&'q str> {
    let bytes = query.as_bytes();
    let (mut parts, mut start, mut quote, mut escaped) = (Vec::new(), 0, 0u8, false);
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        if escaped {
            escaped = false;
        } else if c == b'\\' {
            escaped = true;
        } else if quote != 0 {
            if c == quote {
                quote = 0;
            }
        } else if c == b'"' || c == b'\'' {
            quote = c;
        } else if bytes[i..].starts_with(operator.as_bytes()) {
            parts.push(query[start..i].trim());
            i += operator.len();
            start = i;
            continue;
        }
        i += 1;
    }
    parts.push(query[start..].trim());
    parts
}

/// Go `payloadQueryMatches`: `||` of `&&` of gjson query terms, each evaluated on the
/// item wrapped in a one-element array.
pub(super) fn query_matches(item: &Res<'_>, query: &str) -> bool {
    split_logical(query, "||").into_iter().any(|or| {
        let terms = split_logical(or, "&&");
        !terms.is_empty()
            && terms.into_iter().all(|term| {
                let term = term.trim();
                if term.is_empty() || item.raw().is_empty() {
                    return false;
                }
                // gjson.GetBytes("[item]", "#("+term+")").Exists(): the one element is
                // the item. An unbalanced term leaves gjson an empty query, which is
                // `Query::default()` (tests/query.rs checks both against Go).
                json::parse_query(format!("#({term})").as_bytes())
                    .map(|(query, _)| query)
                    .unwrap_or_default()
                    .matches_raw(item.raw())
            })
    })
}
