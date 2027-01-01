//! The tokenizer counts one text projection of the shaped Responses request.

use ck_stream::Writer;
use serde::Deserialize;
use serde_json::json;

use crate::codec::event::{Emitter, Identity, Kind, Scope};
use crate::codec::{Error, ResponseIngress, Result};
use crate::json::{self as gj, Res};

pub(super) fn upload(body: &[u8]) -> (Vec<u8>, u64) {
    let mut text = String::new();
    let mut overhead = 0;
    let instructions = gj::get(body, "instructions");
    if instructions.kind == gj::Kind::String && !instructions.str().is_empty() {
        overhead += 4;
        append(&mut text, &instructions.str());
    }
    let input = gj::get(body, "input");
    if input.kind == gj::Kind::String {
        overhead += 4;
        append(&mut text, &input.str());
    }
    let mut tools = false;
    for item in input.array() {
        match &*item.get("type").bytes() {
            b"message" | b"" if item.get("role").exists() => {
                overhead += 4;
                content(&mut text, &item.get("content"));
            }
            b"function_call" => {
                append(&mut text, &item.get("name").str());
                append(&mut text, &item.get("arguments").str());
            }
            b"function_call_output" => content(&mut text, &item.get("output")),
            b"additional_tools" => tools |= definitions(&mut text, &item.get("tools")),
            _ => (),
        }
    }
    tools |= definitions(&mut text, &gj::get(body, "tools"));
    if tools {
        overhead += 26;
    }
    let model = gj::get(body, "model").str();
    (json!({"model": model, "text": text}).to_string().into_bytes(), overhead)
}

// Separate pieces so the tokenizer does not merge the end of one word with the next.
fn append(text: &mut String, piece: &str) {
    if !piece.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(piece);
    }
}

fn content(text: &mut String, value: &Res<'_>) {
    if value.kind == gj::Kind::String {
        append(text, &value.str());
    } else {
        for part in value.array() {
            match &*part.get("type").bytes() {
                b"input_text" | b"output_text" => append(text, &part.get("text").str()),
                b"refusal" => append(text, &part.get("refusal").str()),
                _ => (),
            }
        }
    }
}

fn definitions(text: &mut String, value: &Res<'_>) -> bool {
    let tools = value.array();
    for tool in &tools {
        let compact = gj::compact(tool.raw(), false);
        append(text, &String::from_utf8_lossy(&compact));
    }
    !tools.is_empty()
}

/// Only a complete upstream answer can publish a count; it is not a usage event.
pub struct Ingress {
    emitter: Emitter,
    counter: Counter,
    overhead: u64,
}

impl Ingress {
    pub(super) fn new(identity: Identity, overhead: u64) -> Self {
        Self {
            emitter: Emitter::new(identity),
            counter: Counter::default(),
            overhead,
        }
    }
}

impl ResponseIngress for Ingress {
    fn advance(&mut self, owner: &mut Writer, bytes: &[u8]) -> Result<()> {
        for &byte in bytes {
            if self.counter.byte(byte).is_err() {
                return self.fail(owner, 502, "upstream");
            }
        }
        Ok(())
    }

    fn finish(&mut self, owner: &mut Writer) -> Result<()> {
        if self.counter.phase != Phase::Done {
            return self.fail(owner, 502, "upstream");
        }
        let count = self.counter.count.checked_add(self.overhead).ok_or(Error::Limit)?;
        self.emitter
            .emit(owner, Kind::ResponseStart, Scope::default(), |_| Ok(()), |_| Ok(()))?;
        self.emitter.emit(
            owner,
            Kind::CountTokens,
            Scope::default(),
            |e| {
                e.bytes(b",\"input_tokens\":")?;
                e.unsigned(count)
            },
            |_| Ok(()),
        )?;
        self.emitter
            .emit(owner, Kind::Done, Scope::default(), |_| Ok(()), |_| Ok(()))?;
        Ok(())
    }

    fn fail(&mut self, owner: &mut Writer, status: u16, scope: &'static str) -> Result<()> {
        self.emitter.emit(
            owner,
            Kind::Error,
            Scope::default(),
            |e| {
                e.bytes(b",\"message\":\"Incomplete or invalid tokenizer response\",\"status\":")?;
                e.unsigned(u64::from(status))?;
                e.bytes(b",\"scope\":")?;
                e.string(scope)
            },
            |_| Ok(()),
        )?;
        Ok(())
    }
}

#[derive(Default, PartialEq, Eq)]
enum Phase {
    #[default]
    Start,
    Key,
    Colon,
    Array,
    First,
    Next,
    Entry,
    Separator,
    Done,
}

#[derive(Deserialize)]
struct Token {
    #[serde(rename = "token_id")]
    _id: u64,
}

#[derive(Default)]
struct Counter {
    phase: Phase,
    key: usize,
    count: u64,
    entry: Vec<u8>,
    depth: usize,
    quoted: bool,
    escaped: bool,
}

impl Counter {
    fn byte(&mut self, byte: u8) -> Result<()> {
        const KEY: &[u8] = b"\"token_ids\"";
        if self.phase == Phase::Entry {
            return self.entry_byte(byte);
        }
        if self.key == 0 && matches!(byte, b' ' | b'\t' | b'\r' | b'\n') {
            return Ok(());
        }
        self.phase = match (&self.phase, byte) {
            (Phase::Start, b'{') => Phase::Key,
            (Phase::Key, byte) if byte == KEY[self.key] => {
                self.key += 1;
                if self.key == KEY.len() {
                    self.key = 0;
                    Phase::Colon
                } else {
                    Phase::Key
                }
            }
            (Phase::Colon, b':') => Phase::Array,
            (Phase::Array, b'[') => Phase::First,
            (Phase::First | Phase::Next, b'{') => {
                self.entry.push(byte);
                self.depth = 1;
                Phase::Entry
            }
            (Phase::First | Phase::Separator, b']') => Phase::Done,
            (Phase::Separator, b',') => Phase::Next,
            // Members after the list do not change the count.
            (Phase::Done, _) => Phase::Done,
            _ => return Err(Error::Json),
        };
        Ok(())
    }

    fn entry_byte(&mut self, byte: u8) -> Result<()> {
        // One vocabulary entry; the answer as a whole is about 14 times the size of the text.
        const MAX_ENTRY: usize = 8192;
        if self.entry.len() == MAX_ENTRY {
            return Err(Error::Limit);
        }
        self.entry.push(byte);
        if self.quoted {
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.quoted = false;
            }
        } else {
            match byte {
                b'"' => self.quoted = true,
                b'{' => self.depth += 1,
                b'}' => {
                    self.depth -= 1;
                    if self.depth == 0 {
                        let entry = std::str::from_utf8(&self.entry).map_err(|_| Error::Utf8)?;
                        serde_json::from_str::<Token>(entry).map_err(|_| Error::Json)?;
                        self.count = self.count.checked_add(1).ok_or(Error::Limit)?;
                        self.entry.clear();
                        self.phase = Phase::Separator;
                    }
                }
                _ => (),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_counter_keeps_only_one_entry_across_chunks() {
        let entry = br#"{"token_id":7,"string_token":"\\\"}","token_bytes":[92,34,125]}"#;
        let mut counter = Counter::default();
        for &byte in b" \r{\n\"token_ids\" : [ " {
            counter.byte(byte).unwrap();
        }
        for i in 0..166_666 {
            if i != 0 {
                counter.byte(b',').unwrap();
            }
            for &byte in entry {
                counter.byte(byte).unwrap();
            }
            assert!(counter.entry.is_empty());
            assert!(counter.entry.capacity() <= 128);
        }
        for &byte in b" ]\r, \"model\": [1]}\n " {
            counter.byte(byte).unwrap();
        }
        assert_eq!(counter.count, 166_666);
        assert!(counter.phase == Phase::Done);
    }

    #[test]
    fn tokenizer_counter_refuses_malformed_entries() {
        for body in [
            r#"{"token_ids":[{}]}"#,
            r#"{"token_ids":[{"token_id":-1}]}"#,
            r#"{"token_ids":[{"token_id":0,"token_bytes":[7,]}]}"#,
            r#"{"token_ids":[{"token_id":0},]}"#,
        ] {
            let mut counter = Counter::default();
            assert!(body.bytes().try_for_each(|byte| counter.byte(byte)).is_err(), "{body}");
        }
        let mut counter = Counter::default();
        for byte in br#"{"token_ids":[]}"# {
            counter.byte(*byte).unwrap();
        }
        assert!(counter.phase == Phase::Done);
        assert_eq!(counter.count, 0);
    }
}
