//! Path steps through objects.

use super::*;

pub(super) struct Ctx<'a> {
    pub(super) json: &'a [u8],
    pub(super) value: Res<'a>,
    pub(super) pipe: Option<Vec<u8>>,
}

struct ObjectPath<'p> {
    pub(super) part: Cow<'p, [u8]>,
    pub(super) path: &'p [u8],
    pub(super) pipe: &'p [u8],
    pub(super) piped: bool,
    pub(super) wild: bool,
    pub(super) more: bool,
}

pub(super) fn is_dot_piper(s: &[u8]) -> bool {
    match s[0] {
        b'@' => {
            let end = s[1..]
                .iter()
                .position(|c| matches!(c, b'.' | b'|' | b':'))
                .map_or(s.len(), |p| p + 1);
            MODIFIERS.contains(&&s[1..end])
        }
        b'[' | b'{' => true,
        _ => false,
    }
}

fn parse_object_path(path: &[u8]) -> ObjectPath<'_> {
    let mut r = ObjectPath {
        part: Cow::Borrowed(path),
        path: b"",
        pipe: b"",
        piped: false,
        wild: false,
        more: false,
    };
    let mut i = 0;
    while i < path.len() {
        match path[i] {
            b'|' => {
                r.part = Cow::Borrowed(&path[..i]);
                r.pipe = &path[i + 1..];
                r.piped = true;
                return r;
            }
            b'.' => {
                r.part = Cow::Borrowed(&path[..i]);
                if i < path.len() - 1 && is_dot_piper(&path[i + 1..]) {
                    r.pipe = &path[i + 1..];
                    r.piped = true;
                } else {
                    r.path = &path[i + 1..];
                    r.more = true;
                }
                return r;
            }
            b'*' | b'?' => r.wild = true,
            b'\\' => {
                let mut epart = path[..i].to_vec();
                i += 1;
                if i < path.len() {
                    epart.push(path[i]);
                    i += 1;
                    while i < path.len() {
                        match path[i] {
                            b'\\' => {
                                i += 1;
                                if i < path.len() {
                                    epart.push(path[i]);
                                }
                                i += 1;
                                continue;
                            }
                            b'.' => {
                                r.part = Cow::Owned(epart);
                                if i < path.len() - 1 && is_dot_piper(&path[i + 1..]) {
                                    r.pipe = &path[i + 1..];
                                    r.piped = true;
                                } else {
                                    r.path = &path[i + 1..];
                                    r.more = true;
                                }
                                return r;
                            }
                            b'|' => {
                                r.part = Cow::Owned(epart);
                                r.pipe = &path[i + 1..];
                                r.piped = true;
                                return r;
                            }
                            b'*' | b'?' => r.wild = true,
                            _ => {}
                        }
                        epart.push(path[i]);
                        i += 1;
                    }
                }
                r.part = Cow::Owned(epart);
                return r;
            }
            _ => {}
        }
        i += 1;
    }
    r
}

pub(super) fn parse_object<'a>(c: &mut Ctx<'a>, mut i: usize, path: &[u8]) -> (usize, bool) {
    let rp = parse_object_path(path);
    if !rp.more && rp.piped {
        c.pipe = Some(rp.pipe.to_vec());
    }
    let json = c.json;
    while i < json.len() {
        let mut key: (usize, usize) = (0, 0);
        let mut kesc = false;
        let mut ok = false;
        while i < json.len() {
            if json[i] == b'"' {
                i += 1;
                let s = i;
                let mut found = false;
                while i < json.len() {
                    if json[i] > b'\\' {
                        i += 1;
                        continue;
                    }
                    if json[i] == b'"' {
                        key = (s, i);
                        i += 1;
                        ok = true;
                        found = true;
                        break;
                    }
                    if json[i] == b'\\' {
                        i += 1;
                        while i < json.len() {
                            if json[i] > b'\\' {
                                i += 1;
                                continue;
                            }
                            if json[i] == b'"' {
                                if json[i - 1] == b'\\' && backslashes_before(json, i, 1).is_multiple_of(2) {
                                    i += 1;
                                    continue;
                                }
                                key = (s, i);
                                i += 1;
                                kesc = true;
                                ok = true;
                                found = true;
                                break;
                            }
                            i += 1;
                        }
                        break;
                    }
                    i += 1;
                }
                if !found {
                    key = (s, json.len());
                    kesc = false;
                    ok = false;
                }
                break;
            }
            if json[i] == b'}' {
                return (i + 1, false);
            }
            i += 1;
        }
        if !ok {
            return (i, false);
        }
        let raw_key = &json[key.0..key.1];
        let key_text: Cow<'_, [u8]> = if kesc {
            Cow::Owned(unescape(raw_key))
        } else {
            Cow::Borrowed(raw_key)
        };
        let pmatch = if rp.wild {
            match_limit(&key_text, &rp.part)
        } else {
            key_text == rp.part
        };
        let mut hit = pmatch && !rp.more;
        while i < json.len() {
            let mut num = false;
            match json[i] {
                b'"' => {
                    let start = i;
                    let (next, end, esc, ok) = parse_string(json, i + 1);
                    i = next;
                    if !ok {
                        return (i, false);
                    }
                    if hit {
                        c.value = string_res(json, start, end, esc);
                        return (i, true);
                    }
                }
                b'{' | b'[' => {
                    if pmatch && !hit {
                        let (next, h) = if json[i] == b'{' {
                            parse_object(c, i + 1, rp.path)
                        } else {
                            parse_array(c, i + 1, rp.path)
                        };
                        i = next;
                        hit = h;
                        if hit {
                            return (i, true);
                        }
                    } else {
                        let start = i;
                        let (next, end) = parse_squash(json, i);
                        i = next;
                        if hit {
                            c.value = json_res(json, start, end);
                            return (i, true);
                        }
                    }
                }
                b'n' if i + 1 < json.len() && json[i + 1] != b'u' => num = true,
                b'n' | b't' | b'f' => {
                    let start = i;
                    let (next, end) = parse_literal(json, i);
                    i = next;
                    if hit {
                        c.value = literal_res(json, start, end);
                        return (i, true);
                    }
                }
                b'+' | b'-' | b'0'..=b'9' | b'i' | b'I' | b'N' => num = true,
                _ => {
                    i += 1;
                    continue;
                }
            }
            if num {
                let start = i;
                let (next, end) = parse_number(json, i);
                i = next;
                if hit {
                    c.value = number_res(json, start, end);
                    return (i, true);
                }
            }
            break;
        }
    }
    (i, false)
}
