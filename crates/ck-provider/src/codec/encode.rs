use ck_stream::{Record, Reservation, Writer};

use super::{
    Error, Result,
    json::{Kind, Scanner},
    source::{Source, Span},
};

/// Most bytes an [`Encoder`] holds back to write them to its reservation together.
const HELD: usize = 256;

/// A counting pass, a mapped reservation, or a vector a caller keeps outside the stream
/// ([`owned`]). Only the last keeps the output; a reservation gets short writes together, since
/// each write to it takes the stream's lock.
pub struct Encoder<'a, 'w> {
    reservation: Option<&'a mut Reservation<'w>>,
    scratch: Option<&'a mut ck_stream::ScratchReservation>,
    owned: Option<&'a mut Vec<u8>>,
    length: usize,
    quoted: bool,
    /// Bytes not yet in the reservation: the first `used`.
    held: [u8; HELD],
    used: usize,
}

impl Encoder<'_, '_> {
    /// The counting pass, which writes nowhere.
    fn counting() -> Self {
        Self {
            reservation: None,
            scratch: None,
            owned: None,
            length: 0,
            quoted: false,
            held: [0; HELD],
            used: 0,
        }
    }

    pub fn bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.quoted {
            self.quoted = false;
            let result = (|| {
                let mut start = 0;
                for (i, &byte) in bytes.iter().enumerate() {
                    if byte == b'"' || byte == b'\\' || byte < 0x20 {
                        self.bytes(&bytes[start..i])?;
                        if byte >= 0x20 {
                            self.bytes(&[b'\\', byte])?;
                        } else {
                            const HEX: &[u8] = b"0123456789abcdef";
                            self.bytes(&[
                                b'\\',
                                b'u',
                                b'0',
                                b'0',
                                HEX[usize::from(byte >> 4)],
                                HEX[usize::from(byte & 15)],
                            ])?;
                        }
                        start = i + 1;
                    }
                }
                self.bytes(&bytes[start..])
            })();
            self.quoted = true;
            return result;
        }
        self.length = self.length.checked_add(bytes.len()).ok_or(Error::Limit)?;
        if let Some(owned) = &mut self.owned {
            owned.extend_from_slice(bytes);
        }
        if self.reservation.is_none() && self.scratch.is_none() {
            return Ok(());
        }
        if bytes.len() > HELD - self.used {
            self.flush()?;
        }
        if bytes.len() > HELD {
            return store(&mut self.reservation, &mut self.scratch, bytes);
        }
        self.held[self.used..self.used + bytes.len()].copy_from_slice(bytes);
        self.used += bytes.len();
        Ok(())
    }

    /// Writes the held bytes. A write pass ends with it, before the reservation is committed.
    fn flush(&mut self) -> Result<()> {
        let used = std::mem::take(&mut self.used);
        if used == 0 {
            return Ok(());
        }
        store(&mut self.reservation, &mut self.scratch, &self.held[..used])
    }

    /// The offset of the next byte from the record's start. Both passes encode the same bytes,
    /// so the counting pass yields the offsets the write pass commits.
    pub fn mark(&self) -> u64 {
        self.length as u64
    }

    pub fn quoted_json(&mut self, write: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        if self.quoted {
            return Err(Error::Schema);
        }
        self.bytes(b"\"")?;
        self.quoted = true;
        let result = write(self);
        self.quoted = false;
        result?;
        self.bytes(b"\"")
    }

    pub fn span(&mut self, source: &Source, span: Span) -> Result<()> {
        source.visit(span, |bytes| self.bytes(bytes))
    }

    /// Re-encode validated JSON topology, dropping only insignificant whitespace.
    pub fn json(&mut self, source: &Source, json: &Scanner, index: usize) -> Result<()> {
        json.validate_source(source)?;
        self.json_value(source, json, index)
    }

    fn json_value(&mut self, source: &Source, json: &Scanner, index: usize) -> Result<()> {
        let node = json.nodes().get(index).ok_or(Error::Position)?;
        match node.kind {
            Kind::Object | Kind::Array => {
                self.bytes(if node.kind == Kind::Object { b"{" } else { b"[" })?;
                let mut child = node.first;
                let mut first = true;
                while let Some(index) = child {
                    let member = &json.nodes()[index];
                    if !first {
                        self.bytes(b",")?;
                    }
                    if node.kind == Kind::Object {
                        self.span(source, member.key.ok_or(Error::Json)?)?;
                        self.bytes(b":")?;
                    }
                    self.json_value(source, json, index)?;
                    first = false;
                    child = member.next;
                }
                self.bytes(if node.kind == Kind::Object { b"}" } else { b"]" })
            }
            _ => self.span(source, node.span),
        }
    }

    /// Append decoded string contents, escaping only for the destination string.
    pub fn string_fragment(&mut self, source: &Source, span: Span) -> Result<()> {
        super::json::Decoded::new(source, span)?.text(|text| self.escaped(text))
    }

    /// Appends string contents without quotes.
    pub fn escaped(&mut self, text: &str) -> Result<()> {
        escape(text, |bytes| self.bytes(bytes))
    }

    pub fn string(&mut self, text: &str) -> Result<()> {
        self.bytes(b"\"")?;
        self.escaped(text)?;
        self.bytes(b"\"")
    }

    pub fn unsigned(&mut self, mut value: u64) -> Result<()> {
        let mut bytes = [0u8; 20];
        let mut start = bytes.len();
        loop {
            start -= 1;
            bytes[start] = b'0' + (value % 10) as u8;
            value /= 10;
            if value == 0 {
                break;
            }
        }
        self.bytes(&bytes[start..])
    }
}

/// Appends `bytes` to the reservation an encoder writes to.
fn store(
    reservation: &mut Option<&mut Reservation<'_>>,
    scratch: &mut Option<&mut ck_stream::ScratchReservation>,
    bytes: &[u8],
) -> Result<()> {
    if let Some(reservation) = reservation {
        reservation.write(bytes)?;
    }
    if let Some(scratch) = scratch {
        scratch.write(bytes)?;
    }
    Ok(())
}

/// Hands `text` to `emit` as JSON string contents, the runs between escapes whole.
pub(super) fn escape(text: &str, mut emit: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
    const HEX: &[u8] = b"0123456789abcdef";
    let bytes = text.as_bytes();
    let mut start = 0;
    for (index, &byte) in bytes.iter().enumerate() {
        if byte >= 0x20 && byte != b'"' && byte != b'\\' {
            continue;
        }
        emit(&bytes[start..index])?;
        start = index + 1;
        match byte {
            b'"' => emit(b"\\\"")?,
            b'\\' => emit(b"\\\\")?,
            b'\n' => emit(b"\\n")?,
            b'\r' => emit(b"\\r")?,
            b'\t' => emit(b"\\t")?,
            _ => emit(&[
                b'\\',
                b'u',
                b'0',
                b'0',
                HEX[usize::from(byte >> 4)],
                HEX[usize::from(byte & 15)],
            ])?,
        }
    }
    emit(&bytes[start..])
}

pub fn measure(encode: impl FnOnce(&mut Encoder<'_, '_>) -> Result<()>) -> Result<usize> {
    let mut encoder = Encoder::counting();
    encode(&mut encoder)?;
    Ok(encoder.length)
}

/// Count first because ck-stream reserves complete records with a known length.
/// The closure must be deterministic and side-effect-free across both passes.
/// Publication occurs only after the entire second pass succeeds.
pub fn publish(
    output: &mut Writer,
    kind: u32,
    correlation: u32,
    encode: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
) -> Result<Record> {
    publish_record(output, kind, correlation, false, encode)
}

pub(super) fn publish_record(
    output: &mut Writer,
    kind: u32,
    correlation: u32,
    custom_data: bool,
    encode: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
) -> Result<Record> {
    let mut count = Encoder::counting();
    encode(&mut count)?;
    let length = count.length;
    if custom_data && length > 50_000 {
        return Err(Error::EventTooLarge);
    }
    let mut reservation = output.begin_record(length, kind, correlation)?;
    {
        let mut encoder = Encoder {
            reservation: Some(&mut reservation),
            ..Encoder::counting()
        };
        encode(&mut encoder)?;
        if encoder.length != length {
            return Err(Error::Schema);
        }
        encoder.flush()?;
    }
    Ok(reservation.commit()?)
}

/// Bytes for a caller that keeps them outside the stream, such as a provider's replay cache.
/// They take no stream storage, so keeping them cannot cost the response its quota. `admit`
/// sees their length before anything is allocated; `None` when it refuses them.
pub fn owned(
    encode: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
    admit: impl FnOnce(usize) -> bool,
) -> Result<Option<Vec<u8>>> {
    let length = measure(&encode)?;
    if !admit(length) {
        return Ok(None);
    }
    let mut bytes = Vec::with_capacity(length);
    let mut encoder = Encoder {
        owned: Some(&mut bytes),
        ..Encoder::counting()
    };
    encode(&mut encoder)?;
    Ok(Some(bytes))
}

/// External bytes remain unpublished, charged to the canonical writer's stream.
/// A lease can span many frames without imposing the canonical event-size limit.
pub fn scratch(
    output: &mut Writer,
    encode: impl Fn(&mut Encoder<'_, '_>) -> Result<()>,
) -> Result<ck_stream::ScratchLease> {
    let mut count = Encoder::counting();
    encode(&mut count)?;
    let length = count.length;
    // Storage has no empty lease. Every caller encodes boundary input (an embedded JSON
    // document, an SSE data field) or a body, so an empty encoding is invalid input.
    if length == 0 {
        return Err(Error::Schema);
    }
    let mut reservation = output.begin_scratch(length)?;
    let mut encoder = Encoder {
        scratch: Some(&mut reservation),
        ..Encoder::counting()
    };
    encode(&mut encoder)?;
    if encoder.length != length {
        return Err(Error::Schema);
    }
    encoder.flush()?;
    Ok(reservation.complete()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes around the size held back, in a reservation and in scratch, keep their bytes and
    /// their order, with escapes in a quoted document.
    #[test]
    fn writes_of_every_size_keep_their_order() {
        let directory = std::env::temp_dir().join(format!("ck-encode-{}", uuid::Uuid::new_v4()));
        let mut config = ck_stream::Config::new(directory.clone());
        config.pool_bytes = Some(32 * ck_stream::FRAME_BYTES);
        config.max_event_bytes = 16 * ck_stream::FRAME_BYTES;
        config.max_metadata_bytes = 1024 * 1024;
        config.header_slots = 8;
        config.workers = 1;
        let mut store =
            ck_stream::Store::with_clock(config, std::sync::Arc::new(ck_stream::ManualClock::default())).unwrap();
        let mut writer = store.create().unwrap();
        let sizes = [1, HELD - 1, 1, HELD, 3, HELD + 1, 2, ck_stream::FRAME_BYTES + 5, 7];
        let write = |e: &mut Encoder<'_, '_>| {
            for (i, &size) in sizes.iter().enumerate() {
                e.bytes(&vec![b'a' + i as u8; size])?;
            }
            e.quoted_json(|e| e.bytes(b"{\"k\":\"\n\"}"))
        };
        let mut expected = Vec::new();
        for (i, &size) in sizes.iter().enumerate() {
            expected.resize(expected.len() + size, b'a' + i as u8);
        }
        expected.extend_from_slice(br#""{\"k\":\"\u000a\"}""#);

        let lease = scratch(&mut writer, write).unwrap();
        let mut stored = Vec::new();
        while stored.len() < lease.len() {
            stored.extend_from_slice(lease.chunk(stored.len()).unwrap());
        }
        assert_eq!(stored, expected);
        drop(lease);

        let record = publish(&mut writer, 0, 0, write).unwrap();
        let mut reader = store.reader(writer.id(), 0).unwrap();
        let lease = super::super::internal::committed(&mut reader, record).unwrap();
        let mut published = Vec::new();
        lease.visit(|chunk| published.extend_from_slice(chunk)).unwrap();
        assert_eq!(published, expected);
        drop((lease, reader, writer));
        store.shutdown().unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
