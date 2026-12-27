use crate::codec::{Result, document::Document};
use crate::xlate::parse_rfc3339_strict;

/// Unix seconds of a protobuf JSON `Timestamp`. Another spelling or a time before 1970 has none.
pub(super) fn unix_seconds(doc: &Document, node: usize) -> Result<Option<u64>> {
    let (mut text, mut len, mut chars) = ([0u8; 40], 0, doc.chars(node)?);
    while let Some(c) = chars.next_scalar()? {
        if !c.is_ascii() || len == text.len() {
            return Ok(None);
        }
        text[len] = c as u8;
        len += 1;
    }
    Ok(parse_rfc3339_strict(&text[..len]).and_then(|seconds| u64::try_from(seconds).ok()))
}
