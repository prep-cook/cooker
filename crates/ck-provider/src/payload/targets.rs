//! Resolving rule paths to their targets.

use super::*;

/// Go `buildPayloadPath`.
pub(super) fn build_path(root: &str, path: &str) -> String {
    let (r, p) = (root.trim(), path.trim());
    if r.is_empty() {
        return p.to_owned();
    }
    if p.is_empty() {
        return r.to_owned();
    }
    format!("{r}.{}", p.strip_prefix('.').unwrap_or(p))
}

/// Go `payloadRuleTargetsPath`.
pub(super) fn targets_path(path: &str, tracked: &str) -> bool {
    !tracked.is_empty()
        && !path.is_empty()
        && (path == tracked || path.starts_with(&format!("{tracked}.")) || tracked.starts_with(&format!("{path}.")))
}

/// A resolved rule path. When the path went through a `#(...)` query, `elem` is the byte
/// range (in the body it was resolved against) of the array element the last query
/// selected, `rest` the path inside that element, `array` the range of the array holding
/// it, and `base` and `index` the array's path and the element's position in it.
pub(super) struct Target {
    pub(super) path: String,
    local: Option<Local>,
}

#[derive(Clone)]
pub(super) struct Local {
    /// The route from the body's root to the element has one candidate at every level,
    /// so reading inside the element finds what gjson finds from the root.
    unique: bool,
    pub(super) elem: (usize, usize),
    /// The element is an object or array; a path inside a scalar reads nothing.
    container: bool,
    pub(super) rest: String,
    pub(super) array: (usize, usize),
    pub(super) base: String,
    pub(super) index: usize,
}

/// A path part gjson and sjson read the same at any depth: a plain key or index. A
/// leading `:` is a key to gjson but forces an object key in sjson.
pub(super) fn plain(part: &str) -> bool {
    !part.is_empty() && !part.bytes().any(|c| b"|@*?#\\!=<>%:".contains(&c))
}

/// Where a plain path leads in `doc`, when gjson cannot read it differently.
pub(super) enum Route<'d> {
    /// No candidate at some level, so gjson finds nothing either.
    Missing,
    /// The value's bytes, a slice of `doc`.
    Found(&'d [u8]),
    /// A part that is not plain, a duplicate key (gjson tries each in turn), or a
    /// part an array does not read as a plain index: read the full path from the root.
    Ambiguous,
}

/// Walks `path` through `doc` one level at a time, visiting each container on the route
/// once. An empty path is the document.
pub(super) fn route<'d>(doc: &'d [u8], path: &str) -> Route<'d> {
    let mut cur = doc;
    if path.is_empty() {
        return Route::Found(cur);
    }
    for part in path.split('.') {
        if !plain(part) {
            return Route::Ambiguous;
        }
        let value = json::parse(cur);
        let mut found = None;
        let mut ambiguous = false;
        match value.raw().first() {
            Some(b'{') => value.each(|k, v| {
                if *k.bytes() == *part.as_bytes() {
                    ambiguous |= found.is_some();
                    found = Some(v);
                }
                !ambiguous
            }),
            Some(b'[') => {
                if !part.bytes().all(|c| c.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
                    return Route::Ambiguous;
                }
                // gjson's parseUint wraps past u64::MAX; the full-path read does too.
                let Ok(i) = part.parse::<usize>() else {
                    return Route::Ambiguous;
                };
                found = value.array().into_iter().nth(i);
            }
            _ => return Route::Missing,
        }
        if ambiguous {
            return Route::Ambiguous;
        }
        let Some(v) = found else { return Route::Missing };
        // Indexes count from the start of `cur`.
        match cur.get(v.index..v.index + v.raw().len()) {
            Some(bytes) if bytes == v.raw() => cur = bytes,
            _ => return Route::Ambiguous,
        }
    }
    Route::Found(cur)
}

/// Go `resolvePayloadRulePaths`: `#(query)` and `#(query)#` segments become the matching
/// array indexes; other paths are used as written. Arrays are read inside the element
/// the previous query selected, so a nested query reads each element once.
pub(super) fn resolve_targets(payload: &[u8], path: &str) -> Vec<Target> {
    let path = path.trim();
    if path.is_empty() {
        return Vec::new();
    }
    if !path.contains("#(") {
        return vec![Target {
            path: path.to_owned(),
            local: None,
        }];
    }
    let mut targets = vec![Target {
        path: String::new(),
        local: None,
    }];
    for part in split_path(path) {
        let Some((query, all)) = query_part(part) else {
            for t in &mut targets {
                t.path = join(&t.path, part);
                if let Some(local) = &mut t.local {
                    local.rest = join(&local.rest, part);
                }
            }
            continue;
        };
        let mut next = Vec::new();
        for t in &targets {
            // Read the array inside the element the previous query selected only when
            // gjson's search from the root could not go anywhere else: every part is
            // plain and every level on the route has one candidate. Otherwise (a
            // wildcard or duplicate key before it) gjson moves on to the next candidate
            // when the rest is missing, so read the full path from the root.
            let routed = match &t.local {
                Some(l) if l.unique && (l.rest.is_empty() || l.container) => {
                    route(&payload[l.elem.0..l.elem.1], &l.rest)
                }
                Some(_) => Route::Ambiguous,
                None => route(payload, &t.path),
            };
            let (array, offset, unique) = match routed {
                Route::Missing => continue,
                Route::Found(bytes) => {
                    let offset = bytes.as_ptr() as usize - payload.as_ptr() as usize;
                    (json::parse(bytes), offset, true)
                }
                Route::Ambiguous if t.path.is_empty() => (json::parse(payload), 0, false),
                Route::Ambiguous => (json::get(payload, &t.path), 0, false),
            };
            if !array.is_array() {
                continue;
            }
            let located = matches!(array.raw, std::borrow::Cow::Borrowed(_))
                && payload.get(offset + array.index..offset + array.index + array.raw().len()) == Some(array.raw());
            for (index, item) in array.array().iter().enumerate() {
                if !query_matches(item, query) {
                    continue;
                }
                let start = offset + item.index;
                let path = join(&t.path, &index.to_string());
                let local =
                    (located && payload.get(start..start + item.raw().len()) == Some(item.raw())).then(|| Local {
                        unique,
                        elem: (start, start + item.raw().len()),
                        container: matches!(item.raw().first(), Some(b'{' | b'[')),
                        rest: String::new(),
                        array: (offset + array.index, offset + array.index + array.raw().len()),
                        base: t.path.clone(),
                        index,
                    });
                next.push(Target { path, local });
                if !all {
                    break;
                }
            }
        }
        targets = next;
        if targets.is_empty() {
            return targets;
        }
    }
    targets
}

/// Which element-local targets a batch takes.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    /// Whole elements only (filters that delete elements).
    Delete,
    /// Paths inside elements only (filters that delete fields).
    Fields,
    /// Whole elements and paths inside elements (setters and reads).
    Any,
}

/// Element-local targets, in body order and disjoint, when the edit of each touches only
/// its own element; `None` when the edits must run one by one on the whole body.
pub(super) fn locals(targets: &[Target], mode: Mode) -> Option<Vec<&Local>> {
    if targets.len() < 2 {
        return None;
    }
    let mut out: Vec<&Local> = Vec::with_capacity(targets.len());
    for t in targets {
        let l = t.local.as_ref()?;
        let whole = l.rest.is_empty();
        let fits = match mode {
            Mode::Delete => whole,
            Mode::Fields => !whole,
            Mode::Any => true,
        };
        // The whole resolved path must be plain: sjson refuses a complex path (a
        // wildcard before the query included) on the whole body. A path inside a
        // scalar reads nothing in gjson, while the scalar's own bytes may parse.
        if !fits || !l.unique || !(whole || l.container) || !t.path.split('.').all(plain) {
            return None;
        }
        // sjson's delete reads an unforced `-1` key as the last element (`Get("#")`),
        // even in an object, so a delete under one may land outside this element.
        if mode != Mode::Any && l.base.split('.').any(|p| p == "-1") {
            return None;
        }
        if out.last().is_some_and(|prev| prev.elem.1 > l.elem.0) {
            return None;
        }
        out.push(l);
    }
    Some(out)
}

/// `gjson.GetBytes(doc, path)`, where an empty path (a whole element) is the document.
pub(super) fn get_at<'d>(doc: &'d [u8], path: &str) -> Res<'d> {
    if path.is_empty() {
        json::parse(doc)
    } else {
        json::get(doc, path)
    }
}

/// `sjson.SetRawBytes(doc, path, raw)`; an existing element's whole path replaces it.
pub(super) fn set_raw_at(doc: &[u8], path: &str, raw: &[u8]) -> Option<Vec<u8>> {
    if path.is_empty() {
        return Some(raw.to_vec());
    }
    json::try_set_raw(doc, path, raw).ok()
}

/// Runs `op(doc, path, full_path)` for each target in order, as Go's loop over the
/// resolved paths does. `op` returns the edited document. A target inside an array
/// element edits only that element (sjson recurses into the element's bytes), so `op`
/// runs on the element and the edited elements are joined in one pass over the body.
pub(super) fn each_target(
    out: &mut Vec<u8>,
    targets: &[Target],
    mode: Mode,
    mut op: impl FnMut(&[u8], &str, &str) -> Option<Vec<u8>>,
) {
    let Some(locals) = locals(targets, mode) else {
        // ponytail: O(N × body) when a key on the rule's route is duplicated (Go has the
        // same shape); indexing the ordered duplicate candidates once, separately for
        // gjson reads and sjson edits, would make it linear.
        for t in targets {
            if let Some(next) = op(out, &t.path, &t.path) {
                *out = next;
            }
        }
        return;
    };
    let mut next = Vec::with_capacity(out.len());
    let mut at = 0;
    for (t, l) in targets.iter().zip(locals) {
        let elem = &out[l.elem.0..l.elem.1];
        next.extend_from_slice(&out[at..l.elem.0]);
        match op(elem, &l.rest, &t.path) {
            Some(edited) => next.extend_from_slice(&edited),
            None => next.extend_from_slice(elem),
        }
        at = l.elem.1;
    }
    next.extend_from_slice(&out[at..]);
    *out = next;
}

/// sjson's `DeleteBytes` of whole array elements, in Go's reverse order, in one pass.
/// Deleting element `k > 0` removes the comma before it, the whitespace after that
/// comma, and the element. Deleting element 0 (last, after the others) removes the
/// element and, when an element is left after it, everything up to and including the
/// next comma. `None` when the array's gaps are not plain whitespace and commas.
pub(super) fn delete_elements(out: &[u8], locals: &[&Local]) -> Option<Vec<u8>> {
    let mut next = Vec::with_capacity(out.len());
    let mut at = 0;
    let mut i = 0;
    while i < locals.len() {
        let array = locals[i].array;
        let group = locals[i..].iter().take_while(|l| l.array == array).count();
        let deleted: HashSet<usize> = locals[i..i + group].iter().map(|l| l.index).collect();
        next.extend_from_slice(&out[at..array.0]);
        next.extend_from_slice(&delete_in_array(&out[array.0..array.1], &deleted)?);
        at = array.1;
        i += group;
    }
    next.extend_from_slice(&out[at..]);
    Some(next)
}

fn delete_in_array(raw: &[u8], deleted: &HashSet<usize>) -> Option<Vec<u8>> {
    let items = json::parse(raw).array();
    let spans: Vec<(usize, usize)> = items.iter().map(|it| (it.index, it.index + it.raw().len())).collect();
    if spans.is_empty() || raw.first() != Some(&b'[') || raw.last() != Some(&b']') {
        return None;
    }
    // gap(i): the bytes before element i (after '[' for i = 0), split at its comma.
    let gap = |i: usize| -> Option<(&[u8], &[u8])> {
        let from = if i == 0 { 1 } else { spans[i - 1].1 };
        let g = raw.get(from..spans[i].0)?;
        let commas = g.iter().filter(|&&c| c == b',').count();
        if g.iter().any(|&c| c > b' ' && c != b',') || commas != usize::from(i > 0) {
            return None;
        }
        Some(match g.iter().position(|&c| c == b',') {
            Some(c) => (&g[..c], &g[c + 1..]),
            None => (g, &[][..]),
        })
    };
    let tail = raw.get(spans[spans.len() - 1].1..raw.len() - 1)?;
    if tail.iter().any(|&c| c > b' ') {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len());
    out.push(b'[');
    out.extend_from_slice(gap(0)?.0);
    let first_kept = (0..spans.len()).find(|i| !deleted.contains(i));
    let start = match first_kept {
        Some(j) if j > 0 && deleted.contains(&0) => {
            // Element 0's deletion ran past the leftover whitespace to j's comma.
            for k in 1..j {
                gap(k)?;
            }
            out.extend_from_slice(gap(j)?.1);
            j
        }
        _ => 0,
    };
    for i in start..spans.len() {
        let (before, after) = gap(i)?;
        if i > start {
            out.extend_from_slice(before);
        }
        if deleted.contains(&i) {
            continue;
        }
        if i > start {
            out.push(b',');
            out.extend_from_slice(after);
        }
        out.extend_from_slice(&raw[spans[i].0..spans[i].1]);
    }
    out.extend_from_slice(tail);
    out.push(b']');
    Some(out)
}
