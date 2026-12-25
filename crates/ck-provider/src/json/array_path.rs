//! Path steps through arrays.

use super::*;

struct ArrayPath<'p> {
    pub(super) part: &'p [u8],
    pub(super) path: &'p [u8],
    pub(super) pipe: &'p [u8],
    pub(super) piped: bool,
    pub(super) more: bool,
    alogok: bool,
    arrch: bool,
    alogkey: &'p [u8],
}

fn parse_array_path(path: &[u8]) -> ArrayPath<'_> {
    let mut r = ArrayPath {
        part: path,
        path: b"",
        pipe: b"",
        piped: false,
        more: false,
        alogok: false,
        arrch: false,
        alogkey: b"",
    };
    for i in 0..path.len() {
        match path[i] {
            b'|' => {
                r.part = &path[..i];
                r.pipe = &path[i + 1..];
                r.piped = true;
                return r;
            }
            b'.' => {
                r.part = &path[..i];
                if !r.arrch && i < path.len() - 1 && is_dot_piper(&path[i + 1..]) {
                    r.pipe = &path[i + 1..];
                    r.piped = true;
                } else {
                    r.path = &path[i + 1..];
                    r.more = true;
                }
                return r;
            }
            b'#' => {
                r.arrch = true;
                if i == 0 && path.len() > 1 && path[1] == b'.' {
                    r.alogok = true;
                    r.alogkey = &path[2..];
                    r.path = &path[..1];
                }
            }
            _ => {}
        }
    }
    r.part = path;
    r.path = b"";
    r
}

fn split_possible_pipe(path: &[u8]) -> Option<(&[u8], &[u8])> {
    if !path.contains(&b'|') || path.first() == Some(&b'{') {
        return None;
    }
    let mut i = 0;
    while i < path.len() {
        match path[i] {
            b'\\' => i += 1,
            b'.' => {
                if i == path.len() - 1 {
                    return None;
                }
                if path[i + 1] == b'#' {
                    i += 2;
                    if i == path.len() {
                        return None;
                    }
                }
            }
            b'|' => return Some((&path[..i], &path[i + 1..])),
            _ => {}
        }
        i += 1;
    }
    None
}

pub(super) fn parse_array<'a>(c: &mut Ctx<'a>, mut i: usize, path: &[u8]) -> (usize, bool) {
    let mut rp = parse_array_path(path);
    let json = c.json;
    let partidx: isize = if rp.arrch {
        0
    } else {
        parse_uint(rp.part).map_or(-1, |n| n as isize)
    };
    if !rp.more && rp.piped {
        c.pipe = Some(rp.pipe.to_vec());
    }
    let mut h: isize = 0;
    let mut alog: Vec<usize> = vec![];
    let mut pmatch = false;
    let mut hit = false;
    while i < json.len() + 1 {
        if !rp.arrch {
            pmatch = partidx == h;
            hit = pmatch && !rp.more;
        }
        h += 1;
        if rp.alogok {
            alog.push(i);
        }
        loop {
            let ch = if i > json.len() {
                break;
            } else if i == json.len() {
                b']'
            } else {
                json[i]
            };
            let mut num = false;
            match ch {
                b'"' => {
                    let start = i;
                    let (next, end, esc, ok) = parse_string(json, i + 1);
                    i = next;
                    if !ok {
                        return (i, false);
                    }
                    if hit && !rp.alogok {
                        c.value = string_res(json, start, end, esc);
                        return (i, true);
                    }
                }
                b'{' | b'[' => {
                    if pmatch && !hit {
                        let (next, h2) = if ch == b'{' {
                            parse_object(c, i + 1, rp.path)
                        } else {
                            parse_array(c, i + 1, rp.path)
                        };
                        i = next;
                        hit = h2;
                        if hit && !rp.alogok {
                            return (i, true);
                        }
                    } else {
                        let start = i;
                        let (next, end) = parse_squash(json, i);
                        i = next;
                        if hit && !rp.alogok {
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
                    if hit && !rp.alogok {
                        c.value = literal_res(json, start, end);
                        return (i, true);
                    }
                }
                b'+' | b'-' | b'0'..=b'9' | b'i' | b'I' | b'N' => num = true,
                b']' => {
                    if rp.arrch && rp.part == b"#" {
                        if rp.alogok {
                            if let Some((left, right)) = split_possible_pipe(rp.alogkey) {
                                rp.alogkey = left;
                                c.pipe = Some(right.to_vec());
                            }
                            let key = String::from_utf8_lossy(rp.alogkey).into_owned();
                            let mut indexes = vec![];
                            let mut out = vec![b'['];
                            for &start in &alog {
                                let mut idx = start;
                                while idx < json.len() && matches!(json[idx], b' ' | b'\t' | b'\r' | b'\n') {
                                    idx += 1;
                                }
                                if idx < json.len() && json[idx] != b']' {
                                    let (_, res, ok) = parse_any(json, idx, true);
                                    if ok {
                                        let res = res.get(&key);
                                        if res.exists() {
                                            if !indexes.is_empty() {
                                                out.push(b',');
                                            }
                                            if res.raw.is_empty() {
                                                out.extend_from_slice(&res.bytes());
                                            } else {
                                                out.extend_from_slice(&res.raw);
                                            }
                                            indexes.push(res.index);
                                        }
                                    }
                                }
                            }
                            out.push(b']');
                            c.value = Res {
                                kind: Kind::Json,
                                raw: Cow::Owned(out),
                                indexes: Some(indexes),
                                ..Res::default()
                            };
                            return (i + 1, true);
                        }
                        c.value = Res {
                            kind: Kind::Number,
                            raw: Cow::Owned((h - 1).to_string().into_bytes()),
                            num: (h - 1) as f64,
                            ..Res::default()
                        };
                        return (i + 1, true);
                    }
                    return (i + 1, false);
                }
                _ => {
                    i += 1;
                    continue;
                }
            }
            if num {
                let start = i;
                let (next, end) = parse_number(json, i);
                i = next;
                if hit && !rp.alogok {
                    c.value = number_res(json, start, end);
                    return (i, true);
                }
            }
            break;
        }
    }
    (i, false)
}
