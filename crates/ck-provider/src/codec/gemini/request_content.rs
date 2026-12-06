// Source: prep-cook/cooker 546ca49d crates/ck-translate/src/gemini/request_content.rs
use crate::codec::{Result, document::Document};

pub fn modality(doc: &Document, mime: usize) -> Result<&'static str> {
    for (prefix, kind) in [("image/", "image"), ("audio/", "audio"), ("video/", "video")] {
        let mut chars = doc.chars(mime)?;
        let mut matches = true;
        for c in prefix.chars() {
            if chars.next_scalar()? != Some(c) {
                matches = false;
                break;
            }
        }
        if matches {
            return Ok(kind);
        }
    }
    Ok("document")
}
