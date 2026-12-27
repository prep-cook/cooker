//! textproto's `readMIMEHeader`, as a part's header block is read.

use super::syntax::{HeaderFieldError, parse_header_field};
use super::{Headers, MAX_PART_HEADER_BYTES, MAX_PART_HEADERS, Reader, TOO_LARGE, skip_lwsp};
use crate::gostr::quote;

/// textproto's `trim`: SP and HTAB only.
fn trim_sp_tab(b: &[u8]) -> &[u8] {
    let mut b = skip_lwsp(b);
    while let [rest @ .., b' ' | b'\t'] = b {
        b = rest;
    }
    b
}

impl<'a> Reader<'a> {
    /// textproto's `readMIMEHeader`; `Ok(None)` is its `io.EOF`.
    pub(super) fn headers(&mut self) -> Result<Option<Headers>, String> {
        // Go 1.26.4, v8.0.35's release toolchain, quotes these lines with %q.
        if matches!(self.body.get(self.pos), Some(b' ' | b'\t')) {
            let body: &'a [u8] = self.body;
            let start = self.pos;
            // A dropped line is at least 4095 bytes, so the limit refuses it first.
            let line = self.text_line().unwrap_or(&body[start..]);
            // readLineSlice(80): the diagnostic reads at most 80 bytes of the line.
            if line.len() > 80 {
                return Err(TOO_LARGE.into());
            }
            return Err(format!("malformed MIME header initial line: {}", quote(line)));
        }
        let mut headers = Vec::new();
        let start = self.pos;
        loop {
            // readContinuedLineSlice: the first line must hold the colon; lines that
            // start with SP or HTAB join it after one space.
            let Some(first) = self.text_line() else {
                // A long unterminated line is dropped whole, and still counts against the limit.
                if self.pos - start > MAX_PART_HEADER_BYTES {
                    return Err(TOO_LARGE.into());
                }
                return Ok(None);
            };
            if first.is_empty() {
                return Ok(Some(headers));
            }
            if headers.len() == MAX_PART_HEADERS || self.pos - start > MAX_PART_HEADER_BYTES {
                return Err(TOO_LARGE.into());
            }
            if !first.contains(&b':') {
                return Err(format!("malformed MIME header: missing colon: {}", quote(first)));
            }
            let kv = self.unfold(first, start)?;
            headers.push(header_field(&kv)?);
        }
    }

    /// `first` with the continuation lines that follow it joined on by single spaces.
    /// A line that takes the header block, begun at `start`, past its limit is not copied.
    fn unfold(&mut self, first: &[u8], start: usize) -> Result<Vec<u8>, String> {
        let mut kv = trim_sp_tab(first).to_vec();
        loop {
            let spaces = self.body[self.pos..]
                .iter()
                .take_while(|c| matches!(c, b' ' | b'\t'))
                .count();
            if spaces == 0 {
                break;
            }
            self.pos += spaces;
            let line = self.text_line();
            if self.pos - start > MAX_PART_HEADER_BYTES {
                return Err(TOO_LARGE.into());
            }
            kv.push(b' ');
            let Some(line) = line else {
                break;
            };
            kv.extend_from_slice(trim_sp_tab(line));
        }
        Ok(kv)
    }
}

/// The canonical name and the value of one unfolded header line.
fn header_field(kv: &[u8]) -> Result<(String, Vec<u8>), String> {
    let canonical = |name: &str| {
        if name.contains(' ') {
            name.to_owned()
        } else {
            crate::proxy::canonical_header(name)
        }
    };
    // This reader has accepted MIME token characters, including braces, in part names.
    match parse_header_field(kv, true) {
        Ok((name, value)) if !name.is_empty() => Ok((canonical(name), value.to_vec())),
        Err(HeaderFieldError::Value(name, value)) => {
            let line = [canonical(name).as_bytes(), b":", value].concat();
            Err(format!("malformed MIME header line: {}", quote(line)))
        }
        _ => Err(format!("malformed MIME header line: {}", quote(kv))),
    }
}
