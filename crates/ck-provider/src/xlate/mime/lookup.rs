//! The lookup in the generated MIME table.

use super::MIME_TYPES;

/// `misc.MimeTypes[ext]`.
pub(crate) fn mime_type(ext: &[u8]) -> Option<&'static str> {
    let ext = std::str::from_utf8(ext).ok()?;
    MIME_TYPES
        .binary_search_by(|(k, _)| k.cmp(&ext))
        .ok()
        .map(|i| MIME_TYPES[i].1)
}
