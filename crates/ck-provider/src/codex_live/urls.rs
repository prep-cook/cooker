//! Call ids and the upstream URLs of a live call.

use super::*;

/// `callIDPattern`: `^[A-Za-z0-9_-]{1,128}$`.
pub fn valid_call_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// `callIDFromLocation`: a bare ID, `?call_id=`, or the last segment after `live` or
/// `calls`.
pub fn call_id_from_location(location: &str) -> String {
    let location = trim(location);
    if valid_call_id(location) {
        return location.into();
    }
    let Some((path, query)) = go_url_path_query(location) else {
        return String::new();
    };
    if let Some(id) = query_first(&query, "call_id").map(|id| trim(&id).to_owned())
        && valid_call_id(&id)
    {
        return id;
    }
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    match parts.as_slice() {
        [.., previous, id] if valid_call_id(id) && matches!(*previous, "live" | "calls") => (*id).to_owned(),
        _ => String::new(),
    }
}

/// The unescaped path and raw query of `url.Parse(raw)`, `None` where Go errors.
// ponytail: covers what an upstream `Location` can carry (scheme, authority, escapes,
// query, fragment); Go's host and port validation is not ported.
fn go_url_path_query(raw: &str) -> Option<(String, String)> {
    if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return None;
    }
    let (rest, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    unescape(fragment, false)?;
    let scheme_end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')));
    let (scheme, mut rest) = match scheme_end {
        Some(0) if rest.starts_with(':') => return None,
        Some(i) if rest[i..].starts_with(':') && rest.as_bytes()[0].is_ascii_alphabetic() => {
            (&rest[..i], &rest[i + 1..])
        }
        _ => ("", rest),
    };
    let query;
    if rest.ends_with('?') && rest.matches('?').count() == 1 {
        query = "";
        rest = &rest[..rest.len() - 1];
    } else {
        let (path, q) = rest.split_once('?').unwrap_or((rest, ""));
        rest = path;
        query = q;
    }
    if !rest.starts_with('/') {
        if !scheme.is_empty() {
            return Some((String::new(), query.into()));
        }
        if rest.split('/').next().is_some_and(|segment| segment.contains(':')) {
            return None;
        }
    }
    if (!scheme.is_empty() || !rest.starts_with("///")) && rest.starts_with("//") {
        let after = &rest[2..];
        let end = after.find('/').unwrap_or(after.len());
        rest = &after[end..];
    }
    let path = unescape(rest, false)?;
    Some((String::from_utf8_lossy(&path).into_owned(), query.into()))
}

/// Go `url.unescape`: `%XX` must be hex; `+` is a space only in query components.
fn unescape(s: &str, query: bool) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = b.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit))?;
                out.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
                i += 3;
            }
            b'+' if query => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    Some(out)
}

/// `url.ParseQuery(query).Get(name)`.
fn query_first(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter(|p| !p.is_empty() && !p.contains(';'))
        .find_map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let (k, v) = (unescape(k, true)?, unescape(v, true)?);
            (k == name.as_bytes()).then(|| String::from_utf8_lossy(&v).into_owned())
        })
}

/// `url.QueryEscape`.
fn query_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// The three sideband URL shapes (`sidebandStyle`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sideband {
    /// `/v1/live/{id}`.
    Frameless,
    /// `/v1/realtime/calls/{id}`.
    Calls,
    /// `/v1/realtime?call_id={id}`.
    Query,
}

/// `buildSidebandURL`.
pub fn sideband_url(base: &str, style: Sideband, call_id: &str) -> String {
    let root = base.trim_end_matches('/');
    match style {
        Sideband::Calls => format!("{root}/realtime/calls/{call_id}"),
        Sideband::Query => format!("{root}/realtime?intent=quicksilver&call_id={}", query_escape(call_id)),
        Sideband::Frameless => format!("{root}/live/{call_id}"),
    }
}

/// `directRealtimeURL`.
pub fn direct_url(base: &str, model: &str) -> String {
    format!(
        "{}/realtime?model={}",
        base.trim_end_matches('/'),
        query_escape(trim(model))
    )
}

/// `websocketHTTPURL`: `ws`→`http`, `wss`→`https`.
pub fn http_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.into();
    };
    match scheme.to_ascii_lowercase().as_str() {
        "ws" => format!("http://{rest}"),
        "wss" => format!("https://{rest}"),
        other => format!("{other}://{rest}"),
    }
}

/// `realtimeHTTPBaseURL`: where hangup goes.
pub fn http_base(api_base: &str) -> String {
    http_url(api_base).trim_end_matches('/').to_owned()
}
