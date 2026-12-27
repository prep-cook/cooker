//! The relay's chunks as whole SSE events.

use bytes::Bytes;

use crate::gemini::MAX_LINE;
use crate::json as gj;

/// The relay can send bare JSON or SSE. A bare JSON chunk is one whole event; SSE can be cut
/// anywhere, so an event waits for its blank line or the chunk that makes its data whole JSON.
#[derive(Default)]
pub(super) struct Framer {
    /// The unfinished SSE event. One past [`MAX_LINE`], the Gemini scanner's event limit, goes
    /// to the scanner, which refuses it.
    pending: Vec<u8>,
    /// The current line holds nothing, or only its CR.
    blank: bool,
    /// How far the data of the unfinished event has come.
    data: Data,
}

impl Framer {
    /// The events `payload` completes.
    pub(super) fn feed(&mut self, payload: &[u8]) -> Option<Bytes> {
        if self.pending.is_empty() {
            let text = crate::gostr::trim_space(payload);
            if text.is_empty() || text == b"[DONE]" {
                return None;
            }
            if text.starts_with(b"{") || text.starts_with(b"[") {
                return Some(sse_event(text).into());
            }
        }
        let held = self.pending.len();
        let mut whole = 0;
        for (at, &byte) in payload.iter().enumerate() {
            self.data.read(byte);
            match byte {
                b'\n' => {
                    if self.blank {
                        whole = held + at + 1;
                        self.data = Data::default();
                    }
                    self.blank = true;
                }
                b'\r' => {}
                _ => self.blank = false,
            }
        }
        self.pending.extend_from_slice(payload);
        if self.data.json == Json::Closed && matches!(self.data.last, b'}' | b']') {
            if gj::valid(&event_data(crate::gostr::trim_space(&self.pending[whole..]))) {
                return self.finish();
            }
            // More bytes cannot repair it, so it is not checked again.
            self.data.json = Json::Other;
        }
        if self.pending.len() - whole > MAX_LINE {
            whole = self.pending.len();
            self.data = Data::default();
        }
        if whole == 0 {
            return None;
        }
        let rest = self.pending.split_off(whole);
        Some(std::mem::replace(&mut self.pending, rest).into())
    }

    /// The last event, which the relay may leave without its blank line.
    pub(super) fn finish(&mut self) -> Option<Bytes> {
        if self.pending.is_empty() {
            return None;
        }
        let end: &[u8] = if self.blank { b"\n" } else { b"\n\n" };
        self.pending.extend_from_slice(end);
        self.blank = true;
        self.data = Data::default();
        Some(std::mem::take(&mut self.pending).into())
    }

    /// The event that still waits for its end.
    pub(super) fn unfinished(&self) -> &[u8] {
        &self.pending
    }
}

/// Follows one event's data lines, each byte once: the relay can cut an event into any number
/// of chunks, so reading the whole event again after each would cost the square of its size.
#[derive(Default)]
struct Data {
    /// The bytes of `data:` the current line has matched.
    field: usize,
    /// The current line is no data line.
    skip: bool,
    /// The event's last byte that is no white space; 0 before the first.
    last: u8,
    json: Json,
    /// The JSON is inside a string, and there after a backslash.
    string: bool,
    escaped: bool,
}

/// The one JSON object or array an event's data holds.
#[derive(Clone, Copy, Default, PartialEq)]
enum Json {
    #[default]
    Unread,
    /// This many brackets are open.
    Open(usize),
    /// Its brackets are closed; whether it is valid is not known yet.
    Closed,
    /// The data is no single object or array.
    Other,
}

impl Data {
    fn read(&mut self, byte: u8) {
        const FIELD: &[u8] = b"data:";
        let space = byte.is_ascii_whitespace();
        // White space before the event's first line does not count.
        let leading = space && self.last == 0;
        if !space {
            self.last = byte;
        }
        if byte == b'\n' {
            (self.field, self.skip) = (0, false);
        } else if self.skip || leading {
        } else if self.field == FIELD.len() {
            self.json(byte);
        } else if byte == FIELD[self.field] {
            self.field += 1;
        } else {
            self.skip = true;
        }
    }

    fn json(&mut self, byte: u8) {
        if self.string {
            match byte {
                _ if self.escaped => self.escaped = false,
                b'\\' => self.escaped = true,
                b'"' => self.string = false,
                _ => {}
            }
            return;
        }
        self.json = match (self.json, byte) {
            (json, b' ' | b'\t' | b'\r') => json,
            (Json::Unread, b'{' | b'[') => Json::Open(1),
            (Json::Open(depth), b'{' | b'[') => Json::Open(depth + 1),
            (Json::Open(1), b'}' | b']') => Json::Closed,
            (Json::Open(depth), b'}' | b']') => Json::Open(depth - 1),
            (Json::Open(depth), _) => {
                self.string = byte == b'"';
                Json::Open(depth)
            }
            (Json::Unread | Json::Closed | Json::Other, _) => Json::Other,
        };
    }
}

/// The data lines of one SSE event, joined.
pub(super) fn event_data(event: &[u8]) -> Vec<u8> {
    let lines = event.split(|byte| *byte == b'\n');
    let data: Vec<_> = lines.filter_map(|line| line.strip_prefix(b"data:")).collect();
    data.join(&b'\n')
}

pub(super) fn sse_event(body: &[u8]) -> Vec<u8> {
    [b"data: ".as_slice(), body, b"\n\n"].concat()
}

#[cfg(test)]
mod tests {
    use super::{Framer, MAX_LINE, event_data, gj};

    #[test]
    fn an_unfinished_event_is_held_up_to_the_scanner_limit() {
        let mut framer = Framer::default();
        let half = vec![b'x'; MAX_LINE / 2];
        assert!(framer.feed(&half).is_none());
        assert!(framer.feed(&half).is_none());
        assert_eq!(framer.feed(b"x").map(|event| event.len()), Some(MAX_LINE + 1));
        assert!(framer.pending.is_empty());
    }

    /// Every byte of the text could end the JSON.
    #[test]
    fn a_long_event_of_brackets_in_single_bytes_is_one_event() {
        let mut framer = Framer::default();
        let event = format!("data: {{\"text\":\"{}\"}}", "}".repeat(2 << 20));
        let (last, head) = event.as_bytes().split_last().unwrap();
        for byte in head {
            assert!(framer.feed(&[*byte]).is_none());
        }
        let whole = framer.feed(&[*last]).unwrap();
        assert!(whole == format!("{event}\n\n"));
    }

    /// An event without its blank line ends with the byte that makes its data whole JSON.
    #[test]
    fn data_ends_where_the_whole_event_becomes_valid() {
        for event in [
            r#"data: {"a":"\"}{\\"}"#,
            "data: [{\"a\":1},\ndata:{\"b\":[]}]",
            ": it's \"a {comment\r\ndata: {\"a\":\r\ndata: {}}",
            " \r\n data: {\"a\":[1]}",
            "id: }\ndata: {}",
            // Closed but never valid, or more than one value.
            "data: {]\ndata: }",
            "data: {\"a\"}",
            "data: {\"a\":1}}",
            "dat: {}",
        ] {
            let mut framer = Framer::default();
            let mut open = Vec::new();
            for byte in event.bytes() {
                open.push(byte);
                let text = crate::gostr::trim_space(&open);
                let ends = (text.ends_with(b"}") || text.ends_with(b"]")) && gj::valid(&event_data(text));
                let out = framer.feed(&[byte]);
                assert_eq!(out.is_some(), ends, "{event:?} at {}", open.len());
                if ends {
                    open.clear();
                }
            }
        }
    }
}
