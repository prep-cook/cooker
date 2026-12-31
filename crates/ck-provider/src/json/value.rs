//! Owned JSON values.

use super::*;

// ---------------------------------------------------------------------------------------
// gjson's `any` model (`Result.Value()`)

/// What gjson's `Result.Value()` returns, as Go code then edits and marshals it: objects
/// keep the first duplicate key, strings keep gjson's unescaped bytes (invalid UTF-8
/// marshals as `\ufffd`), numbers are float64 and non-container JSON is nil.
#[derive(Debug, Clone, PartialEq)]
pub enum AnyValue {
    Null,
    Bool(bool),
    Number(f64),
    String(Vec<u8>),
    Array(Vec<AnyValue>),
    Object(std::collections::BTreeMap<Vec<u8>, AnyValue>),
}

impl AnyValue {
    /// Recurses once per level, as writing and dropping the value do: `r` comes from text within
    /// [`MAX_NESTING`], or the caller runs on a stack sized for it (`xlate::deep_stack`).
    pub fn from_res(r: &Res<'_>) -> Self {
        match r.kind {
            Kind::Null => Self::Null,
            Kind::True => Self::Bool(true),
            Kind::False => Self::Bool(false),
            Kind::Number => Self::Number(r.num),
            Kind::String => Self::String(r.s.to_vec()),
            Kind::Json => match r.raw.iter().find(|&&c| c > b' ' || c == b'{' || c == b'[') {
                Some(b'{') => {
                    let mut map = std::collections::BTreeMap::new();
                    for (key, value) in array_or_map(&r.raw, b'{', 0).1 {
                        map.entry(key).or_insert_with(|| Self::from_res(&value));
                    }
                    Self::Object(map)
                }
                Some(b'[') => Self::Array(array_or_map(&r.raw, b'[', 0).0.iter().map(Self::from_res).collect()),
                _ => Self::Null,
            },
        }
    }

    /// `json.Marshal`: sorted keys, HTML-escaped strings. `None` for NaN or infinite
    /// numbers, which Marshal rejects.
    pub fn marshal(&self) -> Option<Vec<u8>> {
        let mut out = vec![];
        self.write(&mut out)?;
        Some(out)
    }

    fn write(&self, out: &mut Vec<u8>) -> Option<()> {
        match self {
            Self::Null => out.extend_from_slice(b"null"),
            Self::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
            Self::Number(n) => out.extend_from_slice(json_float(*n)?.as_bytes()),
            Self::String(s) => marshal_str(out, s, true),
            Self::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    item.write(out)?;
                }
                out.push(b']');
            }
            Self::Object(map) => {
                out.push(b'{');
                for (i, (key, value)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    marshal_str(out, key, true);
                    out.push(b':');
                    value.write(out)?;
                }
                out.push(b'}');
            }
        }
        Some(())
    }

    /// `out, _ = sjson.SetBytes(out, path, value)` for this value: scalars use sjson's
    /// own encodings (strings conditionally escaped, floats in `'f'` format), containers
    /// are marshaled. Where Marshal fails (a NaN or infinite number inside a container)
    /// sjson returns nil, so `out` is cleared, as Go's callers end up with.
    pub fn set(&self, out: &mut Vec<u8>, path: &(impl JsonPath + ?Sized)) -> bool {
        let path = path.as_path();
        match self {
            Self::Null => set_raw(out, path, b"null"),
            Self::Bool(b) => set_bool(out, path, *b),
            Self::Number(n) => set_f64(out, path, *n),
            Self::String(s) => set_str(out, path, s),
            Self::Array(_) | Self::Object(_) => match self.marshal() {
                Some(raw) => set_raw(out, path, raw),
                None => {
                    out.clear();
                    false
                }
            },
        }
    }
}

/// The items of an array that [`valid`] accepted, as borrowed raw slices; anything but an
/// array has none.
pub fn array_items(json: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut i = if json.starts_with(b"[") { 1 } else { json.len() };
    let ends_scalar = |c: &u8| matches!(c, b',' | b']') || c.is_ascii_whitespace();
    std::iter::from_fn(move || {
        while json.get(i).is_some_and(|c| *c == b',' || c.is_ascii_whitespace()) {
            i += 1;
        }
        let start = i;
        i = match *json.get(i)? {
            b']' => return None,
            b'{' | b'[' => parse_squash(json, i).1,
            b'"' => parse_string(json, i + 1).1,
            _ => i + json[i..].iter().position(ends_scalar).unwrap_or(json.len() - i),
        };
        Some(&json[start..i])
    })
}

fn number_byte(c: u8) -> bool {
    matches!(c, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
}

// ---------------------------------------------------------------------------------------
// Go's `any` model (encoding/json decode then marshal)

/// A JSON document decoded the way Go decodes into `any`: objects become maps that
/// marshal with sorted keys (the last duplicate wins), strings are valid UTF-8 (invalid
/// bytes become U+FFFD) and numbers are either kept literally (`Decoder.UseNumber`) or
/// round-tripped through float64 (plain `json.Unmarshal`).
#[derive(Debug, Clone, PartialEq)]
pub enum GoValue {
    Null,
    Bool(bool),
    /// The number text Marshal writes back.
    Number(String),
    String(String),
    Array(Vec<GoValue>),
    Object(std::collections::BTreeMap<String, GoValue>),
}

/// Drops children on a heap stack: a derived drop recurses once per nesting level, which
/// a document at encoding/json's depth limit turns into a native stack overflow.
impl Drop for GoValue {
    fn drop(&mut self) {
        let mut pending: Vec<GoValue> = match self {
            Self::Array(items) if !items.is_empty() => std::mem::take(items),
            Self::Object(map) if !map.is_empty() => std::mem::take(map).into_values().collect(),
            _ => return,
        };
        while let Some(mut value) = pending.pop() {
            match &mut value {
                Self::Array(items) => pending.append(items),
                Self::Object(map) => pending.extend(std::mem::take(map).into_values()),
                _ => {}
            }
        }
    }
}

impl GoValue {
    /// The map of an object, or the value itself (values implement `Drop`, so they cannot
    /// be destructured by move).
    pub fn into_object(mut self) -> Result<std::collections::BTreeMap<String, GoValue>, Self> {
        match &mut self {
            Self::Object(map) => Ok(std::mem::take(map)),
            _ => Err(self),
        }
    }

    /// The items of an array, or the value itself.
    pub fn into_array(mut self) -> Result<Vec<GoValue>, Self> {
        match &mut self {
            Self::Array(items) => Ok(std::mem::take(items)),
            _ => Err(self),
        }
    }

    /// Calls `visit` on every value, each before its children, on a heap stack. `visit`
    /// may edit the value it gets, removing children included; the children left are
    /// visited next.
    pub fn visit_mut(&mut self, mut visit: impl FnMut(&mut GoValue)) {
        let mut stack = vec![self];
        while let Some(value) = stack.pop() {
            visit(value);
            match value {
                Self::Array(items) => stack.extend(items.iter_mut()),
                Self::Object(map) => stack.extend(map.values_mut()),
                _ => {}
            }
        }
    }

    /// `Decoder.UseNumber()` then decode: numbers keep their literal text. `None` when
    /// encoding/json rejects the text, including nesting deeper than 10000.
    pub fn parse(text: &[u8]) -> Option<Self> {
        Self::decode(text, |raw| Some(String::from_utf8_lossy(raw).into_owned()))
    }

    /// `json.Unmarshal(text, &any)`: numbers become float64, so `1e3` marshals as `1000`.
    /// `None` when the text is invalid or a number overflows float64.
    pub fn parse_f64(text: &[u8]) -> Option<Self> {
        Self::decode(text, |raw| json_float(parse_float(raw)))
    }

    /// Whether [`Self::parse_f64`] accepts `doc`, text that [`valid`] accepted: at most
    /// 10,000 containers open at once and every number within float64. Builds nothing.
    pub fn unmarshals(doc: &[u8]) -> bool {
        let (mut depth, mut i) = (0usize, 0);
        while let Some(&c) = doc.get(i) {
            match c {
                b'"' => {
                    i = parse_string(doc, i + 1).0;
                    continue;
                }
                b'{' | b'[' if depth == 10_000 => return false,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                b'-' | b'0'..=b'9' => {
                    let rest = &doc[i..];
                    let end = rest.iter().position(|&c| !number_byte(c)).unwrap_or(rest.len());
                    if !parse_float(&rest[..end]).is_finite() {
                        return false;
                    }
                    i += end;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        true
    }

    /// One pass over a document [`std_valid`] accepted, containers on an explicit stack:
    /// independent of the native stack, and O(n log n) at worst, from the `BTreeMap`
    /// insert per object member.
    pub(crate) fn decode(d: &[u8], number: fn(&[u8]) -> Option<String>) -> Option<Self> {
        use std::collections::BTreeMap;
        enum Open {
            Array(Vec<GoValue>),
            Object(BTreeMap<String, GoValue>, String),
        }
        fn ws(d: &[u8], mut i: usize) -> usize {
            while i < d.len() && matches!(d[i], b' ' | b'\t' | b'\n' | b'\r') {
                i += 1;
            }
            i
        }
        /// The string token at `i`, decoded, and the index after it.
        fn string(d: &[u8], i: usize) -> Option<(String, usize)> {
            let mut j = i + 1;
            loop {
                j += memchr::memchr2(b'"', b'\\', d.get(j..)?)?;
                if d[j] == b'"' {
                    return Some((go_unquote(&d[i..=j])?, j + 1));
                }
                j += 2;
            }
        }
        /// A member key, its colon and the white space before the value.
        fn key(d: &[u8], i: usize) -> Option<(String, usize)> {
            let (key, i) = string(d, ws(d, i))?;
            Some((key, ws(d, i) + 1))
        }
        if !std_valid(d) {
            return None;
        }
        let mut stack: Vec<Open> = vec![];
        let mut i = 0;
        loop {
            i = ws(d, i);
            let mut value = match *d.get(i)? {
                b'{' => {
                    i = ws(d, i + 1);
                    if d.get(i) == Some(&b'}') {
                        i += 1;
                        Self::Object(BTreeMap::new())
                    } else {
                        let (k, next) = key(d, i)?;
                        stack.push(Open::Object(BTreeMap::new(), k));
                        i = next;
                        continue;
                    }
                }
                b'[' => {
                    i = ws(d, i + 1);
                    if d.get(i) == Some(&b']') {
                        i += 1;
                        Self::Array(vec![])
                    } else {
                        stack.push(Open::Array(vec![]));
                        continue;
                    }
                }
                b'"' => {
                    let (text, next) = string(d, i)?;
                    i = next;
                    Self::String(text)
                }
                b't' => {
                    i += 4;
                    Self::Bool(true)
                }
                b'f' => {
                    i += 5;
                    Self::Bool(false)
                }
                b'n' => {
                    i += 4;
                    Self::Null
                }
                _ => {
                    let start = i;
                    while i < d.len() && number_byte(d[i]) {
                        i += 1;
                    }
                    Self::Number(number(&d[start..i])?)
                }
            };
            // Hand the finished value to its container, closing every container it ends.
            loop {
                let Some(open) = stack.last_mut() else {
                    return Some(value);
                };
                i = ws(d, i);
                let more = d.get(i) == Some(&b',');
                match open {
                    Open::Array(items) => items.push(value),
                    Open::Object(map, k) => {
                        map.insert(std::mem::take(k), value);
                        if more {
                            let (next_key, next) = key(d, i + 1)?;
                            *k = next_key;
                            i = next;
                            break;
                        }
                    }
                }
                i += 1;
                if more {
                    break;
                }
                value = match stack.pop()? {
                    Open::Array(items) => Self::Array(items),
                    Open::Object(map, _) => Self::Object(map),
                };
            }
        }
    }

    /// serde JSON metadata in Go's model (numbers keep their literal text).
    pub fn from_json(value: &serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(b) => Self::Bool(*b),
            serde_json::Value::Number(n) => Self::Number(n.to_string()),
            serde_json::Value::String(s) => Self::String(s.clone()),
            serde_json::Value::Array(items) => Self::Array(items.iter().map(Self::from_json).collect()),
            serde_json::Value::Object(map) => {
                Self::Object(map.iter().map(|(k, v)| (k.clone(), Self::from_json(v))).collect())
            }
        }
    }

    /// `json.Marshal`.
    pub fn marshal(&self) -> Vec<u8> {
        let mut out = vec![];
        self.write_with(&mut out, true, false);
        out
    }

    /// A `json.Encoder` with `SetIndent("", "  ")`, including the trailing newline.
    pub fn encode_indented(&self) -> Vec<u8> {
        let mut out = vec![];
        self.write_with(&mut out, true, true);
        out.push(b'\n');
        out
    }

    /// An Encoder with `SetEscapeHTML(false)`, without the trailing newline.
    pub fn marshal_no_html(&self) -> Vec<u8> {
        let mut out = vec![];
        self.write_with(&mut out, false, false);
        out
    }

    /// Writes the value with open containers on a heap stack, so the depth encoding/json
    /// accepts cannot overflow the native stack.
    fn write_with(&self, out: &mut Vec<u8>, html: bool, indent: bool) {
        enum Open<'a> {
            Array(std::slice::Iter<'a, GoValue>, bool),
            Object(std::collections::btree_map::Iter<'a, String, GoValue>, bool),
        }
        let pad = |out: &mut Vec<u8>, depth: usize| {
            if indent {
                out.push(b'\n');
                out.extend(std::iter::repeat_n(b' ', depth * 2));
            }
        };
        let mut stack: Vec<Open<'_>> = vec![];
        let mut next = Some(self);
        loop {
            if let Some(value) = next.take() {
                match value {
                    Self::Null => out.extend_from_slice(b"null"),
                    Self::Bool(b) => out.extend_from_slice(if *b { b"true" } else { b"false" }),
                    Self::Number(n) => out.extend_from_slice(n.as_bytes()),
                    Self::String(s) => marshal_str(out, s.as_bytes(), html),
                    Self::Array(items) if items.is_empty() => out.extend_from_slice(b"[]"),
                    Self::Object(map) if map.is_empty() => out.extend_from_slice(b"{}"),
                    Self::Array(items) => {
                        out.push(b'[');
                        stack.push(Open::Array(items.iter(), true));
                    }
                    Self::Object(map) => {
                        out.push(b'{');
                        stack.push(Open::Object(map.iter(), true));
                    }
                }
            }
            let depth = stack.len();
            match stack.last_mut() {
                None => return,
                Some(Open::Array(items, first)) => match items.next() {
                    Some(item) => {
                        if !std::mem::take(first) {
                            out.push(b',');
                        }
                        pad(out, depth);
                        next = Some(item);
                    }
                    None => {
                        stack.pop();
                        pad(out, depth - 1);
                        out.push(b']');
                    }
                },
                Some(Open::Object(members, first)) => match members.next() {
                    Some((key, item)) => {
                        if !std::mem::take(first) {
                            out.push(b',');
                        }
                        pad(out, depth);
                        marshal_str(out, key.as_bytes(), html);
                        out.extend_from_slice(if indent { b": " } else { b":" });
                        next = Some(item);
                    }
                    None => {
                        stack.pop();
                        pad(out, depth - 1);
                        out.push(b'}');
                    }
                },
            }
        }
    }
}
