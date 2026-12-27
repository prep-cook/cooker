//! Setting and deleting values by path.

use super::*;

// ---------------------------------------------------------------------------------------
// Editing (sjson)

pub(super) struct PathPart {
    pub(super) part: Vec<u8>,
    pub(super) gpart: Vec<u8>,
    pub(super) force: bool,
}

fn simple_char(c: u8) -> bool {
    !matches!(c, b'|' | b'#' | b'@' | b'*' | b'?')
}

/// sjson.parsePath for the whole path; `None` when any component is not simple.
pub(super) fn split_path(path: &[u8]) -> Option<Vec<PathPart>> {
    let mut parts = vec![];
    let mut path = path;
    loop {
        let mut r = PathPart {
            part: vec![],
            gpart: vec![],
            force: false,
        };
        if path.first() == Some(&b':') {
            r.force = true;
            path = &path[1..];
        }
        let mut more = None;
        let mut i = 0;
        let mut done = false;
        while i < path.len() {
            if path[i] == b'.' {
                r.part = path[..i].to_vec();
                r.gpart = path[..i].to_vec();
                more = Some(&path[i + 1..]);
                done = true;
                break;
            }
            if !simple_char(path[i]) {
                return None;
            }
            if path[i] == b'\\' {
                let mut epart = path[..i].to_vec();
                let mut gpart = path[..i + 1].to_vec();
                i += 1;
                if i < path.len() {
                    epart.push(path[i]);
                    gpart.push(path[i]);
                    i += 1;
                    while i < path.len() {
                        if path[i] == b'\\' {
                            gpart.push(b'\\');
                            i += 1;
                            if i < path.len() {
                                epart.push(path[i]);
                                gpart.push(path[i]);
                            }
                            i += 1;
                            continue;
                        } else if path[i] == b'.' {
                            more = Some(&path[i + 1..]);
                            break;
                        } else if !simple_char(path[i]) {
                            return None;
                        }
                        epart.push(path[i]);
                        gpart.push(path[i]);
                        i += 1;
                    }
                }
                r.part = epart;
                r.gpart = gpart;
                done = true;
                break;
            }
            i += 1;
        }
        if !done {
            r.part = path.to_vec();
            r.gpart = path.to_vec();
        }
        parts.push(r);
        match more {
            Some(rest) => path = rest,
            None => return Some(parts),
        }
    }
}

fn must_marshal(s: &[u8]) -> bool {
    s.iter()
        .any(|&c| !(b' '..=0x7f).contains(&c) || c == b'"' || c == b'\\')
}

/// The bytes sjson writes for a string value (`SetBytes` with a string).
pub fn stringify(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + 2);
    append_stringify(&mut out, s);
    out
}

pub(super) fn append_stringify(buf: &mut Vec<u8>, s: &[u8]) {
    if must_marshal(s) {
        marshal_str(buf, s, true);
    } else {
        buf.push(b'"');
        buf.extend_from_slice(s);
        buf.push(b'"');
    }
}

/// sjson's atoui accumulates into Go's signed int, so huge indexes wrap negative.
pub(super) fn atoui(p: &PathPart) -> (isize, bool) {
    if p.force || !p.part.iter().all(u8::is_ascii_digit) {
        return (0, false);
    }
    (
        p.part
            .iter()
            .fold(0isize, |n, c| n.wrapping_mul(10).wrapping_add(isize::from(c - b'0'))),
        true,
    )
}

/// The most `null`s one edit puts before a new array element. The recorded sjson edits pad at
/// most 5; without a limit an object key such as `999999999`, read as an index, writes 5 GB.
const MAX_PADDING: isize = 16;

/// appendRepeat: `n` nulls, none for a negative count, and an error past [`MAX_PADDING`].
fn pad(buf: &mut Vec<u8>, null: &[u8], n: isize) -> Result<(), SetError> {
    if n > MAX_PADDING {
        return Err(SetError::Invalid(format!("cannot pad an array with {n} nulls")));
    }
    for _ in 0..n {
        buf.extend_from_slice(null);
    }
    Ok(())
}

pub(super) fn append_build(
    buf: &mut Vec<u8>,
    array: bool,
    paths: &[PathPart],
    raw: &[u8],
    stringify: bool,
) -> Result<(), SetError> {
    if !array {
        append_stringify(buf, &paths[0].part);
        buf.push(b':');
    }
    if paths.len() > 1 {
        let (n, numeric) = atoui(&paths[1]);
        if numeric || (!paths[1].force && paths[1].part == b"-1") {
            buf.push(b'[');
            pad(buf, b"null,", n)?;
            append_build(buf, true, &paths[1..], raw, stringify)?;
            buf.push(b']');
        } else {
            buf.push(b'{');
            append_build(buf, false, &paths[1..], raw, stringify)?;
            buf.push(b'}');
        }
    } else if stringify {
        append_stringify(buf, raw);
    } else {
        buf.extend_from_slice(raw);
    }
    Ok(())
}

/// sjson's deleteTailItem: the length the prefix keeps once its last item goes, and whether
/// the item's trailing comma goes instead of a leading one.
pub(super) fn delete_tail_item(buf: &[u8]) -> (usize, bool) {
    let mut i = buf.len() as isize - 1;
    while i >= 0 {
        match buf[i as usize] {
            b'[' => return (buf.len(), true),
            b',' => return (i as usize, false),
            b':' => {
                i -= 1;
                while i >= 0 {
                    if buf[i as usize] == b'"' {
                        i -= 1;
                        while i >= 0 {
                            if buf[i as usize] == b'"' {
                                i -= 1;
                                if i >= 0 && buf[i as usize] == b'\\' {
                                    // Go's `continue` also runs the loop's `i--`.
                                    i -= 2;
                                    continue;
                                }
                                while i >= 0 {
                                    match buf[i as usize] {
                                        b'{' => return (i as usize + 1, true),
                                        b',' => return (i as usize, false),
                                        _ => {}
                                    }
                                    i -= 1;
                                }
                            }
                            i -= 1;
                        }
                        break;
                    }
                    i -= 1;
                }
                return (buf.len(), false);
            }
            _ => {}
        }
        i -= 1;
    }
    (buf.len(), false)
}

pub(super) enum SetError {
    NoChange,
    /// An sjson error, with sjson's message.
    Invalid(String),
}

fn append_raw_paths(
    buf: &mut Vec<u8>,
    jstr: &[u8],
    paths: &[PathPart],
    raw: &[u8],
    stringify: bool,
    del: bool,
) -> Result<(), SetError> {
    let mut res = None;
    if del && paths[0].part == b"-1" && !paths[0].force {
        let count = get(jstr, "#");
        if count.int() > 0 {
            res = Some(get(jstr, &(count.int() - 1).to_string()));
        }
    }
    let res = res.unwrap_or_else(|| get(jstr, &paths[0].gpart));
    if res.index > 0 {
        let end = res.index + res.raw.len();
        if paths.len() > 1 {
            buf.extend_from_slice(&jstr[..res.index]);
            append_raw_paths(buf, &res.raw, &paths[1..], raw, stringify, del)?;
            buf.extend_from_slice(&jstr[end..]);
            return Ok(());
        }
        buf.extend_from_slice(&jstr[..res.index]);
        let mut exidx = 0;
        if del {
            let (keep, item) = delete_tail_item(buf);
            buf.truncate(keep);
            if item {
                for (j, &c) in jstr[end..].iter().enumerate() {
                    if c <= b' ' {
                        continue;
                    }
                    if c == b',' {
                        exidx = j + 1;
                    }
                    break;
                }
            }
        } else if stringify {
            append_stringify(buf, raw);
        } else {
            buf.extend_from_slice(raw);
        }
        buf.extend_from_slice(&jstr[end + exidx..]);
        return Ok(());
    }
    if del {
        return Err(SetError::NoChange);
    }
    let (n, numeric) = atoui(&paths[0]);
    let mut jstr = jstr;
    if jstr.iter().all(|&c| c <= b' ') {
        jstr = if numeric { b"[]" } else { b"{}" };
    }
    let mut jsres = parse(jstr);
    if jsres.kind != Kind::Json {
        jstr = if numeric { b"[]" } else { b"{}" };
        jsres = parse(jstr);
    }
    let jraw = &jsres.raw[..];
    let comma = jraw[1..]
        .iter()
        .find(|&&c| c > b' ')
        .is_some_and(|&c| c != b'}' && c != b']');
    match jraw[0] {
        b'{' => {
            let end = (1..jraw.len()).rev().find(|&e| jraw[e] == b'}').unwrap_or(0);
            buf.extend_from_slice(&jraw[..end]);
            if comma {
                buf.push(b',');
            }
            append_build(buf, false, paths, raw, stringify)?;
            buf.push(b'}');
            Ok(())
        }
        _ => {
            if !numeric {
                if paths[0].part == b"-1" && !paths[0].force {
                    let trimmed = trim_ws(jraw);
                    let trimmed = trimmed.strip_suffix(b"]").unwrap_or(trimmed);
                    buf.extend_from_slice(trimmed);
                    if comma {
                        buf.push(b',');
                    }
                    append_build(buf, true, paths, raw, stringify)?;
                    buf.push(b']');
                    return Ok(());
                }
                return Err(SetError::Invalid(format!(
                    "cannot set array element for non-numeric key '{}'",
                    String::from_utf8_lossy(&paths[0].part)
                )));
            }
            buf.push(b'[');
            let items = jsres.array();
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    buf.push(b',');
                }
                buf.extend_from_slice(&item.raw);
            }
            if items.is_empty() {
                pad(buf, b"null,", n)?;
            } else {
                pad(buf, b",null", n.wrapping_sub(items.len() as isize))?;
                if comma {
                    buf.push(b',');
                }
            }
            append_build(buf, true, paths, raw, stringify)?;
            buf.push(b']');
            Ok(())
        }
    }
}

pub(super) fn trim_ws(s: &[u8]) -> &[u8] {
    let start = s.iter().position(|&c| c > b' ').unwrap_or(s.len());
    let end = s.iter().rposition(|&c| c > b' ').map_or(start, |e| e + 1);
    &s[start..end]
}

pub(super) fn set_impl(jstr: &[u8], path: &[u8], raw: &[u8], stringify: bool, del: bool) -> Result<Vec<u8>, SetError> {
    if path.is_empty() {
        return Err(SetError::Invalid("path cannot be empty".into()));
    }
    let Some(paths) = split_path(path) else {
        if del {
            return Err(SetError::Invalid("cannot delete value from a complex path".into()));
        }
        return set_complex(jstr, path, raw, stringify);
    };
    let mut buf = Vec::with_capacity(jstr.len() + raw.len() + path.len() + 8);
    append_raw_paths(&mut buf, jstr, &paths, raw, stringify, del)?;
    // Sized for an insertion: replacing a large value (a request's messages or system)
    // leaves the old value's length unused, often in what becomes the next document.
    // One shrinking `realloc`, only for those.
    if buf.capacity() - buf.len() > (4 << 10).max(buf.len() / 8) {
        buf.shrink_to_fit();
    }
    Ok(buf)
}

fn set_complex(jstr: &[u8], path: &[u8], raw: &[u8], stringify: bool) -> Result<Vec<u8>, SetError> {
    let res = get(jstr, path);
    if !res.exists() || (res.index == 0 && res.indexes.as_ref().is_none_or(Vec::is_empty)) {
        return Err(SetError::NoChange);
    }
    let mut out = jstr.to_vec();
    let replace = |out: &mut Vec<u8>, index: usize, len: usize| {
        let mut next = out[..index].to_vec();
        if stringify {
            append_stringify(&mut next, raw);
        } else {
            next.extend_from_slice(raw);
        }
        next.extend_from_slice(&out[index + len..]);
        *out = next;
    };
    if res.index != 0 {
        replace(&mut out, res.index, res.raw.len());
    }
    if let Some(indexes) = res.indexes.as_ref().filter(|i| !i.is_empty()) {
        let mut values = vec![];
        res.each(|_, v| {
            values.push(v.raw.len());
            true
        });
        if values.len() != indexes.len() {
            return Err(SetError::NoChange);
        }
        let mut pairs: Vec<(usize, usize)> = indexes.iter().copied().zip(values).collect();
        pairs.sort_by_key(|p| std::cmp::Reverse(p.0));
        for (index, len) in pairs {
            replace(&mut out, index, len);
        }
    }
    Ok(out)
}

/// Applies an edit in place. False exactly when sjson returns an error; a no-op edit (a
/// missing delete or complex-path target) is a success, as in Go.
fn apply(out: &mut Vec<u8>, path: &[u8], raw: &[u8], stringify: bool, del: bool) -> bool {
    if let Some(applied) = splice::edit(out, path, raw, stringify, del) {
        return applied;
    }
    match set_impl(out, path, raw, stringify, del) {
        Ok(next) => {
            *out = next;
            true
        }
        Err(SetError::NoChange) => true,
        Err(SetError::Invalid(_)) => false,
    }
}

pub(super) fn checked(json: &[u8], path: &[u8], raw: &[u8], stringify: bool, del: bool) -> Result<Vec<u8>, String> {
    match set_impl(json, path, raw, stringify, del) {
        Ok(next) => Ok(next),
        Err(SetError::NoChange) => Ok(json.to_vec()),
        Err(SetError::Invalid(message)) => Err(message),
    }
}

/// `sjson.SetBytes` with a string value, returning sjson's error message.
pub fn try_set_str(json: &[u8], path: &(impl JsonPath + ?Sized), value: impl AsRef<[u8]>) -> Result<Vec<u8>, String> {
    let path = path.as_path();
    checked(json, path, value.as_ref(), true, false)
}

/// `sjson.SetRawBytes`, returning sjson's error message.
pub fn try_set_raw(json: &[u8], path: &(impl JsonPath + ?Sized), raw: impl AsRef<[u8]>) -> Result<Vec<u8>, String> {
    let path = path.as_path();
    checked(json, path, raw.as_ref(), false, false)
}

/// `sjson.DeleteBytes` when it changes the document: `None` when `path` is missing or
/// sjson would fail, so the caller keeps its document instead of a copy.
pub fn delete_changed(json: &[u8], path: &(impl JsonPath + ?Sized)) -> Option<Vec<u8>> {
    set_impl(json, path.as_path(), b"", false, true).ok()
}

/// `sjson.DeleteBytes`, returning sjson's error message.
pub fn try_delete(json: &[u8], path: &(impl JsonPath + ?Sized)) -> Result<Vec<u8>, String> {
    let path = path.as_path();
    checked(json, path, b"", false, true)
}

/// `sjson.SetBytes(out, path, string)`. Returns false when sjson would return an error
/// (the document is then unchanged), true otherwise.
pub fn set_str(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: impl AsRef<[u8]>) -> bool {
    let path = path.as_path();
    apply(out, path, value.as_ref(), true, false)
}

/// `sjson.SetRawBytes`.
pub fn set_raw(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), raw: impl AsRef<[u8]>) -> bool {
    let path = path.as_path();
    apply(out, path, raw.as_ref(), false, false)
}

/// `sjson.SetBytes` with any Go integer type.
pub fn set_int(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: i64) -> bool {
    let path = path.as_path();
    apply(out, path, value.to_string().as_bytes(), false, false)
}

/// `sjson.SetBytes` with a float64 (`strconv.FormatFloat(v, 'f', -1, 64)`).
pub fn set_f64(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: f64) -> bool {
    let path = path.as_path();
    apply(out, path, fmt_float(value).as_bytes(), false, false)
}

pub fn set_bool(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: bool) -> bool {
    let path = path.as_path();
    apply(out, path, if value { b"true" } else { b"false" }, false, false)
}

/// `sjson.SetBytes` with a `[]string`, which goes through json.Marshal and is therefore
/// always HTML-escaped.
pub fn set_strs<S: AsRef<[u8]>>(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), items: &[S]) -> bool {
    let path = path.as_path();
    apply(out, path, &quote_all(items), false, false)
}

/// `sjson.DeleteBytes`.
pub fn delete(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized)) -> bool {
    let path = path.as_path();
    apply(out, path, b"", false, true)
}

/// common.SetStringWithoutHTMLEscape: an Encoder with HTML escaping off, set raw.
pub fn set_str_no_html(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), value: impl AsRef<[u8]>) -> bool {
    let path = path.as_path();
    let mut raw = vec![];
    marshal_str(&mut raw, value.as_ref(), false);
    set_raw(out, path, raw)
}

/// common.JoinRawArray.
pub fn join<S: AsRef<[u8]>>(items: &[S]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.iter().map(|i| i.as_ref().len() + 1).sum::<usize>() + 2);
    out.push(b'[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(item.as_ref());
    }
    out.push(b']');
    out
}

/// common.SetRawArrayItems: no-op for no items, an in-place fill of an existing `[]` for
/// one item, otherwise a raw set of the joined array.
pub fn set_items<S: AsRef<[u8]>>(out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized), items: &[S]) {
    let path = path.as_path();
    if items.is_empty() {
        return;
    }
    if items.len() == 1 {
        let array = get(out, path);
        if &array.raw[..] == b"[]" && array.index + 2 <= out.len() {
            let index = array.index;
            let mut next = out[..index].to_vec();
            next.push(b'[');
            next.extend_from_slice(items[0].as_ref());
            next.push(b']');
            next.extend_from_slice(&out[index + 2..]);
            *out = next;
            return;
        }
    }
    set_raw(out, path, join(items));
}
