//! The part reader, ported from Go `mime/multipart`.
use super::{MAX_HEADER_BYTES, MAX_HEADERS, TOO_LARGE};
use ck_provider::gostr::quote;
use std::borrow::Cow;
use std::collections::HashMap;

/// Go `peekBufferSize`, the multipart reader's `bufio` size.
const PEEK_BUFFER: usize = 4096;

pub(super) struct Reader<'a, 'h> {
    pub(super) buf: &'a [u8],
    pub(super) pos: usize,
    pub(super) nl: &'static [u8],
    pub(super) dash_boundary: Vec<u8>,
    pub(super) parts_read: usize,
    pub(super) limited: bool,
    pub(super) hit_limit: &'h mut bool,
    /// Limited parse: the end of what Go's 4096-byte `bufio.Reader` has pulled from
    /// the `MaxBytesReader`, and whether that reader has returned the limit error.
    /// Modelled with an underlying reader that fills every read it is given.
    pub(super) window: usize,
    pub(super) over: bool,
}

/// `bufio.Reader.ReadSlice('\n')` in the limited parse.
enum Slice<'a> {
    Line(&'a [u8]),
    /// `bufio.ErrBufferFull`: 4096 bytes without a newline.
    Full(&'a [u8]),
    /// The read error, with what was buffered before it.
    Over(&'a [u8]),
}

enum Scan {
    Data,
    End,
    UnexpectedEof,
}

impl<'a> Reader<'a, '_> {
    /// `bufio.Reader.ReadSlice('\n')`: the line with its newline, and whether the
    /// body ended before one.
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
        let mut dash_dash = self.dash_boundary.clone();
        dash_dash.extend_from_slice(b"--");
        line.strip_prefix(dash_dash.as_slice())
            .map(skip_lwsp)
            .is_some_and(|rest| rest.is_empty() || rest == self.nl)
    }

    fn is_boundary_delimiter_line(&mut self, line: &[u8]) -> bool {
        let Some(rest) = line.strip_prefix(self.dash_boundary.as_slice()).map(skip_lwsp) else {
            return false;
        };
        // Go switches to bare-LF mode when the first delimiter line ends in "\n".
        if self.parts_read == 0 && rest == b"\n" {
            self.nl = b"\n";
        }
        rest == self.nl
    }

    /// Go `Reader.nextPart`; `None` is a clean end of the form.
    pub(super) fn next_part(&mut self) -> Result<Option<HashMap<String, String>>, String> {
        if self.dash_boundary == b"--" {
            return Err("multipart: boundary is empty".into());
        }
        let mut expect_new_part = false;
        loop {
            let line = if self.limited {
                match self.slice_go() {
                    Slice::Line(line) => line,
                    Slice::Full(_) => return Err("multipart: NextPart: bufio: buffer full".into()),
                    Slice::Over(_) => return Err(format!("multipart: NextPart: {}", self.end("EOF"))),
                }
            } else {
                let (line, eof) = self.read_slice();
                if eof && self.is_final_boundary(line) {
                    return Ok(None);
                }
                if eof {
                    return Err("multipart: NextPart: EOF".into());
                }
                line
            };
            if self.is_boundary_delimiter_line(line) {
                self.parts_read += 1;
                return self.headers();
            }
            if self.is_final_boundary(line) {
                return Ok(None);
            }
            if expect_new_part {
                return Err(format!(
                    "multipart: expecting a new Part; got line {}",
                    quote_start(line)
                ));
            }
            if self.parts_read == 0 {
                continue;
            }
            if line == self.nl {
                expect_new_part = true;
                continue;
            }
            return Err(format!("multipart: unexpected line in Next(): {}", quote_start(line)));
        }
    }

    /// bufio `fill` over the `MaxBytesReader`: a read of the free buffer space gets
    /// all of it, or the bytes left before the limit and the limit error.
    fn fill(&mut self) {
        let want = PEEK_BUFFER - (self.window - self.pos);
        let left = self.buf.len() - self.window;
        if want <= left {
            self.window += want;
        } else {
            self.window = self.buf.len();
            self.over = true;
        }
    }

    /// `bufio.Reader.ReadSlice('\n')` (the order of its checks matters: a newline,
    /// then the read error, then a full buffer).
    fn slice_go(&mut self) -> Slice<'a> {
        loop {
            let buffered = &self.buf[self.pos..self.window];
            if let Some(i) = buffered.iter().position(|&b| b == b'\n') {
                self.pos += i + 1;
                return Slice::Line(&buffered[..=i]);
            }
            if self.over {
                self.pos = self.window;
                return Slice::Over(buffered);
            }
            if buffered.len() >= PEEK_BUFFER {
                self.pos += PEEK_BUFFER;
                return Slice::Full(buffered);
            }
            self.fill();
        }
    }

    /// `bufio.Reader.ReadLine`: a line without its newline and whether it continues
    /// (a full buffer; a "\r" at its end is put back), or `None` for the read error.
    /// Bytes before the error come back as a line, the error with the next call.
    fn read_line_go(&mut self) -> Option<(&'a [u8], bool)> {
        match self.slice_go() {
            Slice::Full(line) => match line.strip_suffix(b"\r") {
                Some(line) => {
                    self.pos -= 1;
                    Some((line, true))
                }
                None => Some((line, true)),
            },
            Slice::Over([]) => None,
            Slice::Over(line) => Some((line, false)),
            Slice::Line(line) => {
                let line = &line[..line.len() - 1];
                Some((line.strip_suffix(b"\r").unwrap_or(line), false))
            }
        }
    }

    /// `textproto.Reader.readLineSlice`: the fragments of one line joined; the read
    /// error drops them. `Err` is `message too large` past `lim`.
    fn read_line_slice_go(&mut self, lim: usize) -> Result<Option<Cow<'a, [u8]>>, String> {
        let mut line: Option<Vec<u8>> = None;
        loop {
            let Some((part, more)) = self.read_line_go() else {
                return Ok(None);
            };
            if line.as_ref().map_or(0, Vec::len) + part.len() > lim {
                return Err(TOO_LARGE.into());
            }
            match (&mut line, more) {
                (None, false) => return Ok(Some(Cow::Borrowed(part))),
                (None, true) => line = Some(part.to_vec()),
                (Some(line), _) => line.extend_from_slice(part),
            }
            if !more {
                return Ok(line.map(Cow::Owned));
            }
        }
    }

    /// `textproto.Reader.skipSpace` (`ReadByte` fills an empty buffer).
    fn skip_space_go(&mut self) -> usize {
        let mut n = 0;
        loop {
            if self.pos == self.window {
                if self.over {
                    return n;
                }
                self.fill();
                continue;
            }
            if !matches!(self.buf[self.pos], b' ' | b'\t') {
                return n;
            }
            self.pos += 1;
            n += 1;
        }
    }

    /// One line of at most `lim` bytes of the headers that began at `start`: the
    /// limited parse reads it as Go does, a whole body as one line up to its newline.
    /// `None` is the end of the body.
    fn header_line(&mut self, start: usize, lim: usize) -> Result<Option<Cow<'a, [u8]>>, String> {
        let line = if self.limited {
            self.read_line_slice_go(lim)?
        } else {
            self.read_line().map(Cow::Borrowed)
        };
        if line.as_ref().is_some_and(|l| l.len() > lim) || self.pos - start > MAX_HEADER_BYTES {
            return Err(TOO_LARGE.into());
        }
        Ok(line)
    }

    /// The read error at the end of the body: `eof`, or the limit error.
    fn end(&mut self, eof: &str) -> String {
        if !self.limited {
            return eof.to_owned();
        }
        *self.hit_limit = true;
        crate::http::body_limit::MESSAGE.to_owned()
    }

    /// `textproto.Reader.readLineSlice`: one line without its "\n" or "\r\n";
    /// `None` at the end of the body.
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

    /// Go `readMIMEHeader`, keyed by lowercased name; the first value wins for
    /// `Header.Get`. EOF inside the headers ends the form cleanly, as in Go; the limit
    /// error fails it.
    fn headers(&mut self) -> Result<Option<HashMap<String, String>>, String> {
        let mut headers = HashMap::new();
        let (start, mut fields) = (self.pos, 0);
        // `Peek(1)`.
        if self.limited && self.pos == self.window && !self.over {
            self.fill();
        }
        let limited = self.limited;
        let visible = if limited { self.window } else { self.buf.len() };
        if matches!(self.buf[..visible].get(self.pos), Some(b' ' | b'\t')) {
            let Some(line) = self.header_line(start, 80)? else {
                return self.ended();
            };
            return Err(format!("malformed MIME header initial line: {}", quote_start(&line)));
        }
        loop {
            let Some(first) = self.header_line(start, MAX_HEADER_BYTES)? else {
                return self.ended();
            };
            let first = &*first;
            if first.is_empty() {
                return Ok(Some(headers));
            }
            fields += 1;
            if fields > MAX_HEADERS {
                return Err(TOO_LARGE.into());
            }
            if !first.contains(&b':') {
                return Err(format!("malformed MIME header: missing colon: {}", quote_start(first)));
            }
            // textproto trims spaces and tabs; a whole body keeps the wider trim.
            // ponytail: the limited parse only, where a cut line can end in "\r".
            let trim = if self.limited { go_trim } else { trim_ascii_space };
            let mut kv = trim(first).to_vec();
            loop {
                let spaces = if limited {
                    self.skip_space_go()
                } else {
                    let spaces = self.buf[self.pos..]
                        .iter()
                        .take_while(|&&b| b == b' ' || b == b'\t')
                        .count();
                    self.pos += spaces;
                    spaces
                };
                if spaces == 0 {
                    break;
                }
                kv.push(b' ');
                // Go stops at a continuation line it cannot read; the next line's read
                // reports the error.
                match self.header_line(start, MAX_HEADER_BYTES)? {
                    Some(line) => kv.extend_from_slice(trim(&line)),
                    None => break,
                }
            }
            add_field(&mut headers, &kv)?;
        }
    }

    /// The headers ended with the body: a clean end of the form at EOF.
    fn ended(&mut self) -> Result<Option<HashMap<String, String>>, String> {
        match self.limited {
            false => Ok(None),
            true => Err(self.end("EOF")),
        }
    }

    /// The current part's body, up to its closing boundary (Go `partReader`).
    pub(super) fn body(&mut self) -> Result<Vec<u8>, String> {
        if self.limited {
            return self.body_go();
        }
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
                Scan::End => return Ok(data),
                Scan::UnexpectedEof => return Err(self.end("unexpected EOF")),
            }
        }
    }
}

impl Reader<'_, '_> {
    /// `partReader.Read` until the part ends, over the bufio window: it scans what is
    /// buffered and fills only when the scan needs more (`Peek(len+1)`).
    fn body_go(&mut self) -> Result<Vec<u8>, String> {
        let mut nl_dash = self.nl.to_vec();
        nl_dash.extend_from_slice(&self.dash_boundary);
        let mut data = Vec::new();
        let (mut total, mut read_err) = (0, false);
        loop {
            let buffered = &self.buf[self.pos..self.window];
            let (n, end) = scan_go(buffered, &self.dash_boundary, &nl_dash, total, read_err);
            data.extend_from_slice(&buffered[..n]);
            self.pos += n;
            total += n;
            match end {
                Some(true) => return Ok(data),
                Some(false) => return Err(self.end("unexpected EOF")),
                None if n > 0 => {}
                None => {
                    let want = buffered.len() + 1;
                    while self.window - self.pos < want.min(PEEK_BUFFER) && !self.over {
                        self.fill();
                    }
                    read_err = self.window - self.pos < want;
                }
            }
        }
    }
}

/// Go `scanUntilBoundary`: the bytes that are part data, and `Some(true)` at the
/// boundary or `Some(false)` for the read error.
fn scan_go(buf: &[u8], dash: &[u8], nl_dash: &[u8], total: usize, read_err: bool) -> (usize, Option<bool>) {
    let err = read_err.then_some(false);
    if total == 0 {
        if buf.starts_with(dash) {
            return match match_after_go(buf, dash.len(), read_err) {
                -1 => (dash.len(), None),
                0 => (0, None),
                _ => (0, Some(true)),
            };
        }
        if dash.starts_with(buf) {
            return (0, err);
        }
    }
    if let Some(i) = buf.windows(nl_dash.len()).position(|w| w == nl_dash) {
        return match match_after_go(&buf[i..], nl_dash.len(), read_err) {
            -1 => (i + nl_dash.len(), None),
            0 => (i, None),
            _ => (i, Some(true)),
        };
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

/// Go `matchAfterPrefix`: +1 the boundary ends here, -1 it does not, 0 more input is
/// needed to tell.
fn match_after_go(buf: &[u8], prefix: usize, read_err: bool) -> i8 {
    match (buf.get(prefix), buf.get(prefix + 1)) {
        (None, _) => i8::from(read_err),
        (Some(b' ' | b'\t' | b'\r' | b'\n'), _) => 1,
        (Some(b'-'), None) => -i8::from(read_err),
        (Some(b'-'), Some(b'-')) => 1,
        _ => -1,
    }
}

/// Go `scanUntilBoundary` with the whole body buffered (the read error is set).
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

/// Go `matchAfterPrefix` at end of input: true when the boundary ends here.
fn match_after_prefix(buf: &[u8], prefix: &[u8]) -> bool {
    match buf.get(prefix.len()) {
        None => true,
        Some(b' ' | b'\t' | b'\r' | b'\n') => true,
        Some(b'-') => buf.get(prefix.len() + 1) == Some(&b'-'),
        Some(_) => false,
    }
}

/// Go `readMIMEHeader`'s checks of one field, kept by its lowercased name.
fn add_field(headers: &mut HashMap<String, String>, kv: &[u8]) -> Result<(), String> {
    let colon = kv.iter().position(|&b| b == b':').unwrap_or(kv.len());
    let (key, value) = (&kv[..colon], &kv[(colon + 1).min(kv.len())..]);
    if !key.iter().all(|&b| is_header_field_byte(b) || b == b' ')
        || value.iter().any(|&b| (b < 0x20 && b != b'\t') || b == 0x7f)
    {
        return Err(format!("malformed MIME header line: {}", quote_start(kv)));
    }
    // Keys with a space are kept but never canonicalized, so `Get` misses them.
    if !key.contains(&b' ') {
        let value = value.iter().skip_while(|&&b| b == b' ' || b == b'\t');
        headers
            .entry(String::from_utf8_lossy(key).to_ascii_lowercase())
            .or_insert_with(|| String::from_utf8_lossy(&value.copied().collect::<Vec<_>>()).into_owned());
    }
    Ok(())
}

/// The start of a body line, for an error: a line can be as long as the body.
fn quote_start(line: &[u8]) -> String {
    quote(&line[..line.len().min(80)])
}

fn skip_lwsp(b: &[u8]) -> &[u8] {
    let n = b.iter().take_while(|&&c| c == b' ' || c == b'\t').count();
    &b[n..]
}

/// textproto `trim`: spaces and tabs at both ends.
fn go_trim(b: &[u8]) -> &[u8] {
    let is_space = |c: &u8| matches!(c, b' ' | b'\t');
    let start = b.iter().position(|c| !is_space(c)).unwrap_or(b.len());
    let end = b.iter().rposition(|c| !is_space(c)).map_or(start, |i| i + 1);
    &b[start..end]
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
