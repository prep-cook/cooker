//! Private key normalization and RSA parsing.

use super::*;

/// Go's `base64.StdEncoding.DecodeString`: padded, line breaks ignored, non-zero
/// trailing bits accepted. The error is the `CorruptInputError` offset Go reports
/// ("illegal base64 data at input byte N"), from the same quantum-by-quantum scan
/// (encoding/base64 decodeQuantum).
fn std_decode(src: &[u8]) -> Result<Vec<u8>, usize> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    };
    let newline = |c: u8| c == b'\n' || c == b'\r';
    let mut out = Vec::with_capacity(src.len() / 4 * 3);
    let mut si = 0;
    while si < src.len() {
        let mut quantum = [0u8; 4];
        let mut len = 4;
        let mut trailing = None;
        let mut j = 0;
        while j < 4 {
            if si == src.len() {
                if j == 0 {
                    return Ok(out);
                }
                return Err(si - j);
            }
            let c = src[si];
            si += 1;
            if let Some(v) = value(c) {
                quantum[j] = v;
                j += 1;
                continue;
            }
            if newline(c) {
                continue;
            }
            if c != b'=' || j < 2 {
                return Err(si - 1);
            }
            if j == 2 {
                // "==" is expected; the first "=" is consumed.
                while si < src.len() && newline(src[si]) {
                    si += 1;
                }
                if si == src.len() {
                    return Err(src.len());
                }
                if src[si] != b'=' {
                    return Err(si - 1);
                }
                si += 1;
            }
            while si < src.len() && newline(src[si]) {
                si += 1;
            }
            if si < src.len() {
                trailing = Some(si);
            }
            len = j;
            break;
        }
        let v = u32::from(quantum[0]) << 18
            | u32::from(quantum[1]) << 12
            | u32::from(quantum[2]) << 6
            | u32::from(quantum[3]);
        out.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8][..len - 1]);
        if let Some(at) = trailing {
            return Err(at);
        }
    }
    Ok(out)
}

/// One PEM block (`encoding/pem.Block`).
#[derive(Clone, PartialEq, Eq)]
pub struct PemBlock {
    pub kind: String,
    pub headers: BTreeMap<String, String>,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for PemBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PemBlock")
            .field("kind", &self.kind)
            .field("headers", &self.headers)
            .field("bytes", &crate::redact::MASK)
            .finish()
    }
}

/// `pem.getLine`: the line without its newline, a trailing `\r` and trailing spaces or
/// tabs; the rest; and the bytes consumed.
fn get_line(data: &[u8]) -> (&[u8], &[u8], usize) {
    let (mut i, j) = match data.iter().position(|b| *b == b'\n') {
        None => (data.len(), data.len()),
        Some(i) => (i, i + 1),
    };
    if j > i && i > 0 && data[i - 1] == b'\r' {
        i -= 1;
    }
    let mut line = &data[..i];
    while let [rest @ .., b' ' | b'\t'] = line {
        line = rest;
    }
    (line, &data[j..], j)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn rfind(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

/// Go 1.26 `pem.Decode`: the first END line, the last BEGIN line before it, headers,
/// and the base64 body; `None` when no block parses.
pub fn pem_decode(data: &[u8]) -> Option<PemBlock> {
    const START: &[u8] = b"\n-----BEGIN ";
    const END: &[u8] = b"\n-----END ";
    const EOL: &[u8] = b"-----";
    let mut rest = data;
    let mut end_trailer_index: isize = 0;
    loop {
        if end_trailer_index < 0 || end_trailer_index as usize > rest.len() {
            return None;
        }
        rest = &rest[end_trailer_index as usize..];
        let mut end_index = find(rest, END)? as isize;
        end_trailer_index = end_index + END.len() as isize;
        let Some(begin) = rfind(&rest[..end_index as usize], &START[1..]) else {
            continue;
        };
        if begin > 0 && rest[begin - 1] != b'\n' {
            continue;
        }
        let skip = (begin + START.len() - 1) as isize;
        rest = &rest[skip as usize..];
        end_index -= skip;
        end_trailer_index -= skip;
        let (type_line, next, consumed) = get_line(rest);
        rest = next;
        end_index -= consumed as isize;
        end_trailer_index -= consumed as isize;
        let Some(kind) = type_line.strip_suffix(EOL) else {
            continue;
        };
        let mut headers = BTreeMap::new();
        loop {
            if rest.is_empty() {
                return None;
            }
            let (line, next, consumed) = get_line(rest);
            let Some(colon) = line.iter().position(|b| *b == b':') else {
                break;
            };
            let key = String::from_utf8_lossy(trim_space(&line[..colon])).into_owned();
            let value = String::from_utf8_lossy(trim_space(&line[colon + 1..])).into_owned();
            headers.insert(key, value);
            rest = next;
            end_index -= consumed as isize;
            end_trailer_index -= consumed as isize;
        }
        if !headers.is_empty() && end_index < 0 {
            continue;
        }
        if end_trailer_index < 0 || end_trailer_index as usize > rest.len() {
            continue;
        }
        let trailer = &rest[end_trailer_index as usize..];
        let trailer_len = kind.len() + EOL.len();
        if trailer.len() < trailer_len {
            continue;
        }
        let (end_line, rest_of_end_line) = trailer.split_at(trailer_len);
        if !end_line.starts_with(kind) || !end_line.ends_with(EOL) {
            continue;
        }
        if !get_line(rest_of_end_line).0.is_empty() {
            continue;
        }
        let mut bytes = Vec::new();
        if end_index > 0 {
            let body: Vec<u8> = rest[..end_index as usize]
                .iter()
                .copied()
                .filter(|b| *b != b' ' && *b != b'\t')
                .collect();
            match std_decode(&body) {
                Ok(decoded) => bytes = decoded,
                Err(_) => continue,
            }
        }
        return Some(PemBlock {
            kind: String::from_utf8_lossy(kind).into_owned(),
            headers,
            bytes,
        });
    }
}

/// `pem.EncodeToMemory`: `Proc-Type` first, other headers sorted, then the body in
/// 64-column base64 lines.
pub fn pem_encode(block: &PemBlock) -> String {
    let mut out = format!("-----BEGIN {}-----\n", block.kind);
    if !block.headers.is_empty() {
        if let Some(value) = block.headers.get("Proc-Type") {
            out.push_str(&format!("Proc-Type: {value}\n"));
        }
        for (key, value) in &block.headers {
            if key != "Proc-Type" {
                out.push_str(&format!("{key}: {value}\n"));
            }
        }
        out.push('\n');
    }
    let encoded = base64::engine::general_purpose::STANDARD.encode(&block.bytes);
    for line in encoded.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push('\n');
    }
    out.push_str(&format!("-----END {}-----\n", block.kind));
    out
}

/// `stripANSIEscape`: OSC sequences up to BEL or ST, CSI sequences up to their final
/// letter, and lone ESC characters.
fn strip_ansi(s: &str) -> String {
    let input: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < input.len() {
        let c = input[i];
        if c != '\u{1b}' {
            out.push(c);
            i += 1;
            continue;
        }
        if i + 1 >= input.len() {
            i += 1;
            continue;
        }
        match input[i + 1] {
            ']' => {
                i += 2;
                while i < input.len() {
                    if input[i] == '\u{7}' {
                        break;
                    }
                    if input[i] == '\u{1b}' && i + 1 < input.len() && input[i + 1] == '\\' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            '[' => {
                i += 2;
                while i < input.len() {
                    if input[i].is_ascii_alphabetic() {
                        break;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    out
}

/// `rebuildPEM`: the base64 alphabet between the markers of a block that lost its line
/// structure.
fn rebuild_pem(raw: &str) -> Result<String, String> {
    let kind = if raw.contains("RSA PRIVATE KEY") {
        "RSA PRIVATE KEY"
    } else {
        "PRIVATE KEY"
    };
    let header = format!("-----BEGIN {kind}-----");
    let footer = format!("-----END {kind}-----");
    let (Some(start), Some(end)) = (raw.find(&header), raw.find(&footer)) else {
        return Err("missing pem markers".into());
    };
    if end <= start {
        return Err("missing pem markers".into());
    }
    let payload: String = raw[start + header.len()..end]
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        .collect();
    if payload.is_empty() {
        return Err("private_key base64 payload empty".into());
    }
    let der = std_decode(payload.as_bytes())
        .map_err(|at| format!("private_key base64 decode failed: illegal base64 data at input byte {at}"))?;
    Ok(pem_encode(&PemBlock {
        kind: kind.into(),
        headers: BTreeMap::new(),
        bytes: der,
    }))
}

/// A parsed RSA private key and its PKCS#1 DER (`x509.MarshalPKCS1PrivateKey`).
fn pkcs1_der(rsa: &btls::rsa::Rsa<btls::pkey::Private>) -> Result<Vec<u8>, String> {
    rsa.private_key_to_der().map_err(|e| e.to_string())
}

/// `x509.ParsePKCS1PrivateKey`. The error is Go's for trailing data and a generic
/// x509 message otherwise.
// ponytail: Go also accepts keys that omit the CRT values and multi-prime keys, which
// BoringSSL rejects; Google issues neither. Other parse errors carry no asn1 detail.
pub(super) fn parse_pkcs1(der: &[u8]) -> Result<btls::rsa::Rsa<btls::pkey::Private>, String> {
    const FAILED: &str = "x509: failed to parse private key";
    let key = btls::rsa::Rsa::private_key_from_der(der).map_err(|_| FAILED)?;
    // BoringSSL's d2i parser stops after the key; asn1.Unmarshal rejects what follows,
    // before any key validation.
    if !single_sequence(der) {
        return Err("asn1: syntax error: trailing data".into());
    }
    if !key.check_key().unwrap_or(false) {
        return Err(FAILED.into());
    }
    Ok(key)
}

/// Whether `der` is exactly one DER SEQUENCE, nothing after it.
fn single_sequence(der: &[u8]) -> bool {
    let [0x30, first, rest @ ..] = der else {
        return false;
    };
    let (len, header) = match *first {
        n if n < 0x80 => (usize::from(n), 2),
        n @ 0x81..=0x84 => {
            let k = usize::from(n & 0x7f);
            let Some(bytes) = rest.get(..k) else {
                return false;
            };
            (bytes.iter().fold(0usize, |a, b| a << 8 | usize::from(*b)), 2 + k)
        }
        _ => return false,
    };
    header.checked_add(len) == Some(der.len())
}

/// PKCS#8: `Err(true)` for a parsed non-RSA key, `Err(false)` for unparseable input.
pub(super) fn parse_pkcs8_rsa(der: &[u8]) -> Result<btls::rsa::Rsa<btls::pkey::Private>, bool> {
    let key = btls::pkey::PKey::private_key_from_pkcs8(der).map_err(|_| false)?;
    key.rsa().map_err(|_| true)
}

/// `ensureRSAPrivateKey`.
// ponytail: x509 parse errors carry BoringSSL's reason rather than Go's encoding/asn1
// text; which inputs fail matches.
fn ensure_rsa(block: PemBlock) -> Result<PemBlock, String> {
    let pkcs1 = |bytes: Vec<u8>| PemBlock {
        kind: "RSA PRIVATE KEY".into(),
        headers: BTreeMap::new(),
        bytes,
    };
    match block.kind.as_str() {
        "RSA PRIVATE KEY" => match parse_pkcs1(&block.bytes) {
            Ok(_) => Ok(block),
            Err(e) => Err(format!("private_key invalid rsa: {e}")),
        },
        "PRIVATE KEY" => match parse_pkcs8_rsa(&block.bytes) {
            Ok(rsa) => Ok(pkcs1(pkcs1_der(&rsa)?)),
            Err(true) => Err("private_key is not an RSA key".into()),
            Err(false) => Err("private_key invalid pkcs8: x509: failed to parse private key".into()),
        },
        _ => {
            if let Ok(rsa) = parse_pkcs1(&block.bytes) {
                return Ok(pkcs1(pkcs1_der(&rsa)?));
            }
            if let Ok(rsa) = parse_pkcs8_rsa(&block.bytes) {
                return Ok(pkcs1(pkcs1_der(&rsa)?));
            }
            Err("private_key uses unsupported format".into())
        }
    }
}

/// `sanitizePrivateKey`: a valid `RSA PRIVATE KEY` PEM block for a pasted key.
pub fn sanitize_private_key(raw: &str) -> Result<String, String> {
    let pk = raw.replace("\r\n", "\n").replace('\r', "\n");
    let pk = strip_ansi(&pk);
    let pk = String::from_utf8_lossy(trim_space(pk.as_bytes())).into_owned();
    let normalized = if pem_decode(pk.as_bytes()).is_some() {
        pk
    } else {
        rebuild_pem(&pk).map_err(|e| format!("private_key is not valid pem: {e}"))?
    };
    let block = pem_decode(normalized.as_bytes()).ok_or("private_key pem decode failed")?;
    Ok(pem_encode(&ensure_rsa(block)?))
}

/// `NormalizeServiceAccountMap`: a copy whose `private_key` is a valid RSA PEM block.
pub fn normalize_service_account(sa: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let pk = sa.get("private_key").and_then(Value::as_str).unwrap_or_default();
    if pk.trim().is_empty() {
        return Err("service account missing private_key".into());
    }
    let mut out = sa.clone();
    out.insert("private_key".into(), Value::String(sanitize_private_key(pk)?));
    Ok(out)
}
