pub(super) fn char_token<'a>(raw: &'a str, pos: &mut usize, limit: usize) -> Result<&'a str, String> {
    let start = *pos;
    for (i, c) in raw[start..].char_indices() {
        if c == ' ' {
            *pos = start + i + 1;
            return Ok(&raw[start..start + i]);
        }
        if i == limit {
            return Err(format!("token too long: {} expected 1x{limit}", &raw[start..start + i]));
        }
        if !(c.is_ascii_alphanumeric() || c == '+' || c == '/') {
            return Err(format!("invalid ice-char token: {c}"));
        }
    }
    *pos = raw.len();
    Ok(&raw[start..])
}

/// `readCandidateStringToken`.
pub(super) fn string_token<'a>(raw: &'a str, pos: &mut usize) -> &'a str {
    let start = *pos;
    match raw[start..].find(' ') {
        Some(i) => {
            *pos = start + i + 1;
            &raw[start..start + i]
        }
        None => {
            *pos = raw.len();
            &raw[start..]
        }
    }
}

/// `readCandidateDigitToken`.
pub(super) fn digit_token(raw: &str, pos: &mut usize, limit: usize) -> Result<u64, String> {
    let start = *pos;
    let mut value: u64 = 0;
    for (i, c) in raw[start..].char_indices() {
        if c == ' ' {
            *pos = start + i + 1;
            return Ok(value);
        }
        if i == limit {
            return Err(format!("token too long: {} expected 1x{limit}", &raw[start..start + i]));
        }
        if !c.is_ascii_digit() {
            return Err(format!("invalid digit token: {c}"));
        }
        value = value * 10 + u64::from(c as u8 - b'0');
    }
    *pos = raw.len();
    Ok(value)
}

/// `readCandidatePort`.
pub(super) fn port_token(raw: &str, pos: &mut usize) -> Result<u16, String> {
    let port = digit_token(raw, pos, 5)?;
    u16::try_from(port).map_err(|_| format!("invalid RFC 4566 port {port}"))
}

/// `tryReadRelativeAddrs`; only advances when the next token is `raddr`.
pub(super) fn relative_addresses(raw: &str, pos: &mut usize) -> Result<(), String> {
    let mut next = *pos;
    if string_token(raw, &mut next) != "raddr" {
        return Ok(());
    }
    let fail = |what: &str| format!("failed to parse related addresses: expected {what} in {raw}");
    if next >= raw.len() {
        return Err(fail("raddr value"));
    }
    string_token(raw, &mut next);
    if next >= raw.len() {
        return Err(fail("rport"));
    }
    if string_token(raw, &mut next) != "rport" {
        return Err(fail("rport"));
    }
    if next >= raw.len() {
        return Err(fail("rport value"));
    }
    port_token(raw, &mut next).map_err(|e| format!("failed to parse related addresses: {e}"))?;
    *pos = next;
    Ok(())
}

pub(super) fn passive_tcp(raw: &str) -> Result<bool, String> {
    let tcp_type = extensions(raw).map_err(|e| format!("failed to parse extension: {e}"))?;
    match tcp_type.to_ascii_lowercase().as_str() {
        "passive" => Ok(true),
        "" | "active" | "so" => Ok(false),
        _ => Err(format!(
            "failed to parse TCP type: invalid or unsupported TCPtype {tcp_type}"
        )),
    }
}

fn extensions(raw: &str) -> Result<String, String> {
    if raw.starts_with(' ') {
        return Err(format!("failed to parse extension: unexpected space {raw}"));
    }
    let mut tcp_type = String::new();
    let mut i = 0;
    while i < raw.len() {
        let key = byte_string(raw, &mut i).map_err(|e| format!("failed to parse extension: failed to read key {e}"))?;
        let mut value = "";
        if i < raw.len() {
            value =
                byte_string(raw, &mut i).map_err(|e| format!("failed to parse extension: failed to read value {e}"))?;
        }
        if key == "tcptype" {
            value.clone_into(&mut tcp_type);
        }
    }
    Ok(tcp_type)
}

/// `readCandidateByteString`.
fn byte_string<'a>(raw: &'a str, pos: &mut usize) -> Result<&'a str, String> {
    let start = *pos;
    for (i, c) in raw[start..].char_indices() {
        if c == ' ' {
            *pos = start + i + 1;
            return Ok(&raw[start..start + i]);
        }
        if matches!(c, '\0' | '\n' | '\r') || u32::from(c) > 0xff {
            return Err(format!("invalid byte-string character: {c}"));
        }
    }
    *pos = raw.len();
    Ok(&raw[start..])
}
