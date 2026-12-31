//! Go-compatible JSON reading and editing.
//!
//! Byte-oriented ports of tidwall/gjson v1.18.0 (reading) and tidwall/sjson v1.2.5
//! (editing), with Go's encoding/json string and float encoding. CLIProxyAPI builds every
//! translated body with these two libraries, so matching their quirks is what makes the
//! output match byte for byte: number coercions (`"12.75"` is 0 as an int), conditional
//! HTML escaping of set strings, raw copies of malformed bytes, and appends that scan
//! backward for the last `}`.
//!
//! Strings are bytes, like Go strings. [`Res::str`] decodes lossily for comparisons;
//! anything copied into output goes through [`Res::bytes`] or the raw slice so invalid
//! UTF-8 keeps Go's treatment (raw when copied raw, `\ufffd` when marshaled).
//!
//! ponytail: paths cover keys, `\` escapes, `*`/`?` wildcards, indexes, `#`, `#.key` and
//! `|` pipes and `@this`. gjson queries (`#(...)`), other modifiers (`@reverse`), multipaths
//! and JSON lines return "not found"; no ported translator builds such a path. Port them when one does.

use std::borrow::Cow;

mod number;
use number::*;
pub use number::{fmt_float, go_parse_float, json_float, parse_float};
mod scan;
pub use scan::unescape;
use scan::*;
mod object_path;
use object_path::*;
mod array_path;
use array_path::*;
mod valid;
pub use valid::{MAX_NESTING, std_valid, too_deep, valid, valid_nested};
mod matching;
pub use matching::decode_rune;
use matching::*;
mod encode;
pub use encode::{compact, go_unquote, marshal_str, quote, quote_all};
mod set;
use set::*;
pub use set::{
    delete, delete_changed, join, set_bool, set_f64, set_int, set_items, set_raw, set_str, set_str_no_html, set_strs,
    stringify, try_delete, try_set_raw, try_set_str,
};
mod value;
pub use value::{AnyValue, GoValue, array_items};
mod query;
pub use query::{Query, canonical, parse_query};

/// A gjson/sjson path. Go paths are byte strings, so keys taken from documents may not be
/// UTF-8; text paths work as before.
pub trait JsonPath {
    fn as_path(&self) -> &[u8];
}

impl JsonPath for str {
    fn as_path(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl JsonPath for String {
    fn as_path(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl JsonPath for [u8] {
    fn as_path(&self) -> &[u8] {
        self
    }
}

impl JsonPath for Vec<u8> {
    fn as_path(&self) -> &[u8] {
        self
    }
}

impl<T: JsonPath + ?Sized> JsonPath for &T {
    fn as_path(&self) -> &[u8] {
        (**self).as_path()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    #[default]
    Null,
    False,
    Number,
    String,
    True,
    Json,
}

/// gjson.Result. `raw` borrows the document unless the value was synthesized (`#`,
/// `#.key`), and `s` holds the unescaped string for [`Kind::String`].
#[derive(Clone, Debug, Default)]
pub struct Res<'a> {
    pub kind: Kind,
    pub raw: Cow<'a, [u8]>,
    pub s: Cow<'a, [u8]>,
    pub num: f64,
    pub index: usize,
    pub indexes: Option<Vec<usize>>,
}

const MODIFIERS: [&[u8]; 13] = [
    b"pretty", b"ugly", b"reverse", b"this", b"flatten", b"join", b"valid", b"keys", b"values", b"tostr", b"fromstr",
    b"group", b"dig",
];

impl<'a> Res<'a> {
    pub fn exists(&self) -> bool {
        self.kind != Kind::Null || !self.raw.is_empty()
    }

    pub fn raw(&self) -> &[u8] {
        &self.raw
    }

    /// Go's `Result.String()`, exact bytes.
    pub fn bytes(&self) -> Cow<'a, [u8]> {
        match self.kind {
            Kind::Null => Cow::Borrowed(b""),
            Kind::False => Cow::Borrowed(b"false"),
            Kind::True => Cow::Borrowed(b"true"),
            Kind::String => self.s.clone(),
            Kind::Json => self.raw.clone(),
            Kind::Number => {
                let raw = &self.raw[..];
                let digits = raw.strip_prefix(b"-").unwrap_or(raw);
                if raw.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
                    Cow::Owned(fmt_float(self.num).into_bytes())
                } else {
                    self.raw.clone()
                }
            }
        }
    }

    /// Go's `Result.String()`, decoded lossily. Use for comparisons and logic only.
    pub fn str(&self) -> Cow<'a, str> {
        match self.bytes() {
            Cow::Borrowed(b) => String::from_utf8_lossy(b),
            Cow::Owned(b) => Cow::Owned(String::from_utf8_lossy(&b).into_owned()),
        }
    }

    pub fn bool(&self) -> bool {
        match self.kind {
            Kind::True => true,
            Kind::String => matches!(self.s.to_ascii_lowercase().as_slice(), b"1" | b"t" | b"true"),
            Kind::Number => self.num != 0.0,
            _ => false,
        }
    }

    pub fn int(&self) -> i64 {
        match self.kind {
            Kind::True => 1,
            Kind::String => parse_int(&self.s).unwrap_or(0),
            Kind::Number => {
                if let Some(n) = safe_int(self.num) {
                    return n;
                }
                parse_int(&self.raw).unwrap_or_else(|| go_f64_to_i64(self.num))
            }
            _ => 0,
        }
    }

    pub fn uint(&self) -> u64 {
        match self.kind {
            Kind::True => 1,
            Kind::String => parse_uint(&self.s).unwrap_or(0),
            Kind::Number => match safe_int(self.num) {
                Some(n) if n >= 0 => n as u64,
                _ => parse_uint(&self.raw).unwrap_or_else(|| go_f64_to_u64(self.num)),
            },
            _ => 0,
        }
    }

    pub fn float(&self) -> f64 {
        match self.kind {
            Kind::True => 1.0,
            Kind::String => parse_float(&self.s),
            Kind::Number => self.num,
            _ => 0.0,
        }
    }

    pub fn is_object(&self) -> bool {
        self.kind == Kind::Json && self.raw.first() == Some(&b'{')
    }

    pub fn is_array(&self) -> bool {
        self.kind == Kind::Json && self.raw.first() == Some(&b'[')
    }

    pub fn is_bool(&self) -> bool {
        matches!(self.kind, Kind::True | Kind::False)
    }

    /// Owned copy, independent of the source document.
    pub fn into_owned(self) -> Res<'static> {
        Res {
            kind: self.kind,
            raw: Cow::Owned(self.raw.into_owned()),
            s: Cow::Owned(self.s.into_owned()),
            num: self.num,
            index: self.index,
            indexes: self.indexes,
        }
    }

    pub fn get(&self, path: &(impl JsonPath + ?Sized)) -> Res<'a> {
        let path = path.as_path();
        let mut r = match &self.raw {
            Cow::Borrowed(b) => get(b, path),
            Cow::Owned(v) => get(v, path).into_owned(),
        };
        match &mut r.indexes {
            Some(indexes) => indexes.iter_mut().for_each(|i| *i += self.index),
            None => r.index += self.index,
        }
        r
    }

    /// `json.Marshal(r.Value())`: gjson's own decoding (first duplicate key wins, gjson
    /// unescaping, float64 numbers) re-encoded with sorted keys. `None` where Marshal
    /// fails (NaN or infinite numbers).
    pub fn value_json(&self) -> Option<Vec<u8>> {
        AnyValue::from_res(self).marshal()
    }

    /// Go's `Result.Array()`: null is empty, a non-array is a one-element list.
    pub fn array(&self) -> Vec<Res<'a>> {
        if self.kind == Kind::Null {
            return vec![];
        }
        if !self.is_array() {
            return vec![self.clone()];
        }
        let mut items = match &self.raw {
            Cow::Borrowed(b) => array_or_map(b, b'[', self.index).0,
            Cow::Owned(v) => array_or_map(v, b'[', self.index)
                .0
                .into_iter()
                .map(Res::into_owned)
                .collect(),
        };
        if let Some(indexes) = &self.indexes {
            if indexes.len() != items.len() {
                items.iter_mut().for_each(|r| r.index = 0);
            } else {
                items.iter_mut().zip(indexes).for_each(|(r, i)| r.index = *i);
            }
        }
        items
    }

    /// Go's `Result.Map()` in document order; the first duplicate key wins.
    pub fn map(&self) -> Vec<(Vec<u8>, Res<'a>)> {
        if self.kind != Kind::Json {
            return vec![];
        }
        match &self.raw {
            Cow::Borrowed(b) => array_or_map(b, b'{', self.index).1,
            Cow::Owned(v) => array_or_map(v, b'{', self.index)
                .1
                .into_iter()
                .map(|(k, r)| (k, r.into_owned()))
                .collect(),
        }
    }

    /// Go's `Result.ForEach`. Keys are strings for objects and numbers for arrays; a
    /// non-JSON value is visited once with an empty key.
    pub fn each(&self, mut f: impl FnMut(Res<'a>, Res<'a>) -> bool) {
        if !self.exists() {
            return;
        }
        if self.kind != Kind::Json {
            f(Res::default(), self.clone());
            return;
        }
        let indexes = self.indexes.as_deref();
        match &self.raw {
            Cow::Borrowed(b) => each_in(b, self.index, indexes, &mut f),
            Cow::Owned(v) => each_in(v, self.index, indexes, &mut |k, v| f(k.into_owned(), v.into_owned())),
        }
    }
}

fn array_or_map(json: &[u8], vc: u8, base: usize) -> (Vec<Res<'_>>, Vec<(Vec<u8>, Res<'_>)>) {
    let mut items = vec![];
    let mut pairs: Vec<(Vec<u8>, Res<'_>)> = vec![];
    // The first of duplicate keys wins; `seen` keeps that check constant-time.
    let mut seen = std::collections::HashSet::new();
    let mut i = 0;
    while i < json.len() {
        if json[i] == vc {
            i += 1;
            break;
        }
        if json[i] > b' ' {
            return (items, pairs);
        }
        i += 1;
    }
    let mut key: Option<Vec<u8>> = None;
    let mut count = 0;
    while i < json.len() {
        let c = json[i];
        if c <= b' ' {
            i += 1;
            continue;
        }
        if c == b']' || c == b'}' {
            break;
        }
        let rest = &json[i..];
        let mut value = match c {
            b'{' | b'[' => json_res(rest, 0, squash(rest).len()),
            b'n' | b't' | b'f' => literal_res(rest, 0, tolit(rest).len()),
            b'"' => {
                let (raw, s) = tostr(rest);
                Res {
                    kind: Kind::String,
                    raw: Cow::Borrowed(raw),
                    s,
                    ..Res::default()
                }
            }
            b'0'..=b'9' | b'-' => number_res(rest, 0, tonum(rest).len()),
            _ => {
                i += 1;
                continue;
            }
        };
        value.index = i + base;
        i += value.raw.len();
        if vc == b'{' {
            if count % 2 == 0 {
                key = Some(value.s.to_vec());
            } else if let Some(k) = key.take()
                && seen.insert(k.clone())
            {
                pairs.push((k, value));
            }
            count += 1;
        } else {
            items.push(value);
        }
    }
    (items, pairs)
}

fn each_in<'d>(json: &'d [u8], base: usize, indexes: Option<&[usize]>, f: &mut dyn FnMut(Res<'d>, Res<'d>) -> bool) {
    let mut i = 0;
    let mut obj = false;
    let mut key = Res::default();
    while i < json.len() {
        if json[i] == b'{' {
            i += 1;
            key.kind = Kind::String;
            obj = true;
            break;
        } else if json[i] == b'[' {
            i += 1;
            key.kind = Kind::Number;
            key.num = -1.0;
            break;
        }
        if json[i] > b' ' {
            return;
        }
        i += 1;
    }
    let mut idx = 0;
    while i < json.len() {
        if obj {
            if json[i] != b'"' {
                i += 1;
                continue;
            }
            let s = i;
            let (next, end, esc, ok) = parse_string(json, i + 1);
            i = next;
            if !ok {
                return;
            }
            let raw = &json[s..end];
            let inner = &raw[1..raw.len() - 1];
            key.s = if esc {
                Cow::Owned(unescape(inner))
            } else {
                Cow::Borrowed(inner)
            };
            key.raw = Cow::Borrowed(raw);
            key.index = s + base;
        } else {
            key.num += 1.0;
        }
        while i < json.len() && (json[i] <= b' ' || json[i] == b',' || json[i] == b':') {
            i += 1;
        }
        let s = i;
        let (next, mut value, ok) = parse_any(json, i, true);
        i = next;
        if !ok {
            return;
        }
        match indexes {
            Some(ix) => {
                if let Some(&at) = ix.get(idx) {
                    value.index = at;
                }
            }
            None => value.index = s + base,
        }
        if !f(key.clone(), value) {
            return;
        }
        idx += 1;
        // Go's loop post statement skips one byte after every value.
        i += 1;
    }
}

/// gjson.Get.
pub fn get<'a>(json: &'a [u8], path: &(impl JsonPath + ?Sized)) -> Res<'a> {
    let path = path.as_path();
    if path.len() > 1 && path[0] == b'@' && is_dot_piper(path) {
        let end = path[1..]
            .iter()
            .position(|c| matches!(c, b'.' | b'|' | b':'))
            .map_or(path.len(), |p| p + 1);
        if &path[1..end] != b"this" || path.get(end) == Some(&b':') {
            return Res::default();
        }
        if end < path.len() {
            let mut res = get(json, &path[end + 1..]);
            res.index = 0;
            res.indexes = None;
            return res;
        }
        return parse(json);
    }
    let mut c = Ctx {
        json,
        value: Res::default(),
        pipe: None,
    };
    if let Some(i) = json.iter().position(|&b| b == b'{' || b == b'[') {
        if json[i] == b'{' {
            parse_object(&mut c, i + 1, path);
        } else {
            parse_array(&mut c, i + 1, path);
        }
    }
    if let Some(pipe) = c.pipe {
        // Go pipes before fillIndex, while the left-hand value's index is still zero.
        c.value.index = 0;
        let mut res = c.value.get(&pipe);
        res.index = 0;
        return res;
    }
    c.value
}

/// The members of a JSON object that [`valid`] accepted, in document order, as borrowed
/// raw slices: the key without its quotes and whether it holds escapes, then the value
/// (a string keeps its quotes). Nothing is decoded or allocated; `f` returning false
/// stops the walk. Anything but an object visits nothing.
pub fn object_members<'a>(json: &'a [u8], mut f: impl FnMut(&'a [u8], bool, &'a [u8]) -> bool) {
    let ws = |json: &[u8], mut i: usize| {
        while i < json.len() && json[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut i = ws(json, 0);
    if json.get(i) != Some(&b'{') {
        return;
    }
    i += 1;
    loop {
        i = ws(json, i);
        if json.get(i) != Some(&b'"') {
            return;
        }
        let (next, end, esc, ok) = parse_string(json, i + 1);
        if !ok {
            return;
        }
        let key = &json[i + 1..end - 1];
        i = ws(json, next);
        if json.get(i) != Some(&b':') {
            return;
        }
        let start = ws(json, i + 1);
        let end = match json.get(start) {
            Some(b'{' | b'[') => parse_squash(json, start).1,
            Some(b'"') => parse_string(json, start + 1).1,
            Some(_) => {
                let mut e = start;
                while e < json.len() && !matches!(json[e], b',' | b'}' | b']') && !json[e].is_ascii_whitespace() {
                    e += 1;
                }
                e
            }
            None => return,
        };
        if !f(key, esc, &json[start..end]) {
            return;
        }
        i = ws(json, end);
        if json.get(i) != Some(&b',') {
            return;
        }
        i += 1;
    }
}

/// gjson.Parse: the first value, with containers taking the rest of the input as raw.
pub fn parse(json: &[u8]) -> Res<'_> {
    let mut i = 0;
    while i < json.len() {
        let c = json[i];
        if c == b'{' || c == b'[' {
            return json_res(json, i, json.len());
        }
        if c <= b' ' {
            i += 1;
            continue;
        }
        let rest = &json[i..];
        let mut value = match c {
            b'+' | b'-' | b'0'..=b'9' | b'i' | b'I' | b'N' => number_res(rest, 0, tonum(rest).len()),
            b'n' if i + 1 < json.len() && json[i + 1] != b'u' => number_res(rest, 0, tonum(rest).len()),
            b'n' | b't' | b'f' => literal_res(rest, 0, tolit(rest).len()),
            b'"' => {
                let (raw, s) = tostr(rest);
                Res {
                    kind: Kind::String,
                    raw: Cow::Borrowed(raw),
                    s,
                    ..Res::default()
                }
            }
            _ => return Res::default(),
        };
        value.index = i;
        return value;
    }
    Res::default()
}

mod splice;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod parse_float_tests;
