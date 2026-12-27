//! textproto's `readMIMEHeader`, as a part's header block is read.

use super::{Headers, MAX_PART_HEADER_BYTES, MAX_PART_HEADERS, Reader, TOO_LARGE, skip_lwsp};
use crate::gostr::quote;
use crate::mime::token_char;

/// textproto's `trim`: SP and HTAB only.
fn trim_sp_tab(b: &[u8]) -> &[u8] {
    let mut b = skip_lwsp(b);
    while let [rest @ .., b' ' | b'\t'] = b {
        b = rest;
    }
    b
}

/// textproto's `validHeaderValueByte`: HTAB, SP, VCHAR and obs-text.
fn header_value_byte(c: u8) -> bool {
    c == b'\t' || (0x20..0x7f).contains(&c) || c >= 0x80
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
    let malformed = || format!("malformed MIME header line: {}", quote(kv));
    let colon = kv.iter().position(|b| *b == b':').unwrap_or_default();
    let (key, value) = (&kv[..colon], &kv[colon + 1..]);
    // canonicalMIMEHeaderKey: token bytes are canonicalized; keys with spaces are
    // accepted as they are; anything else is malformed.
    let key = if key.is_empty() || !key.iter().all(|c| token_char(*c) || *c == b' ') {
        return Err(malformed());
    } else if key.contains(&b' ') {
        String::from_utf8_lossy(key).into_owned()
    } else {
        crate::proxy::canonical_header(&String::from_utf8_lossy(key))
    };
    if !value.iter().all(|c| header_value_byte(*c)) {
        // canonicalMIMEHeaderKey rewrote the key inside kv before this check.
        let line = [key.as_bytes(), b":", value].concat();
        return Err(format!("malformed MIME header line: {}", quote(line)));
    }
    Ok((key, skip_lwsp(value).to_vec()))
}
