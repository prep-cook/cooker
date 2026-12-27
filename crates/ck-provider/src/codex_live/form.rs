//! Multipart and quoted-printable reading.

use super::MediaType;
use crate::multipart::{MAX_BOUNDARY, MAX_PARTS};

pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    nl: &'static [u8],
    dash_boundary: Vec<u8>,
    parts_read: usize,
}

enum Scan {
    Data,
    End,
    UnexpectedEof,
}

const TOO_LARGE: &str = "multipart: message too large";

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8], boundary: &str) -> Self {
        Self {
            buf,
            pos: 0,
            nl: b"\r\n",
            dash_boundary: format!("--{boundary}").into_bytes(),
            parts_read: 0,
        }
    }

    fn read_slice(&mut self) -> (&'a [u8], bool) {
        let rest = &self.buf[self.pos..];
        match rest.iter().position(|&b| b == b'\n') {
            Some(i) => {
                self.pos += i + 1;
                (&rest[..=i], false)
            }
            None => {
                self.pos = self.buf.len();
                (rest, true)
            }
        }
    }

    fn is_final_boundary(&self, line: &[u8]) -> bool {
        line.strip_prefix(self.dash_boundary.as_slice())
            .and_then(|rest| rest.strip_prefix(b"--"))
            .map(skip_lwsp)
            .is_some_and(|rest| rest.is_empty() || rest == self.nl)
    }

    fn is_boundary_delimiter_line(&mut self, line: &[u8]) -> bool {
        let Some(rest) = line.strip_prefix(self.dash_boundary.as_slice()).map(skip_lwsp) else {
            return false;
        };
        if self.parts_read == 0 && rest == b"\n" {
            self.nl = b"\n";
        }
        rest == self.nl
    }

    /// `NextPart`; `None` is (a wrapped) `io.EOF`.
    pub fn next_part(&mut self) -> Result<Option<Part>, String> {
        // The client names the boundary, and every preamble line is compared with it.
        if self.dash_boundary.len() > "--".len() + MAX_BOUNDARY {
            return Err(format!("multipart: boundary is longer than {MAX_BOUNDARY} characters"));
        }
        let mut expect_new_part = false;
        loop {
            let (line, eof) = self.read_slice();
            if eof && self.is_final_boundary(line) {
                return Ok(None);
            }
            if eof {
                // `multipart: NextPart: EOF` wraps io.EOF, which the caller's
                // `errors.Is(err, io.EOF)` treats as the end of the form.
                return Ok(None);
            }
            if self.is_boundary_delimiter_line(line) {
                if self.parts_read == MAX_PARTS {
                    return Err(TOO_LARGE.into());
                }
                self.parts_read += 1;
                return self.headers();
            }
            if self.is_final_boundary(line) {
                return Ok(None);
            }
            if expect_new_part {
                return Err(format!(
                    "multipart: expecting a new Part; got line {}",
                    crate::gostr::quote(line)
                ));
            }
            if self.parts_read == 0 {
                continue;
            }
            if line == self.nl {
                expect_new_part = true;
                continue;
            }
            return Err(format!(
                "multipart: unexpected line in Next(): {}",
                crate::gostr::quote(line)
            ));
        }
    }

    fn read_line(&mut self) -> Option<&'a [u8]> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let (line, _) = self.read_slice();
        Some(match line.strip_suffix(b"\n") {
            Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
            None => line,
        })
    }

    /// `readMIMEHeader` with `NextPart`'s limits (10000 headers, 10 MiB), then
    /// `FormName()` and the transfer encoding. EOF inside the headers is `io.EOF`.
    fn headers(&mut self) -> Result<Option<Part>, String> {
        let mut disposition: Option<String> = None;
        let mut encoding: Option<String> = None;
        self.refuse_folded_start()?;
        // `maxMIMEHeaders` and `maxMIMEHeaderSize` less the map overhead.
        let mut headers_left: i64 = 10_000;
        let mut memory_left: i64 = (10 << 20) - 400;
        let mut keys = std::collections::HashSet::new();
        loop {
            let Some(first) = self.read_line() else {
                return Ok(None);
            };
            if first.is_empty() {
                break;
            }
            if !first.contains(&b':') {
                return Err(format!(
                    "malformed MIME header: missing colon: {}",
                    crate::gostr::quote(first)
                ));
            }
            let kv = self.unfold_line(first);
            let (key, value) = split_header(&kv)?;
            headers_left -= 1;
            if headers_left < 0 {
                return Err(TOO_LARGE.into());
            }
            // Keys with a space are kept verbatim, so `Header.Get` never finds them.
            let canonical = if key.contains(&b' ') {
                String::from_utf8_lossy(key).into_owned()
            } else {
                String::from_utf8_lossy(key).to_ascii_lowercase()
            };
            if keys.insert(canonical.clone()) {
                memory_left -= key.len() as i64 + 200;
            }
            memory_left -= value.len() as i64;
            if memory_left < 0 {
                return Err(TOO_LARGE.into());
            }
            let slot = match canonical.as_str() {
                "content-disposition" => &mut disposition,
                "content-transfer-encoding" => &mut encoding,
                _ => continue,
            };
            slot.get_or_insert_with(|| String::from_utf8_lossy(value).into_owned());
        }
        Ok(Some(part(disposition, encoding)))
    }

    /// A header block may not begin with a continuation line.
    fn refuse_folded_start(&mut self) -> Result<(), String> {
        if matches!(self.buf.get(self.pos), Some(b' ' | b'\t')) {
            let Some(line) = self.read_line() else {
                return Ok(());
            };
            if line.len() > 80 {
                return Err(TOO_LARGE.into());
            }
            return Err(format!(
                "malformed MIME header initial line: {}",
                crate::gostr::quote(line)
            ));
        }
        Ok(())
    }

    /// `first` with the continuation lines that follow it joined on by single spaces.
    fn unfold_line(&mut self, first: &[u8]) -> Vec<u8> {
        let mut kv = trim_ascii_space(first).to_vec();
        loop {
            let spaces = self.buf[self.pos..]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count();
            if spaces == 0 {
                break;
            }
            self.pos += spaces;
            kv.push(b' ');
            match self.read_line() {
                Some(line) => kv.extend_from_slice(trim_ascii_space(line)),
                None => break,
            }
        }
        kv
    }

    /// The current part's body up to its closing boundary (`partReader`), and the
    /// read error that ended it early.
    pub fn body(&mut self) -> (Vec<u8>, Option<String>) {
        let mut nl_dash = self.nl.to_vec();
        nl_dash.extend_from_slice(&self.dash_boundary);
        let mut data = Vec::new();
        let mut total = 0;
        loop {
            let rest = &self.buf[self.pos..];
            let (n, scan) = scan_until_boundary(rest, &self.dash_boundary, &nl_dash, total);
            data.extend_from_slice(&rest[..n]);
            self.pos += n;
            total += n;
            match scan {
                Scan::Data => {}
                Scan::End => return (data, None),
                Scan::UnexpectedEof => return (data, Some("unexpected EOF".into())),
            }
        }
    }
}

/// What `NextPart` tells the caller about a part.
pub struct Part {
    /// `FormName()`.
    pub name: String,
    /// `Content-Transfer-Encoding: quoted-printable` (case-insensitive).
    pub quoted_printable: bool,
}

/// `io.ReadAll(quotedprintable.NewReader(part))` (mime/quotedprintable/reader.go):
/// `=XX` escapes (lower-case hex too), `=` soft breaks before LF or CRLF, a lone
/// `=` that is not followed by two hex digits kept literally, trailing white space
/// dropped. `read_error` is the part reader's own failure after `data`.
pub fn quoted_printable(data: &[u8], read_error: Option<String>) -> Result<Vec<u8>, String> {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        _ => Err(format!("quotedprintable: invalid hex byte 0x{b:02x}")),
    };
    let mut out = Vec::with_capacity(data.len());
    let mut rest = data;
    while !rest.is_empty() {
        // `ReadSlice('\n')`: the last line ends with the reader's error instead.
        let end = rest.iter().position(|&b| b == b'\n').map_or(rest.len(), |i| i + 1);
        let whole = &rest[..end];
        rest = &rest[end..];
        let at_eof = rest.is_empty() && !whole.ends_with(b"\n") && read_error.is_none();
        let kept = whole.len()
            - whole
                .iter()
                .rev()
                .take_while(|b| matches!(b, b'\n' | b'\r' | b' ' | b'\t'))
                .count();
        let mut line = whole[..kept].to_vec();
        let mut line_error = None;
        if line.ends_with(b"=") {
            let tail = &whole[kept..];
            let right = &tail[tail.iter().take_while(|b| matches!(b, b' ' | b'\t')).count()..];
            line.pop();
            if !right.starts_with(b"\n")
                && !right.starts_with(b"\r\n")
                && !(right.is_empty() && !line.is_empty() && at_eof)
            {
                line_error = Some(format!(
                    "quotedprintable: invalid bytes after =: {}",
                    crate::gostr::quote(right)
                ));
            }
        } else if whole.ends_with(b"\r\n") {
            line.extend_from_slice(b"\r\n");
        } else if whole.ends_with(b"\n") {
            line.push(b'\n');
        }
        let mut i = 0;
        while i < line.len() {
            let b = line[i];
            match b {
                b'=' => match line.get(i + 1..i + 3) {
                    Some(pair) => match hex(pair[0]).and_then(|hi| Ok(hi << 4 | hex(pair[1])?)) {
                        Ok(byte) => {
                            out.push(byte);
                            i += 3;
                            continue;
                        }
                        Err(_) if !matches!(line[i + 1], b'\r' | b'\n') => out.push(b'='),
                        Err(e) => return Err(e),
                    },
                    None if line.len() - i >= 2 && !matches!(line[i + 1], b'\r' | b'\n') => out.push(b'='),
                    None => return Err("unexpected EOF".into()),
                },
                b'\t' | b'\r' | b'\n' | 0x80..=0xff => out.push(b),
                b if !(b' '..=b'~').contains(&b) => {
                    return Err(format!("quotedprintable: invalid unescaped byte 0x{b:02x} in body"));
                }
                b => out.push(b),
            }
            i += 1;
        }
        if let Some(error) = line_error {
            return Err(error);
        }
    }
    read_error.map_or(Ok(out), Err)
}

fn scan_until_boundary(buf: &[u8], dash: &[u8], nl_dash: &[u8], total: usize) -> (usize, Scan) {
    if total == 0 {
        if buf.starts_with(dash) {
            return match match_after_prefix(buf, dash) {
                true => (0, Scan::End),
                false => (dash.len(), Scan::Data),
            };
        }
        if dash.starts_with(buf) {
            return (0, Scan::UnexpectedEof);
        }
    }
    if let Some(i) = buf.windows(nl_dash.len()).position(|w| w == nl_dash) {
        return match match_after_prefix(&buf[i..], nl_dash) {
            true => (i, Scan::End),
            false => (i + nl_dash.len(), Scan::Data),
        };
    }
    if nl_dash.starts_with(buf) {
        return (0, Scan::UnexpectedEof);
    }
    if let Some(i) = buf.iter().rposition(|&b| b == nl_dash[0])
        && nl_dash.starts_with(&buf[i..])
    {
        return (i, Scan::Data);
    }
    (buf.len(), Scan::UnexpectedEof)
}

fn match_after_prefix(buf: &[u8], prefix: &[u8]) -> bool {
    match buf.get(prefix.len()) {
        None => true,
        Some(b' ' | b'\t' | b'\r' | b'\n') => true,
        Some(b'-') => buf.get(prefix.len() + 1) == Some(&b'-'),
        Some(_) => false,
    }
}

fn skip_lwsp(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    &b[n..]
}

fn trim_ascii_space(b: &[u8]) -> &[u8] {
    let is_space = |c: &u8| matches!(c, b' ' | b'\t' | b'\n' | b'\r');
    let start = b.iter().position(|c| !is_space(c)).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !is_space(c)).map_or(start, |i| i + 1);
    &b[start..end]
}

fn is_header_field_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)
}

/// The key and the value, its leading blanks dropped, of one unfolded header line.
fn split_header(kv: &[u8]) -> Result<(&[u8], &[u8]), String> {
    let malformed = || format!("malformed MIME header line: {}", crate::gostr::quote(kv));
    let colon = kv.iter().position(|&b| b == b':').unwrap_or(kv.len());
    let (key, value) = (&kv[..colon], &kv[(colon + 1).min(kv.len())..]);
    if !key.iter().all(|&b| is_header_field_byte(b) || b == b' ') {
        return Err(malformed());
    }
    if value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(malformed());
    }
    let blank = value.iter().take_while(|&&b| b == b' ' || b == b'\t').count();
    Ok((key, &value[blank..]))
}

/// The part a header block names: its `form-data` name and its transfer encoding.
fn part(disposition: Option<String>, encoding: Option<String>) -> Part {
    let name = match disposition.map(|d| crate::mime::parse_media_type(&d)) {
        Some(MediaType::Ok(kind, params)) if kind == "form-data" => params.get("name").cloned().unwrap_or_default(),
        _ => String::new(),
    };
    Part {
        name,
        quoted_printable: encoding.is_some_and(|e| e.eq_ignore_ascii_case("quoted-printable")),
    }
}
