// Source: prep-cook/cooker 546ca49d crates/ck-core/src/registry/dynamic.rs (`wildcard`
// :511-545 and its test), by way of cooker-next ck-provider's registry, which re-exports it.
//! Go `matchWildcard`: `*` matches any run of characters, a pattern without `*` matches only
//! itself and an empty pattern matches nothing. Callers lowercase both sides.

/// Go `matchWildcard` (lowercased inputs).
pub fn wildcard(pattern: &str, value: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    if !pattern.contains('*') {
        return pattern == value;
    }
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut value = value;
    let first = parts[0];
    if !first.is_empty() {
        let Some(rest) = value.strip_prefix(first) else {
            return false;
        };
        value = rest;
    }
    let last = parts[parts.len() - 1];
    if !last.is_empty() {
        let Some(rest) = value.strip_suffix(last) else {
            return false;
        };
        value = rest;
    }
    for segment in &parts[1..parts.len() - 1] {
        if segment.is_empty() {
            continue;
        }
        match value.find(segment) {
            Some(i) => value = &value[i + segment.len()..],
            None => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_matches_go() {
        for (p, v, ok) in [
            ("a*c", "abc", true),
            ("a*c", "ab", false),
            ("*", "x", true),
            ("a**b", "ab", true),
            ("x", "x", true),
            ("*mid*", "a-mid-b", true),
            ("a*b*c", "acb", false),
        ] {
            assert_eq!(wildcard(p, v), ok, "{p} {v}");
        }
    }
}
