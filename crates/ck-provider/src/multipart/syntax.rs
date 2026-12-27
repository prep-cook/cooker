//! Delimiter and header syntax shared by the multipart readers.

pub(crate) fn skip_lwsp(bytes: &[u8]) -> &[u8] {
    let len = bytes.iter().take_while(|b| matches!(b, b' ' | b'\t')).count();
    &bytes[len..]
}

pub fn is_final_boundary(line: &[u8], dash: &[u8], nl: &[u8]) -> bool {
    line.strip_prefix(dash)
        .and_then(|rest| rest.strip_prefix(b"--"))
        .map(skip_lwsp)
        .is_some_and(|rest| rest.is_empty() || rest == nl)
}

pub fn is_boundary_delimiter(line: &[u8], dash: &[u8], nl: &mut &'static [u8], first: bool) -> bool {
    let Some(rest) = line.strip_prefix(dash).map(skip_lwsp) else {
        return false;
    };
    // The first delimiter sets the line ending for the rest of the form.
    if first && rest == b"\n" {
        *nl = b"\n";
    }
    rest == *nl
}

pub(super) enum AfterPrefix {
    Data,
    Boundary,
    NeedMore,
}

pub(super) fn after_prefix(buf: &[u8], prefix: usize, ended: bool) -> AfterPrefix {
    use AfterPrefix::*;
    match (buf.get(prefix), buf.get(prefix + 1)) {
        (None, _) if ended => Boundary,
        (Some(b' ' | b'\t' | b'\r' | b'\n'), _) | (Some(b'-'), Some(b'-')) => Boundary,
        (None | Some(b'-'), None) if !ended => NeedMore,
        _ => Data,
    }
}

/// Returns the bytes of part data in this buffer. The second value reports a boundary
/// (`Some(true)`), a truncated part (`Some(false)`), or neither yet (`None`).
pub fn scan_body(buf: &[u8], dash: &[u8], nl_dash: &[u8], total: usize, ended: bool) -> (usize, Option<bool>) {
    let err = ended.then_some(false);
    if total == 0 {
        if buf.starts_with(dash) {
            return scan_prefix(buf, 0, dash.len(), ended);
        }
        if dash.starts_with(buf) {
            return (0, err);
        }
    }
    if let Some(i) = buf.windows(nl_dash.len()).position(|w| w == nl_dash) {
        return scan_prefix(buf, i, nl_dash.len(), ended);
    }
    if nl_dash.starts_with(buf) {
        return (0, err);
    }
    if let Some(i) = buf.iter().rposition(|&b| b == nl_dash[0])
        && nl_dash.starts_with(&buf[i..])
    {
        return (i, None);
    }
    (buf.len(), err)
}

fn scan_prefix(buf: &[u8], at: usize, prefix: usize, ended: bool) -> (usize, Option<bool>) {
    match after_prefix(&buf[at..], prefix, ended) {
        AfterPrefix::Data => (at + prefix, None),
        AfterPrefix::Boundary => (at, Some(true)),
        AfterPrefix::NeedMore => (at, None),
    }
}

pub enum HeaderFieldError<'a> {
    Name,
    Value(&'a str, &'a [u8]),
}

/// Reads one unfolded field. Keep its original name so the caller can apply its own
/// casing or quote it in a diagnostic.
pub fn parse_header_field(kv: &[u8], allow_braces: bool) -> Result<(&str, &[u8]), HeaderFieldError<'_>> {
    let colon = kv.iter().position(|b| *b == b':').ok_or(HeaderFieldError::Name)?;
    let (name, value) = (&kv[..colon], &kv[colon + 1..]);
    if !name
        .iter()
        .all(|&b| b == b' ' || crate::mime::token_char(b) && (allow_braces || !matches!(b, b'{' | b'}')))
    {
        return Err(HeaderFieldError::Name);
    }
    let name = std::str::from_utf8(name).map_err(|_| HeaderFieldError::Name)?;
    if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(HeaderFieldError::Value(name, value));
    }
    Ok((name, skip_lwsp(value)))
}
