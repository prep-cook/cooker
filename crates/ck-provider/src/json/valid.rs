//! Validating a document as Go does.

/// Arrays and objects open at once in the deepest JSON a client or an upstream may send. The
/// ingress scanner and `gjson::valid` refuse deeper text themselves; code that recurses per
/// level before either has read its input asks [`too_deep`] first.
pub use gjson::MAX_NESTING;

/// Whether `text` nests deeper than [`MAX_NESTING`]. Brackets in strings do not count, and
/// text that is not JSON gets an answer too.
pub fn too_deep(text: &[u8]) -> bool {
    let (mut depth, mut i) = (0usize, 0);
    while let Some(&c) = text.get(i) {
        i += 1;
        match c {
            b'"' => loop {
                let rest = text.get(i..).unwrap_or_default();
                let Some(at) = memchr::memchr2(b'"', b'\\', rest) else {
                    return false;
                };
                i += at + 1;
                if rest[at] == b'"' {
                    break;
                }
                // The escaped byte.
                i += 1;
            },
            b'{' | b'[' => {
                depth += 1;
                if depth > MAX_NESTING {
                    return true;
                }
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

/// gjson.Valid.
/// encoding/json `Valid`: gjson's grammar check plus encoding/json's nesting limit of
/// 10000 arrays and objects.
pub fn std_valid(data: &[u8]) -> bool {
    if !valid(data) {
        return false;
    }
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for &c in data {
        if in_string {
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        match c {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                if depth > 10_000 {
                    return false;
                }
            }
            b'}' | b']' => depth -= 1,
            _ => {}
        }
    }
    true
}

/// The first index at or after `i` holding a byte a JSON string scan must look at (a
/// control character, `"` or `\\`), or `d.len()`: memchr2 finds the next `"` or `\\`,
/// then one vectorised pass looks for a control character before it.
fn skip_plain(d: &[u8], i: usize) -> usize {
    let rest = &d[i.min(d.len())..];
    let end = memchr::memchr2(b'"', b'\\', rest).unwrap_or(rest.len());
    let span = &rest[..end];
    // No early exit, so the check vectorises; the position is only needed on failure.
    if span.iter().fold(false, |any, &b| any | (b < b' ')) {
        return i + span.iter().position(|&b| b < b' ').unwrap_or(end);
    }
    i + end
}

pub fn valid(data: &[u8]) -> bool {
    fn ws(c: u8) -> bool {
        matches!(c, b' ' | b'\t' | b'\n' | b'\r')
    }
    /// One value starting at or after `i` (leading white space allowed). Containers are
    /// tracked on an explicit stack: gjson recurses, which Go's growable stacks absorb but
    /// a fixed native stack does not.
    fn any(d: &[u8], mut i: usize) -> Option<usize> {
        #[derive(Clone, Copy)]
        enum Container {
            Object,
            Array,
        }
        let mut stack: Vec<Container> = vec![];
        'value: loop {
            while i < d.len() && ws(d[i]) {
                i += 1;
            }
            i = match *d.get(i)? {
                b'{' => {
                    let at = skip_to(d, i + 1, b"}\"")?;
                    if d[at] == b'}' {
                        at + 1
                    } else {
                        stack.push(Container::Object);
                        i = string(d, at + 1)?;
                        i = skip_to(d, i, b":")? + 1;
                        continue 'value;
                    }
                }
                b'[' => {
                    let mut at = i + 1;
                    while at < d.len() && ws(d[at]) {
                        at += 1;
                    }
                    if *d.get(at)? == b']' {
                        at + 1
                    } else {
                        stack.push(Container::Array);
                        i = at;
                        continue 'value;
                    }
                }
                b'"' => string(d, i + 1)?,
                b'-' | b'0'..=b'9' => number(d, i + 1)?,
                b't' => lit(d, i + 1, b"rue")?,
                b'f' => lit(d, i + 1, b"alse")?,
                b'n' => lit(d, i + 1, b"ull")?,
                _ => return None,
            };
            // A value ended at `i`: close every container it completes.
            loop {
                match stack.last() {
                    None => return Some(i),
                    Some(Container::Object) => {
                        i = skip_to(d, i, b",}")?;
                        if d[i] == b'}' {
                            i += 1;
                            stack.pop();
                            continue;
                        }
                        i = skip_to(d, i + 1, b"\"")?;
                        i = string(d, i + 1)?;
                        i = skip_to(d, i, b":")? + 1;
                        continue 'value;
                    }
                    Some(Container::Array) => {
                        i = skip_to(d, i, b",]")?;
                        if d[i] == b']' {
                            i += 1;
                            stack.pop();
                            continue;
                        }
                        i += 1;
                        continue 'value;
                    }
                }
            }
        }
    }
    fn lit(d: &[u8], i: usize, rest: &[u8]) -> Option<usize> {
        d.get(i..i + rest.len()).filter(|s| *s == rest).map(|_| i + rest.len())
    }
    fn skip_to(d: &[u8], mut i: usize, want: &[u8]) -> Option<usize> {
        while i < d.len() {
            if ws(d[i]) {
                i += 1;
            } else if want.contains(&d[i]) {
                return Some(i);
            } else {
                return None;
            }
        }
        None
    }
    fn string(d: &[u8], mut i: usize) -> Option<usize> {
        while i < d.len() {
            i = skip_plain(d, i);
            let Some(&c) = d.get(i) else { break };
            match c {
                c if c < b' ' => return None,
                b'\\' => {
                    i += 1;
                    match *d.get(i)? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            for _ in 0..4 {
                                i += 1;
                                if !d.get(i)?.is_ascii_hexdigit() {
                                    return None;
                                }
                            }
                        }
                        _ => return None,
                    }
                }
                b'"' => return Some(i + 1),
                _ => {}
            }
            i += 1;
        }
        None
    }
    fn number(d: &[u8], i: usize) -> Option<usize> {
        let mut i = i - 1;
        if d[i] == b'-' {
            i += 1;
            if !d.get(i)?.is_ascii_digit() {
                return None;
            }
        }
        if d[i] == b'0' {
            i += 1;
        } else {
            while i < d.len() && d[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i == d.len() {
            return Some(i);
        }
        if d[i] == b'.' {
            i += 1;
            if !d.get(i)?.is_ascii_digit() {
                return None;
            }
            while i < d.len() && d[i].is_ascii_digit() {
                i += 1;
            }
        }
        if i == d.len() {
            return Some(i);
        }
        if d[i] == b'e' || d[i] == b'E' {
            i += 1;
            if matches!(d.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            if !d.get(i)?.is_ascii_digit() {
                return None;
            }
            while i < d.len() && d[i].is_ascii_digit() {
                i += 1;
            }
        }
        Some(i)
    }
    let mut i = 0;
    while i < data.len() && ws(data[i]) {
        i += 1;
    }
    if i == data.len() {
        return false;
    }
    match any(data, i) {
        Some(end) => data[end..].iter().all(|&c| ws(c)),
        None => false,
    }
}
