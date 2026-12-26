//! Media payload decoding: base64, data URI and UTF-8 payloads read from JSON strings,
//! and re-encoding of decoded chunks as one contiguous base64 string.

use super::{Encoding, Media};
use crate::codec::{
    Error, Result,
    document::{Document, Text, Value},
    encode::Encoder,
    json::Decoded,
};

/// Emits text by the run and base64 by the quartet. Only the emitted chunk is staged on the stack.
pub fn bytes(doc: &Document, media: Media, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let text = media.data.ok_or(Error::Position)?;
    let mut decoded = Decoded::new(doc.source(text)?, text.span)?;
    if matches!(media.encoding, Encoding::Utf8) {
        return decoded.text(|text| emit(text.as_bytes()));
    }
    if let Encoding::DataUri { skip } = media.encoding {
        for _ in 0..skip {
            decoded.next_scalar()?.ok_or(Error::Schema)?;
        }
    }
    let mut quartet = [0u8; 4];
    let mut count = 0;
    let mut padded = false;
    while let Some(c) = decoded.next_scalar()? {
        if padded || !c.is_ascii() {
            return Err(Error::Schema);
        }
        quartet[count] = c as u8;
        count += 1;
        if count == 4 {
            let mut out = [0; 3];
            let any = matches!(media.encoding, Encoding::Base64AnyAlphabet);
            let len = decode_quartet(quartet, &mut out, any)?;
            padded = quartet.contains(&b'=');
            emit(&out[..len])?;
            count = 0;
        }
    }
    if count != 0 {
        return Err(Error::Schema);
    }
    Ok(())
}

/// Decodes one base64 quartet; `any_alphabet` also takes the URL-safe alphabet. Only Gemini
/// request ingress registers [`Encoding::Base64AnyAlphabet`], since protobuf JSON reads `bytes`
/// in either alphabet; every other decoder takes the standard one. Egress writes the standard one.
fn decode_quartet(quartet: [u8; 4], out: &mut [u8; 3], any_alphabet: bool) -> Result<usize> {
    use base64::Engine;
    let quartet = quartet.map(|c| match c {
        b'-' if any_alphabet => b'+',
        b'_' if any_alphabet => b'/',
        c => c,
    });
    base64::engine::general_purpose::STANDARD
        .decode_slice(quartet, out)
        .map_err(|_| Error::Schema)
}

/// The `bytes` string of one data record.
#[derive(Clone, Copy)]
pub struct Data {
    pub text: Text,
    /// Whether the string is the payload's text; it is base64 otherwise.
    pub utf8: bool,
}

impl Data {
    /// Reads the string of record `event`, whose payload is text when `utf8`; a record of text
    /// names its encoding only when that is base64.
    pub fn read(event: &Document, utf8: bool) -> Result<Self> {
        let root = event.root();
        let Value::String(text) = event.node(event.required(root, "bytes")?)?.value else {
            return Err(Error::Schema);
        };
        Ok(Self {
            text,
            utf8: utf8 && event.member(root, "encoding")?.is_none(),
        })
    }

    pub fn decode(self, doc: &Document, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if self.utf8 {
            return Decoded::new(doc.source(self.text)?, self.text.span)?.text(|text| emit(text.as_bytes()));
        }
        decode_base64(doc, self.text, emit)
    }

    /// Adds the string, which `doc` holds, to text node `node`. Consecutive base64 strings share
    /// one child.
    pub fn append_to(self, doc: &mut Document, node: usize) -> Result<()> {
        let parent = match doc.node(node)?.last {
            _ if self.utf8 => node,
            Some(last) if matches!(doc.node(last)?.value, Value::Base64Fragments) => last,
            _ => {
                let binary = doc.add(None, Value::Base64Fragments)?;
                doc.append(node, binary)?;
                binary
            }
        };
        let child = doc.add(None, Value::String(self.text))?;
        doc.append(parent, child)
    }
}

/// The bytes of text node `node`, whose children [`Data::append_to`] added.
pub(super) fn text_bytes(doc: &Document, node: usize, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    for child in doc.children(node)? {
        match doc.node(child)?.value {
            Value::String(text) => Data { text, utf8: true }.decode(doc, &mut emit)?,
            Value::Base64Fragments => {
                for child in doc.children(child)? {
                    let Value::String(text) = doc.node(child)?.value else {
                        return Err(Error::Schema);
                    };
                    decode_base64(doc, text, &mut emit)?;
                }
            }
            _ => return Err(Error::Schema),
        }
    }
    Ok(())
}

pub fn decode_base64(doc: &Document, text: Text, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    let mut decoded = Decoded::new(doc.source(text)?, text.span)?;
    let mut quartet = [0; 4];
    let mut count = 0;
    let mut padded = false;
    while let Some(c) = decoded.next_scalar()? {
        if padded || !c.is_ascii() {
            return Err(Error::Schema);
        }
        quartet[count] = c as u8;
        count += 1;
        if count == 4 {
            let mut bytes = [0; 3];
            let len = decode_quartet(quartet, &mut bytes, false)?;
            padded = quartet.contains(&b'=');
            emit(&bytes[..len])?;
            count = 0;
        }
    }
    if count == 0 { Ok(()) } else { Err(Error::Schema) }
}

pub fn write_base64_fragments(doc: &Document, node: usize, e: &mut Encoder<'_, '_>) -> Result<()> {
    let texts = doc.children(node)?.map(|child| match doc.node(child)?.value {
        Value::String(text) => Ok(text),
        _ => Err(Error::Schema),
    });
    write_chunks(doc, texts, e)
}

pub fn write_encoded_chunks(doc: &Document, texts: impl Iterator<Item = Text>, e: &mut Encoder<'_, '_>) -> Result<()> {
    write_chunks(doc, texts.map(Ok), e)
}

/// Writes the payload of base64 strings as one base64 string without quotes.
fn write_chunks(doc: &Document, texts: impl Iterator<Item = Result<Text>>, e: &mut Encoder<'_, '_>) -> Result<()> {
    let mut encoder = Reencoder::default();
    for text in texts {
        decode_base64(doc, text?, |bytes| encoder.push(bytes, e))?;
    }
    encoder.finish(e)
}

/// Writes decoded bytes as one contiguous base64 string, three bytes at a time.
#[derive(Default)]
pub(super) struct Reencoder {
    carry: [u8; 3],
    used: usize,
}

impl Reencoder {
    pub(super) fn push(&mut self, bytes: &[u8], e: &mut Encoder<'_, '_>) -> Result<()> {
        use base64::Engine;
        for &byte in bytes {
            self.carry[self.used] = byte;
            self.used += 1;
            if self.used == 3 {
                let mut encoded = [0; 4];
                base64::engine::general_purpose::STANDARD
                    .encode_slice(self.carry, &mut encoded)
                    .map_err(|_| Error::Schema)?;
                e.bytes(&encoded)?;
                self.used = 0;
            }
        }
        Ok(())
    }

    pub(super) fn finish(self, e: &mut Encoder<'_, '_>) -> Result<()> {
        use base64::Engine;
        if self.used != 0 {
            let mut encoded = [0; 4];
            base64::engine::general_purpose::STANDARD
                .encode_slice(&self.carry[..self.used], &mut encoded)
                .map_err(|_| Error::Schema)?;
            e.bytes(&encoded)?;
        }
        Ok(())
    }
}

pub struct InputDecoder {
    encoding: Encoding,
    skip: u64,
    quartet: [u8; 4],
    count: usize,
    padded: bool,
}
impl InputDecoder {
    pub fn new(encoding: Encoding) -> Self {
        Self {
            encoding,
            skip: match encoding {
                Encoding::DataUri { skip } => skip,
                _ => 0,
            },
            quartet: [0; 4],
            count: 0,
            padded: false,
        }
    }
    pub fn complete(&self) -> bool {
        self.skip == 0 && self.count == 0
    }

    /// Decodes every character left in `input`, text by the run.
    pub fn read(&mut self, mut input: Decoded<'_>, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if matches!(self.encoding, Encoding::Utf8) {
            return input.text(|text| emit(text.as_bytes()));
        }
        while let Some(c) = input.next_scalar()? {
            self.push(c, &mut emit)?;
        }
        Ok(())
    }

    pub fn push(&mut self, c: char, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        if self.skip != 0 {
            self.skip -= 1;
            return Ok(());
        }
        if matches!(self.encoding, Encoding::Utf8) {
            return emit(c.encode_utf8(&mut [0; 4]).as_bytes());
        }
        if self.padded || !c.is_ascii() {
            return Err(Error::Schema);
        }
        self.quartet[self.count] = c as u8;
        self.count += 1;
        if self.count == 4 {
            let mut bytes = [0; 3];
            let any = matches!(self.encoding, Encoding::Base64AnyAlphabet);
            let len = decode_quartet(self.quartet, &mut bytes, any)?;
            self.padded = self.quartet.contains(&b'=');
            self.count = 0;
            emit(&bytes[..len])?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Base64Fragments {
    quartet: [u8; 4],
    count: usize,
}

impl Base64Fragments {
    pub(crate) fn complete(&self) -> bool {
        self.count == 0
    }

    pub(crate) fn validate_snapshot(&self, doc: &Document, data: usize, published: u64) -> Result<()> {
        use base64::Engine;
        if self.complete() {
            return Ok(());
        }
        let mut bytes = doc.decoded_bytes(data)?;
        for _ in 0..published {
            bytes.next_byte()?.ok_or(Error::Schema)?;
        }
        let mut block = [0; 3];
        let mut len = 0;
        for slot in &mut block {
            let Some(byte) = bytes.next_byte()? else { break };
            *slot = byte;
            len += 1;
        }
        let mut encoded = [0; 4];
        let length = base64::engine::general_purpose::STANDARD
            .encode_slice(&block[..len], &mut encoded)
            .map_err(|_| Error::Schema)?;
        if length < self.count || encoded[..self.count] != self.quartet[..self.count] {
            return Err(Error::Schema);
        }
        Ok(())
    }

    pub(crate) fn push(&mut self, doc: &Document, text: Text, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        use base64::Engine;
        let mut decoded = Decoded::new(doc.source(text)?, text.span)?;
        // Each Chat audio delta is its own base64 string: padding may end a fragment and the
        // next fragment starts fresh, so `padded` is per fragment, unlike InputDecoder's.
        let mut padded = false;
        while let Some(c) = decoded.next_scalar()? {
            if padded || !c.is_ascii() {
                return Err(Error::Schema);
            }
            self.quartet[self.count] = c as u8;
            self.count += 1;
            if self.count == 4 {
                let mut bytes = [0; 3];
                let len = base64::engine::general_purpose::STANDARD
                    .decode_slice(self.quartet, &mut bytes)
                    .map_err(|_| Error::Schema)?;
                padded = self.quartet.contains(&b'=');
                self.count = 0;
                emit(&bytes[..len])?;
            }
        }
        Ok(())
    }
}
