use ck_stream::Writer;

use super::Encoding;
use crate::codec::{
    Error, Result,
    document::{Characters, Document},
    encode,
    json::Decoded,
    source::{Source, Span},
};

/// The media type, its parameters and `;base64`. Real ones take tens of characters, and until
/// the comma arrives the header is read again from its start with every piece of input.
const MAX_HEADER_CHARS: u64 = 1024;

pub enum DataUriPrefix {
    Incomplete,
    Plain,
    Encoded {
        encoding: Encoding,
        mime: ck_stream::ScratchLease,
    },
}

pub fn data_uri_prefix(owner: &mut Writer, source: &Source, span: Span) -> Result<DataUriPrefix> {
    parse(
        owner,
        || Ok(Characters::Mapped(Decoded::fragment(source, span)?)),
        false,
    )
}

/// A short partial scheme is plain text at end of input, but a data URI must have a complete header.
pub fn data_uri_metadata(
    doc: &Document,
    owner: &mut Writer,
    data: usize,
) -> Result<Option<(Encoding, ck_stream::ScratchLease)>> {
    match parse(owner, || doc.chars(data), true)? {
        DataUriPrefix::Plain => Ok(None),
        DataUriPrefix::Incomplete => Err(Error::Schema),
        DataUriPrefix::Encoded { encoding, mime } => Ok(Some((encoding, mime))),
    }
}

fn parse<'a>(owner: &mut Writer, read: impl Fn() -> Result<Characters<'a>>, complete: bool) -> Result<DataUriPrefix> {
    let mut chars = read()?;
    for expected in "data:".chars() {
        let Some(c) = chars.next_scalar()? else {
            return Ok(if complete {
                DataUriPrefix::Plain
            } else {
                DataUriPrefix::Incomplete
            });
        };
        if !c.eq_ignore_ascii_case(&expected) {
            return Ok(DataUriPrefix::Plain);
        }
    }
    let mut count = 0u64;
    let mut suffix = ['\0'; 7];
    loop {
        let Some(c) = chars.next_scalar()? else {
            return Ok(DataUriPrefix::Incomplete);
        };
        if c == ',' {
            break;
        }
        if !c.is_ascii() || c.is_ascii_control() {
            return Err(Error::Schema);
        }
        suffix.rotate_left(1);
        suffix[6] = c;
        count += 1;
        if count > MAX_HEADER_CHARS {
            return Err(Error::Limit);
        }
    }
    if suffix != [';', 'b', 'a', 's', 'e', '6', '4'] {
        return Err(Error::Unsupported);
    }
    let mime_chars = count.checked_sub(7).ok_or(Error::Schema)?;
    let mime = encode::scratch(owner, |e| {
        let mut chars = read()?;
        for _ in 0..5 {
            chars.next_scalar()?;
        }
        e.bytes(b"\"")?;
        for _ in 0..mime_chars {
            e.escaped(chars.next_scalar()?.ok_or(Error::Schema)?.encode_utf8(&mut [0; 4]))?;
        }
        e.bytes(b"\"")
    })?;
    Ok(DataUriPrefix::Encoded {
        encoding: Encoding::DataUri { skip: count + 6 },
        mime,
    })
}
